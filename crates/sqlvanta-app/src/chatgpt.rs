//! "Continue with ChatGPT" in the preferences, and the tokens of requests
//! that use the plan of the account.

use std::sync::{Arc, Mutex};

use egui::{Color32, RichText, Ui};
use sqlvanta_core::assist::chatgpt::{self, Account};
use sqlvanta_core::assist::{AssistConfig, AssistError, CancellationToken, ProviderKind};
use sqlvanta_core::vault::Vault;
use zeroize::Zeroizing;

use crate::i18n::tr;
use crate::runtime::{self, Task};
use crate::theme;

/// The account whose tokens a request renewed, until the vault has them.
static RENEWED: Mutex<Option<Account>> = Mutex::new(None);

/// The saved key of the provider, or the ChatGPT account.
pub fn saved_key(vault: &Vault, config: &AssistConfig) -> sqlvanta_core::Result<Option<Zeroizing<String>>> {
    let entry = config.vault_entry();
    match config.provider {
        // Another window may have renewed it: an old refresh token is useless.
        ProviderKind::ChatGpt => vault.get_latest(&entry),
        _ => vault.get(&entry),
    }
}

/// What a request sends as its key: a saved key as it is, or a token of the
/// ChatGPT account that is still good.
pub async fn key(kind: ProviderKind, saved: Option<Zeroizing<String>>) -> Result<Option<Zeroizing<String>>, AssistError> {
    if kind != ProviderKind::ChatGpt {
        return Ok(saved);
    }
    let saved = saved.ok_or(AssistError::NoSignIn)?;
    chatgpt::token(&saved, |account| *RENEWED.lock().unwrap() = Some(account)).await.map(Some)
}

/// Put renewed tokens into the vault, if the account is still signed in there.
pub fn keep_renewed(vault: &mut Vault) -> Option<String> {
    let account = RENEWED.lock().unwrap().take()?;
    let saved = vault.get_latest(chatgpt::VAULT_ENTRY).ok().flatten().and_then(|s| Account::read(&s))?;
    if !saved.signed_in() || !saved.is_same(&account) {
        return None;
    }
    vault.set(chatgpt::VAULT_ENTRY, &account.saved()).err().map(|e| e.to_string())
}

fn logo(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    crate::assets::texture(ctx, "chatgpt-logo", include_bytes!("../assets/chatgpt.png"))
}

/// The button as OpenAI wants it: its logo and white words on black.
fn sign_in_button(ui: &mut Ui, enabled: bool) -> bool {
    let words = RichText::new(tr("Continue with ChatGPT")).color(Color32::WHITE).strong();
    let button = match logo(ui.ctx()) {
        Some(t) => egui::Button::image_and_text(egui::Image::new(&t).fit_to_exact_size(egui::vec2(18.0, 18.0)), words),
        None => egui::Button::new(words),
    };
    let button = button.fill(Color32::BLACK).stroke(egui::Stroke::new(1.0, Color32::from_gray(90))).corner_radius(6.0);
    ui.add_enabled(enabled, button.min_size(egui::vec2(210.0, 32.0))).clicked()
}

/// Which account the next sign-in is for.
struct SignIn {
    task: Task<Result<Account, AssistError>>,
    stop: CancellationToken,
    /// The address, for when no browser opened.
    url: Arc<Mutex<String>>,
}

#[derive(Default)]
pub struct Page {
    signing: Option<SignIn>,
    leaving: Task<(Account, bool)>,
    /// Shown once, after the first sign-in.
    welcome: bool,
    said: Option<(String, bool)>,
}

impl Page {
    pub fn closed(&mut self) {
        if let Some(s) = self.signing.take() {
            s.stop.cancel();
        }
        self.welcome = false;
        self.said = None;
    }

    fn begin(&mut self, ctx: &egui::Context, known: Option<Account>) {
        self.said = None;
        let (stop, url) = (CancellationToken::new(), Arc::new(Mutex::new(String::new())));
        let (stopped, shown, egui) = (stop.clone(), url.clone(), ctx.clone());
        let open = move |address: String| {
            shown.lock().unwrap().clone_from(&address);
            egui.open_url(egui::OpenUrl::new_tab(address));
            egui.request_repaint();
        };
        let task = runtime::spawn(ctx, async move {
            tokio::select! {
                _ = stopped.cancelled() => Err(AssistError::Cancelled),
                r = chatgpt::sign_in(known, open) => r,
            }
        });
        self.signing = Some(SignIn { task, stop, url });
    }

