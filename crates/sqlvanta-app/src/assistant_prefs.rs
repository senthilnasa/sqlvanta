//! The "Assistant" page of the preferences: turning it on, the provider, the
//! key (kept in the vault only) and what may be shared.

use crate::i18n::tr;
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
    models_task: Task<(String, Result<Vec<String>, String>)>,
    /// The server's models, by provider and address.
    models: Option<(String, Result<Vec<String>, String>)>,
    /// What the last test or save said; true = an error.
    said: Option<(String, bool)>,
    chatgpt: crate::chatgpt::Page,
    /// The person asked for the page for AI apps.
    pub to_ai_apps: bool,
}

impl AssistantPage {
    pub fn closed(&mut self) {
        self.key.zeroize();
        self.said = None;
        self.test = Task::idle();
        self.models_task = Task::idle();
        self.models = None;
        self.chatgpt.closed();
    }

    /// Ask for the models. `typed` also sends a key that is not saved yet,
    /// which only a button press may do.
    fn load_models(&mut self, egui: &egui::Context, config: &AssistConfig, vault: Option<&Vault>, typed: bool) {
        if self.models_task.is_running() || config.host().is_err() {
            return;
        }
        let key = match self.key.trim() {
            t if typed && !t.is_empty() => Some(Zeroizing::new(t.to_string())),
            _ => vault.and_then(|v| crate::chatgpt::saved_key(v, config).ok().flatten()),
        };
        let (endpoint, of) = (config.endpoint(), models_of(config));
        self.models_task = runtime::spawn(egui, async move {
            let r = match crate::chatgpt::key(endpoint.kind, key).await {
                Ok(key) => assist::list_models(&endpoint, key.as_ref().map(|k| k.as_str())).await,
                Err(e) => Err(e),
            };
            (of, r.map_err(|e| e.to_string()))
        });
    }

    /// The model: free text, and what the server has to pick from.
    fn model_ui(&mut self, ui: &mut Ui, config: &mut AssistConfig, vault: Option<&Vault>) {
        let of = models_of(config);
        let found = self.models.as_ref().filter(|m| m.0 == of).map(|m| m.1.clone());
        let (model, default) = match config.provider {
            ProviderKind::Anthropic => (&mut config.anthropic_model, assist::ANTHROPIC_MODEL),
            ProviderKind::OpenAiCompatible => (&mut config.openai_model, assist::OPENAI_MODEL),
            ProviderKind::ChatGpt => (&mut config.chatgpt_model, tr("choose from the list")),
        };
        let mut load = false;
        ui.horizontal(|ui| {
            ui.add(egui::TextEdit::singleline(model).hint_text(default).desired_width(270.0));
            let shown = egui::ComboBox::from_id_salt("assist-models").selected_text("").width(24.0).height(300.0).show_ui(ui, |ui| {
                match &found {
                    Some(Ok(list)) if list.is_empty() => _ = ui.label(tr("The server lists no models.")),
                    Some(Ok(list)) => {
                        for name in list {
                            if ui.selectable_label(name == model, name).clicked() {
                                model.clone_from(name);
                            }
                        }
                    }
                    Some(Err(e)) => _ = ui.label(e),
                    None => _ = ui.label(tr("Reading the list from the server…")),
                }
                ui.button(tr("Read the list again")).clicked()
            });
            // Opening the list is what asks a remote service for it.
            load = shown.inner.is_some_and(|again| again || (found.is_none()));
            if self.models_task.is_running() {
                ui.spinner();
            }
        });
        if load {
            self.load_models(ui.ctx(), config, vault, true);
        }
    }

