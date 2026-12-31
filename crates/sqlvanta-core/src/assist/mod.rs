//! The optional AI assistant: configuration, the providers it can talk to,
//! and what is shared with them.
//!
//! It is off until the user sets it up with their own key, and every request
//! comes from a user action. Nothing here runs SQL: answers are text.

pub mod chatgpt;
mod context;
mod gather;
pub(crate) mod http;
mod nosql;
mod prompts;
mod provider;
mod redact;
mod server;
mod sse;

pub use context::{build_schema, render_samples, Schema, SchemaContext, TableFk, TableInfo, MAX_SCHEMA_CHARS};
pub use gather::{read_indexes, read_outline, read_plan, read_rows, read_samples, read_schema};
pub use nosql::{
    describe_collection, key_patterns, mongo_explainable, read_collections, read_key_samples, read_keys, read_mongo_plan,
    read_mongo_samples, runnable, tidy,
};
pub use prompts::{
    compose, explainable, plan_text, user_message, Action, Fit, Inputs, Language, Materials, Prepared, Turn, MAX_PART_CHARS,
};
pub use provider::{stream, stream_noted, Chat, Endpoint, Finish, Message, Role};
pub use redact::Redactor;
pub use server::{list_models, preselect, probe, ServerInfo};
pub use tokio_util::sync::CancellationToken;

use serde::{Deserialize, Serialize};

pub const ANTHROPIC_URL: &str = "https://api.anthropic.com";
pub const ANTHROPIC_MODEL: &str = "claude-opus-5-6";
/// A local Ollama server.
pub const OPENAI_URL: &str = "http://localhost:11434/v1";
pub const OPENAI_MODEL: &str = "llama3.2";
/// Addresses of common compatible servers, to start from.
pub const ADDRESS_PRESETS: [(&str, &str); 5] = [
    ("Ollama", OPENAI_URL),
    ("LM Studio", "http://localhost:1234/v1"),
    ("OpenAI", "https://api.openai.com/v1"),
    ("Google Gemini", "https://generativelanguage.googleapis.com/v1beta/openai"),
    ("Azure OpenAI (put your resource name in)", "https://YOUR-RESOURCE.openai.azure.com/openai/v1"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    #[default]
    Anthropic,
    OpenAiCompatible,
    /// The user's own ChatGPT plan, after "Continue with ChatGPT".
    ChatGpt,
}

impl ProviderKind {
    pub const ALL: [Self; 3] = [Self::Anthropic, Self::ChatGpt, Self::OpenAiCompatible];

    pub fn label(self) -> &'static str {
        match self {
            Self::Anthropic => "Anthropic Claude",
            Self::OpenAiCompatible => "OpenAI-compatible endpoint",
            Self::ChatGpt => "ChatGPT plan",
        }
    }
}

/// The assistant's preferences. The API key is not here: it is in the vault.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AssistConfig {
    pub enabled: bool,
    pub provider: ProviderKind,
    pub anthropic_model: String,
    pub openai_model: String,
    /// Empty until the account's list of models was read.
    pub chatgpt_model: String,
    /// Base URL of the OpenAI-compatible API, up to and including `/v1`.
    pub openai_url: String,
    /// Allow plain `http://` to a server on the own network.
    pub own_network_http: bool,
    /// Send table and column names with requests.
    pub share_schema: bool,
    /// Send a few rows of the tables a request is about.
    pub share_samples: bool,
    /// Most characters of schema in a request; 0 = chosen by where it goes.
    pub schema_chars: usize,
}

impl Default for AssistConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: ProviderKind::default(),
            anthropic_model: ANTHROPIC_MODEL.into(),
            openai_model: OPENAI_MODEL.into(),
            chatgpt_model: String::new(),
            openai_url: OPENAI_URL.into(),
            own_network_http: false,
            share_schema: true,
            share_samples: false,
            schema_chars: 0,
        }
    }
}

impl AssistConfig {
    pub fn endpoint(&self) -> Endpoint {
        let (url, model) = match self.provider {
            ProviderKind::Anthropic => (ANTHROPIC_URL, &self.anthropic_model),
            ProviderKind::OpenAiCompatible => (self.openai_url.as_str(), &self.openai_model),
            ProviderKind::ChatGpt => (chatgpt::API_URL, &self.chatgpt_model),
        };
        Endpoint { own_network_http: self.own_network_http, ..Endpoint::new(self.provider, url.trim(), model.trim()) }
    }