    /// Finish what ran in the background; true when an account was signed in.
    fn poll(&mut self, vault: &mut Vault) -> bool {
        let before = vault.get(chatgpt::VAULT_ENTRY).ok().flatten().and_then(|s| Account::read(&s));
        if let Some((left, revoked)) = self.leaving.take() {
            // Only the account that was signed out, not one signed in since.
            if before.as_ref().is_some_and(|b| b.is_same(&left)) {
                self.said = Some(match vault.set(chatgpt::VAULT_ENTRY, &left.saved()) {
                    Err(e) => (e.to_string(), true),
                    Ok(()) if revoked => (tr("Signed out of ChatGPT.").into(), false),
                    Ok(()) => (
                        tr("Signed out on this computer, but OpenAI did not confirm it. You can disconnect SQLvanta in the settings of ChatGPT.").into(),
                        true,
                    ),
                });
            }
        }
        let Some(result) = self.signing.as_mut().and_then(|s| s.task.take()) else { return false };
        self.signing = None;
        match result {
            Ok(account) => match vault.set(chatgpt::VAULT_ENTRY, &account.saved()) {
                Ok(()) => {
                    self.welcome = !before.is_some_and(|b| b.is_same(&account));
                    self.said = Some((tr("Signed in to ChatGPT.").into(), false));
                    return true;
                }
                Err(e) => self.said = Some((e.to_string(), true)),
            },
            Err(AssistError::Cancelled) => {}
            Err(e) => self.said = Some((e.to_string(), true)),
        }
        false
    }

    /// The account and its buttons. True when somebody just signed in.
    pub fn ui(&mut self, ui: &mut Ui, vault: Option<&mut Vault>) -> bool {
        let Some(vault) = vault else { return false };
        let new = self.poll(vault);
        let account = vault.get(chatgpt::VAULT_ENTRY).ok().flatten().and_then(|s| Account::read(&s));
        let signed_in = account.as_ref().is_some_and(Account::signed_in);
        let note = |ui: &mut Ui, t: &str| {
            ui.add(egui::Label::new(RichText::new(t).small().color(theme::muted(ui))).wrap());
        };
        egui::Frame::group(ui.style()).inner_margin(10.0).show(ui, |ui| {
            ui.set_width(ui.available_width());
            if let Some(s) = &self.signing {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(tr("Finish signing in in your browser, then come back here."));
                });
                ui.horizontal(|ui| {
                    if ui.button(tr("Cancel")).clicked() {
                        s.stop.cancel();
                    }
                    let url = s.url.lock().unwrap().clone();
                    if !url.is_empty() && ui.button(tr("Copy the address")).on_hover_text(tr("If no browser opened.")).clicked() {
                        ui.ctx().copy_text(url);
                    }
                });
                return;
            }
            if self.leaving.is_running() {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(tr("Signing out…"));
                });
                return;
            }
            match (&account, signed_in) {
                (Some(a), true) => {
                    ui.label(RichText::new(tr("Using your ChatGPT plan")).strong());
                    if !a.email.is_empty() {
                        ui.label(tr!("Signed in as {email}", email = a.email));
                    }
                    ui.horizontal(|ui| {
                        if ui.button(tr("Manage usage")).on_hover_text(chatgpt::USAGE_URL).clicked() {
                            ui.ctx().open_url(egui::OpenUrl::new_tab(chatgpt::USAGE_URL));
                        }
                        if ui.button(tr("Sign out")).clicked() {
                            self.said = None;
                            self.leaving = runtime::spawn(ui.ctx(), chatgpt::sign_out(a.clone()));
                        }
                    });
                }
                _ => {
                    ui.label(RichText::new(tr("Use your ChatGPT plan")).strong());
                    note(ui, tr("No API key needed: requests count towards your own ChatGPT plan or credits. You sign in at OpenAI in your browser; SQLvanta never sees your password and keeps the sign-in encrypted in its vault."));
                    ui.add_space(4.0);
                    if sign_in_button(ui, true) {
                        self.begin(ui.ctx(), account.clone());
                    }
                    if let Some(a) = account.as_ref().filter(|a| !a.email.is_empty()) {
                        ui.horizontal_wrapped(|ui| {
                            note(ui, &tr!("Last signed in as {email}.", email = a.email));
                            if ui.small_button(tr("Use another account")).clicked() {
                                self.begin(ui.ctx(), None);
                            }
                        });
                    }
                }
            }
        });
        if let Some((said, error)) = &self.said {
            let color = if *error { theme::danger() } else { theme::success() };
            ui.add(egui::Label::new(RichText::new(said).color(color)).wrap().selectable(true));
        }
        if self.welcome {
            egui::Modal::new(egui::Id::unique("chatgpt-welcome")).show(ui.ctx(), |ui| {
                ui.set_max_width(380.0);
                ui.heading(tr("You're using your ChatGPT plan"));
                ui.add_space(4.0);
                ui.label(tr("The assistant's requests in SQLvanta now use your ChatGPT plan. You can see and limit this in the settings of ChatGPT, under Usage."));
                ui.add_space(8.0);
                if ui.button(tr("Got it")).clicked() {
                    self.welcome = false;
                }
            });
        }
        new
    }
}