    pub fn ui(&mut self, ui: &mut Ui, config: &mut AssistConfig, vault: Option<&mut Vault>) {
        if let Some((of, r)) = self.models_task.take() {
            if of == models_of(config) && config.provider == ProviderKind::OpenAiCompatible {
                if let Some(name) = r.as_ref().ok().and_then(|list| assist::preselect(list, &config.openai_model)) {
                    config.openai_model = name;
                }
            }
            if of == models_of(config) && config.provider == ProviderKind::ChatGpt {
                // The plan answers only with its own models.
                if let Some(first) = r.as_ref().ok().filter(|list| !list.contains(&config.chatgpt_model)).and_then(|list| list.first()) {
                    config.chatgpt_model.clone_from(first);
                }
            }
            self.models = Some((of, r));
        }
        if let Some(r) = self.test.take() {
            self.said = Some(match r {
                Ok(()) => (tr("The provider answered. It works.").into(), false),
                Err(e) => (e, true),
            });
        }
        let note = |ui: &mut Ui, t: &str| {
            ui.add(egui::Label::new(RichText::new(t).small().color(theme::muted(ui))).wrap());
        };
        ui.checkbox(&mut config.enabled, tr("Use an AI assistant in query tabs and the Redis console"));
        note(ui, tr("Off until you turn it on. It uses your own API key, your ChatGPT plan or your own model server. SQLvanta sends a request only when you press Send or Test, or open the list of models (a server on this computer is also asked about itself), and never runs what comes back."));
        if !config.enabled {
            return;
        }
        ui.add_space(8.0);
        let mut vault = vault;
        // A server on this computer is asked right away: nothing leaves it.
        let typing = ui.memory(|m| m.has_focus(egui::Id::unique("assist-url")));
        let asked = self.models.as_ref().is_some_and(|m| m.0 == models_of(config));
        if config.provider == ProviderKind::OpenAiCompatible && config.is_local() && !typing && !asked {
            self.load_models(ui.ctx(), config, vault.as_deref(), false);
        }
        egui::Grid::new("prefs-assistant").num_columns(2).spacing([16.0, 7.0]).show(ui, |ui| {
            ui.label(tr("Provider"));
            ui.horizontal(|ui| {
                for p in ProviderKind::ALL {
                    if ui.selectable_value(&mut config.provider, p, crate::i18n::tr_or(p.label())).changed() {
                        self.key.zeroize();
                        self.said = None;
                    }
                }
            });
            ui.end_row();
        });
        if config.provider == ProviderKind::Anthropic {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(tr("A Claude plan instead of an API key?")).small().color(theme::muted(ui)));
                self.to_ai_apps |= ui.link(RichText::new(tr("Connect the Claude app")).small()).clicked();
            });
        }
        let plan = config.provider == ProviderKind::ChatGpt;
        if plan && self.chatgpt.ui(ui, vault.as_deref_mut()) {
            self.models = None;
            self.load_models(ui.ctx(), config, vault.as_deref(), false);
        }
        egui::Grid::new("prefs-assistant-model").num_columns(2).spacing([16.0, 7.0]).show(ui, |ui| {
            if config.provider == ProviderKind::OpenAiCompatible {
                ui.label(tr("Base URL"));
                ui.horizontal(|ui| {
                    let url = egui::TextEdit::singleline(&mut config.openai_url).id(egui::Id::unique("assist-url"));
                    ui.add(url.hint_text(assist::OPENAI_URL).desired_width(270.0));
                    ui.menu_button(tr("Presets"), |ui| {
                        for (name, url) in assist::ADDRESS_PRESETS {
                            if ui.button(name).clicked() {
                                config.openai_url = url.into();
                                // A key typed for one service is not for another.
                                self.key.zeroize();
                                self.said = None;
                            }
                        }
                    });
                });
                ui.end_row();
                ui.label("");
                ui.vertical(|ui| {
                    ui.checkbox(&mut config.own_network_http, tr("Allow http:// for a server on your own network"));
                    if config.own_network_http {
                        let text = tr("⚠ Not encrypted: others on the network can read the requests, the answers and the API key. Addresses on the internet still need https://.");
                        ui.add(egui::Label::new(RichText::new(text).small().color(theme::warning())).wrap());
                    }
                });
                ui.end_row();
            }
            ui.label(tr("Model"));
            self.model_ui(ui, config, vault.as_deref());
            ui.end_row();
            if plan {
                return;
            }
            ui.label(tr("API key"));
            ui.add(egui::TextEdit::singleline(&mut self.key).password(true).desired_width(300.0).hint_text(if config.needs_key() {
                tr("paste your key")
            } else {
                tr("usually none for a local server")
            }));
            ui.end_row();
        });
        let host = config.host();
        let entry = config.vault_entry();
        let saved = vault.as_ref().is_some_and(|v| v.contains(&entry));
        ui.horizontal(|ui| {
            let can = vault.is_some() && host.is_ok();
            if !plan && ui.add_enabled(can && !self.key.trim().is_empty(), egui::Button::new(tr("Save key"))).clicked() {
                if let Some(v) = vault.as_deref_mut() {
                    self.said = Some(match v.set(&entry, self.key.trim()) {
                        Ok(()) => (tr("The key is saved in the vault.").into(), false),
                        Err(e) => (tr!("The key could not be saved: {e}", e = e), true),
                    });
                    self.key.zeroize();
                }
            }
            if !plan && ui.add_enabled(can && saved, egui::Button::new(tr("Remove key"))).clicked() {
                if let Some(v) = vault.as_deref_mut() {
                    self.said = v.remove(&entry).err().map(|e| (e.to_string(), true));
                }
            }
            let idle = !self.test.is_running();
            let tip = tr("Sends a few words, and nothing about your database.");
            if ui.add_enabled(idle && host.is_ok(), egui::Button::new(tr("Test"))).on_hover_text(tip).clicked() {
                let typed = self.key.trim();
                let key = if typed.is_empty() {
                    vault.as_deref().and_then(|v| crate::chatgpt::saved_key(v, config).ok().flatten())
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
            Ok(_) if plan => {}
            Ok(h) => note(
                ui,
                &if saved {
                    tr!("A key is saved for {host}. A key is only ever sent to the address it was saved for.", host = h)
                } else {
                    tr!("No key is saved for {host}. A key is only ever sent to the address it was saved for.", host = h)
                },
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
        ui.label(RichText::new(tr("What may be shared")).strong());
        ui.checkbox(&mut config.share_schema, tr("Names of tables, columns, collections, fields and keys"));
        note(ui, tr("Names, types, keys, indexes and comments of the tables, those a request is about first, limited in size."));
        note(ui, tr("MongoDB: collection names, indexes, and field names and types from a few documents, never their values. Redis: key name patterns with their types and counts; common words and shared first parts stay, other parts of a name become *."));
        if config.share_schema {
            ui.horizontal(|ui| {
                let mut automatic = config.schema_chars == 0;
                if ui.checkbox(&mut automatic, tr("Automatic size")).changed() {
                    config.schema_chars = if automatic { 0 } else { config.schema_limit() };
                }
                if automatic {
                    ui.label(RichText::new(tr!("{count} characters", count = config.schema_limit())).color(theme::muted(ui)));
                } else {
                    let drag = egui::DragValue::new(&mut config.schema_chars).range(2_000..=400_000).speed(500.0);
                    ui.add(drag.suffix(tr(" characters")));
                }
            });
        }
        ui.checkbox(&mut config.share_samples, tr("Sample rows"));
        ui.add(
            egui::Label::new(
                RichText::new(tr("⚠ Sends data: up to 3 rows of up to 5 tables, documents of 5 collections, or keys (names and values) of 5 key patterns a request is about.")).small().color(theme::warning()),
            )
            .wrap(),
        );
        ui.add_space(8.0);
        let to = host.unwrap_or_default();
        let whence = if config.is_local() { tr(" (on this computer)") } else { "" };
        note(ui, &tr!("Where it goes: {to}{whence}. With each request: your text, the statement it is about, the server's error or plan when you ask about those, the database type and version, what is allowed above, and this tab's earlier conversation. Passwords, hosts, user names and connection names are removed; sample data is sent as it is. The panel shows the exact text before you send it.", to = to, whence = whence));
    }
}

/// What a list of models belongs to.
fn models_of(config: &AssistConfig) -> String {
    format!("{:?}\n{}", config.provider, config.endpoint().url)
}

/// One small request that shows whether the address, key and model work.
async fn test(endpoint: Endpoint, key: Option<Zeroizing<String>>) -> Result<(), String> {
    let mut endpoint = endpoint;
    endpoint.max_tokens = 2048;
    endpoint.idle_timeout = std::time::Duration::from_secs(60);
    let chat = Chat { system: "Reply with the single word OK.".into(), messages: vec![Message { role: Role::User, text: "OK?".into() }] };
    let cancel = assist::CancellationToken::new();
    let key = crate::chatgpt::key(endpoint.kind, key).await.map_err(|e| e.to_string())?;
    assist::stream(&endpoint, key.as_ref().map(|k| k.as_str()), &chat, &cancel, |_| {}).await.map(drop).map_err(|e| e.to_string())
}
