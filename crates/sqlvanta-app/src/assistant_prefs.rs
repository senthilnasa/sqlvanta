//! The "Assistant" page of the preferences: turning it on, the provider, the
//! key (kept in the vault only) and what may be shared.

use egui::{RichText, Ui};
use sqlvanta_core::assist::{self, AssistConfig, Chat, Endpoint, Message, ProviderKind, Role};
use sqlvanta_core::vault::Vault;
use zeroize::{Zeroize, Zeroizing};

use crate::runtime::{self, Task};
use crate::theme;

#[derive(Default)]
pub struct AssistantPage {
    /// A key being typed; forgotten when saved or the dialog closes.
    key: String,
    test: Task<Result<(), String>>,
    /// What the last test or save said; true = an error.
    said: Option<(String, bool)>,
}

impl AssistantPage {
    pub fn closed(&mut self) {
        self.key.zeroize();
        self.said = None;
        self.test = Task::idle();
    }

    pub fn ui(&mut self, ui: &mut Ui, config: &mut AssistConfig, vault: Option<&mut Vault>) {
        if let Some(r) = self.test.take() {
            self.said = Some(match r {
                Ok(()) => ("The provider answered. It works.".into(), false),
                Err(e) => (e, true),
            });
        }
        let note = |ui: &mut Ui, t: &str| {
            ui.add(egui::Label::new(RichText::new(t).small().color(theme::muted(ui))).wrap());
        };
        ui.checkbox(&mut config.enabled, "Use an AI assistant in query tabs");
        note(ui, "Off until you turn it on. It uses your own API key or your own model server. SQLvanta sends a request only when you press Send or Test, and never runs what comes back.");
        if !config.enabled {
            return;
        }
        ui.add_space(8.0);
        egui::Grid::new("prefs-assistant").num_columns(2).spacing([16.0, 7.0]).show(ui, |ui| {
            ui.label("Provider");
            ui.horizontal(|ui| {
                for p in ProviderKind::ALL {
                    if ui.selectable_value(&mut config.provider, p, p.label()).changed() {
                        self.key.zeroize();
                        self.said = None;
                    }
                }
            });
            ui.end_row();
            if config.provider == ProviderKind::OpenAiCompatible {
                ui.label("Base URL");
                ui.add(egui::TextEdit::singleline(&mut config.openai_url).hint_text(assist::OPENAI_URL).desired_width(300.0))
                    .on_hover_text("Ollama: http://localhost:11434/v1. LM Studio: http://localhost:1234/v1.");
                ui.end_row();
            }
            ui.label("Model");
            let (model, default) = match config.provider {
                ProviderKind::Anthropic => (&mut config.anthropic_model, assist::ANTHROPIC_MODEL),
                ProviderKind::OpenAiCompatible => (&mut config.openai_model, assist::OPENAI_MODEL),
            };
            ui.add(egui::TextEdit::singleline(model).hint_text(default).desired_width(300.0));
            ui.end_row();
            ui.label("API key");
            ui.add(egui::TextEdit::singleline(&mut self.key).password(true).desired_width(300.0).hint_text(if config.needs_key() {
                "paste your key"
            } else {
                "usually none for a local server"
            }));
            ui.end_row();
        });
        let host = config.host();
        let entry = config.vault_entry();
        let saved = vault.as_ref().is_some_and(|v| v.contains(&entry));
        let mut vault = vault;
        ui.horizontal(|ui| {
            let can = vault.is_some() && host.is_ok();
            if ui.add_enabled(can && !self.key.trim().is_empty(), egui::Button::new("Save key")).clicked() {
                if let Some(v) = vault.as_deref_mut() {
                    self.said = Some(match v.set(&entry, self.key.trim()) {
                        Ok(()) => ("The key is saved in the vault.".into(), false),
                        Err(e) => (format!("The key could not be saved: {e}"), true),
                    });
                    self.key.zeroize();
                }
            }
            if ui.add_enabled(can && saved, egui::Button::new("Remove key")).clicked() {
                if let Some(v) = vault.as_deref_mut() {
                    self.said = v.remove(&entry).err().map(|e| (e.to_string(), true));
                }
            }
            let idle = !self.test.is_running();
            let tip = "Sends a few words, and nothing about your database.";
            if ui.add_enabled(idle && host.is_ok(), egui::Button::new("Test")).on_hover_text(tip).clicked() {
                let typed = self.key.trim();
                let key = if typed.is_empty() {
                    vault.as_deref().and_then(|v| v.get(&entry).ok().flatten())
                } else {
                    Some(Zeroizing::new(typed.to_string()))
                };
                self.said = None;
                self.test = runtime::spawn(ui.ctx(), test(config.endpoint(), key));
            }
            if self.test.is_running() {
                ui.spinner();
            }
        });
        match &host {
            Ok(h) => note(
                ui,
                &format!(
                    "{} for {h}. A key is only ever sent to the address it was saved for.",
                    if saved { "A key is saved" } else { "No key is saved" }
                ),
            ),
            Err(e) => {
                ui.add(egui::Label::new(RichText::new(e.to_string()).color(theme::danger())).wrap());
            }
        }
        if let Some((said, error)) = &self.said {
            let color = if *error { theme::danger() } else { theme::success() };
            ui.add(egui::Label::new(RichText::new(said).color(color)).wrap().selectable(true));
        }
        ui.add_space(8.0);
        ui.separator();
        ui.label(RichText::new("What may be shared").strong());
        ui.checkbox(&mut config.share_schema, "Table and column names");
        note(ui, "Names, types, primary and foreign keys of the tables a request is about, limited in size.");
        ui.checkbox(&mut config.share_samples, "Sample rows");
        ui.add(
            egui::Label::new(
                RichText::new("⚠ Sends data: up to 3 rows of up to 5 tables a request is about.").small().color(theme::warning()),
            )
            .wrap(),
        );
        ui.add_space(8.0);
        let to = host.unwrap_or_default();
        let whence = if config.is_local() { " (on this computer)" } else { "" };
        note(ui, &format!(
            "Where it goes: {to}{whence}. With each request: your text, the statement it is about, the server's error or plan when you ask about those, the database type and version, what is allowed above, and this tab's earlier conversation. Passwords, hosts, user names and connection names are removed; sample rows are sent as they are. The panel shows the exact text before you send it."
        ));
    }
}

/// One small request that shows whether the address, key and model work.
async fn test(endpoint: Endpoint, key: Option<Zeroizing<String>>) -> Result<(), String> {
    let mut endpoint = endpoint;
    endpoint.max_tokens = 2048;
    endpoint.idle_timeout = std::time::Duration::from_secs(60);
    let chat = Chat { system: "Reply with the single word OK.".into(), messages: vec![Message { role: Role::User, text: "OK?".into() }] };
    let cancel = assist::CancellationToken::new();
    assist::stream(&endpoint, key.as_ref().map(|k| k.as_str()), &chat, &cancel, |_| {}).await.map(drop).map_err(|e| e.to_string())
}