    /// The vault entry of the key. It is bound to the host, so that changing
    /// the address never sends a stored key somewhere else, and a key saved
    /// for `https://` is not sent unencrypted.
    pub fn vault_entry(&self) -> String {
        let open = |u: &http::Url| if u.tls || u.is_local() { "" } else { "http://" };
        let host = self.endpoint().address().map(|u| format!("{}{}", open(&u), u.authority())).unwrap_or_default();
        let kind = match self.provider {
            ProviderKind::Anthropic => "anthropic",
            ProviderKind::OpenAiCompatible => "openai",
            ProviderKind::ChatGpt => return chatgpt::VAULT_ENTRY.into(),
        };
        format!("assistant:{kind}:{host}")
    }

    /// Whether a key is expected. Local servers usually want none.
    pub fn needs_key(&self) -> bool {
        self.provider != ProviderKind::OpenAiCompatible || !self.endpoint().address().is_ok_and(|u| u.is_local() || !u.tls)
    }

    /// Requests leave this computer unencrypted.
    pub fn is_open(&self) -> bool {
        self.endpoint().address().is_ok_and(|u| !u.tls && !u.is_local())
    }

    /// The host requests go to, or why the address cannot be used.
    pub fn host(&self) -> Result<String, AssistError> {
        self.endpoint().address().map(|u| u.authority())
    }

    /// Most characters of schema in a request: more for a hosted model,
    /// which reads far more than a local one.
    pub fn schema_limit(&self) -> usize {
        match self.schema_chars {
            0 if self.is_local() || self.is_open() => MAX_SCHEMA_CHARS,
            0 => 4 * MAX_SCHEMA_CHARS,
            n => n.clamp(2_000, 400_000),
        }
    }

    pub fn is_local(&self) -> bool {
        self.endpoint().address().is_ok_and(|u| u.is_local())
    }
}

/// Why a request failed, in words for the user. Never holds the key.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AssistError {
    #[error("No API key is saved for this provider. Add one in Preferences, Assistant.")]
    NoKey,
    #[error("The server did not accept the API key. Check it in Preferences, Assistant. ({0})")]
    BadKey(String),
    #[error("You are not signed in to ChatGPT. Use “Continue with ChatGPT” in Preferences, Assistant.")]
    NoSignIn,
    #[error("The ChatGPT sign-in has ended. Use “Continue with ChatGPT” in Preferences, Assistant, again. ({0})")]
    SignInEnded(String),
    #[error("Usage limit reached: the limit of your ChatGPT plan, or the one set for SQLvanta. See chatgpt.com/settings/usage. ({0})")]
    PlanLimit(String),
    #[error("The provider's rate limit or quota was reached. Wait{} and try again. ({message})", after(.retry_after))]
    RateLimited { retry_after: Option<u64>, message: String },
    #[error("The provider is overloaded at the moment. Try again shortly. ({0})")]
    Overloaded(String),
    #[error("Not found: check the model name and the address. ({0})")]
    NotFound(String),
    #[error("The server answered with error {status}: {message}")]
    Server { status: u16, message: String },
    #[error("Cannot reach {host}. Are you offline, or is the server not running? ({reason})")]
    Offline { host: String, reason: String },
    #[error("No answer from {0} in time.")]
    Timeout(String),
    #[error("The connection closed before the answer was complete.")]
    Cut,
    #[error("{0}")]
    Invalid(String),
    #[error("The answer could not be read: {0}")]
    Protocol(String),
    #[error("Stopped")]
    Cancelled,
}

fn after(seconds: &Option<u64>) -> String {
    seconds.map(|s| format!(" {s} s")).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn off_and_without_samples_by_default() {
        let c = AssistConfig::default();
        assert!(!c.enabled && !c.share_samples && c.share_schema);
        assert_eq!(c.anthropic_model, "claude-opus-5-6");
    }

    #[test]
    fn the_presets_are_usable_addresses() {
        for (name, url) in ADDRESS_PRESETS {
            assert!(http::Url::parse(url).is_ok(), "{name}");
        }
    }

    #[test]
    fn the_key_is_bound_to_the_host() {
        let mut c = AssistConfig { provider: ProviderKind::OpenAiCompatible, ..Default::default() };
        let local = c.vault_entry();
        assert!(!c.needs_key());
        c.openai_url = "https://api.example.com/v1".into();
        assert_ne!(c.vault_entry(), local);
        assert!(c.needs_key());
        c.openai_url = "https://10.0.0.20:11434/v1".into();
        let encrypted = c.vault_entry();
        c.openai_url = "http://10.0.0.20:11434/v1".into();
        assert!(c.host().is_err() && !c.is_open(), "off by default");
        c.own_network_http = true;
        assert!(c.host().is_ok() && c.is_open() && !c.is_local() && !c.needs_key());
        assert_ne!(c.vault_entry(), encrypted, "a key saved for https is not sent over http");
        c.provider = ProviderKind::Anthropic;
        assert_eq!(c.vault_entry(), "assistant:anthropic:api.anthropic.com");
    }
}
