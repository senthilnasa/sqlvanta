//! The two request formats: Anthropic's Messages API and the OpenAI chat
//! completions that local servers and many services speak.

use std::time::Duration;

use serde_json::{json, Value};

use super::{http, sse, AssistError, CancellationToken, ProviderKind};

const ANTHROPIC_VERSION: &str = "2026-10-21";
/// Lets the API answer with another model when the safety classifiers of the
/// chosen one decline a harmless request.
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
const FALLBACK_MODELS: [&str; 7] = [
    "claude-fable-5-2",
    "claude-fable-5-1",
    "claude-opus-5-6",
    "claude-opus-5-5",
    "claude-opus-5",
    "claude-sonnet-5-6",
    "claude-sonnet-5-5",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

impl Role {
    fn name(self) -> &'static str {
        match self {
            Role::User => "user",
            Role::Assistant => "assistant",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub role: Role,
    pub text: String,
}

/// One request: instructions and the conversation so far.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Chat {
    pub system: String,
    pub messages: Vec<Message>,
}

impl Chat {
    /// Everything that is sent, as text for the user to read.
    pub fn preview(&self) -> String {
        let mut out = format!("=== Instructions ===\n{}\n", self.system);
        for m in &self.messages {
            let who = match m.role {
                Role::User => "You",
                Role::Assistant => "Assistant (earlier answer)",
            };
            out.push_str(&format!("\n=== {who} ===\n{}\n", m.text));
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub kind: ProviderKind,
    pub url: String,
    pub model: String,
    /// Longest silence from the server before giving up.
    pub idle_timeout: Duration,
    /// Most tokens of an answer (Anthropic requires a limit).
    pub max_tokens: u32,
}

impl Endpoint {
    pub fn new(kind: ProviderKind, url: &str, model: &str) -> Self {
        Self { kind, url: url.into(), model: model.into(), idle_timeout: Duration::from_secs(180), max_tokens: 32_000 }
    }
}

/// How an answer that arrived ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finish {
    Complete,
    /// It hit the length limit and stops in the middle.
    Truncated,
    /// The model declined; what arrived should not be relied on.
    Refused,
}

#[derive(Default)]
struct State {
    finish: Option<Finish>,
    done: bool,
}

struct Request {
    path: &'static str,
    headers: Vec<(&'static str, String)>,
    body: Value,
}

trait Provider: Send + Sync {
    fn request(&self, endpoint: &Endpoint, key: Option<&str>, chat: &Chat) -> Request;
    /// Read one event of the stream.
    fn event(&self, data: &Value, state: &mut State, text: &mut String) -> Result<(), AssistError>;
}

struct Anthropic;
struct OpenAi;

impl Provider for Anthropic {
    fn request(&self, endpoint: &Endpoint, key: Option<&str>, chat: &Chat) -> Request {
        let messages: Vec<Value> = chat.messages.iter().map(|m| json!({"role": m.role.name(), "content": m.text})).collect();
        let mut body = json!({
            "model": endpoint.model,
            "max_tokens": endpoint.max_tokens,
            "stream": true,
            "system": chat.system,
            "messages": messages,
        });
        let mut headers = vec![("anthropic-version", ANTHROPIC_VERSION.to_string())];
        if let Some(key) = key {
            headers.push(("x-api-key", key.to_string()));
        }
        if FALLBACK_MODELS.contains(&endpoint.model.as_str()) {
            headers.push(("anthropic-beta", FALLBACK_BETA.to_string()));
            body["fallbacks"] = json!("default");
        }
        Request { path: "/v1/messages", headers, body }
    }

    fn event(&self, data: &Value, state: &mut State, text: &mut String) -> Result<(), AssistError> {
        match data["type"].as_str().unwrap_or_default() {
            "content_block_start" if data["content_block"]["type"] == "text" => {
                text.push_str(data["content_block"]["text"].as_str().unwrap_or_default())
            }
            "content_block_delta" if data["delta"]["type"] == "text_delta" => {
                text.push_str(data["delta"]["text"].as_str().unwrap_or_default())
            }
            "message_delta" => match data["delta"]["stop_reason"].as_str() {
                Some("max_tokens" | "model_context_window_exceeded" | "pause_turn") => state.finish = Some(Finish::Truncated),
                Some("refusal") => state.finish = Some(Finish::Refused),
                Some(_) => state.finish = Some(Finish::Complete),
                None => {}
            },
            "message_stop" => state.done = true,
            "error" => {
                let kind = data["error"]["type"].as_str().unwrap_or_default();
                let message = message_of(data);
                return Err(match kind {
                    "overloaded_error" => AssistError::Overloaded(message),
                    "rate_limit_error" => AssistError::RateLimited { retry_after: None, message },
                    "authentication_error" => AssistError::BadKey(message),
                    _ => AssistError::Server { status: 200, message },
                });
            }
            _ => {}
        }
        Ok(())
    }
}

impl Provider for OpenAi {
    fn request(&self, endpoint: &Endpoint, key: Option<&str>, chat: &Chat) -> Request {
        let mut messages = vec![json!({"role": "system", "content": chat.system})];
        messages.extend(chat.messages.iter().map(|m| json!({"role": m.role.name(), "content": m.text})));
        let headers = key.map(|k| ("Authorization", format!("Bearer {k}"))).into_iter().collect();
        Request { path: "/chat/completions", headers, body: json!({"model": endpoint.model, "stream": true, "messages": messages}) }
    }

    fn event(&self, data: &Value, state: &mut State, text: &mut String) -> Result<(), AssistError> {
        if !data["error"].is_null() {
            return Err(AssistError::Server { status: 200, message: message_of(data) });
        }
        let choice = &data["choices"][0];
        text.push_str(choice["delta"]["content"].as_str().unwrap_or_default());
        match choice["finish_reason"].as_str() {
            Some("length") => state.finish = Some(Finish::Truncated),
            Some("content_filter") => state.finish = Some(Finish::Refused),
            Some(_) => state.finish = Some(Finish::Complete),
            None => {}
        }
        Ok(())
    }
}

/// The message of an error body, in any of the shapes servers use.
fn message_of(v: &Value) -> String {
    let e = &v["error"];
    let text = e["message"].as_str().or(e.as_str()).or(v["message"].as_str()).unwrap_or("no details");
    text.chars().take(300).collect()
}

/// Send `chat` and pass the answer to `on_text` as it arrives. Cancelling
/// drops the connection.
pub async fn stream(
    endpoint: &Endpoint,
    key: Option<&str>,
    chat: &Chat,
    cancel: &CancellationToken,
    mut on_text: impl FnMut(&str) + Send,
) -> Result<Finish, AssistError> {
    let key = key.map(str::trim).filter(|k| !k.is_empty());
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(AssistError::Cancelled),
        r = run(endpoint, key, chat, &mut on_text) => r,
    };
    // Some servers quote the key back in their complaint.
    result.map_err(|e| scrub(e, key))
}

fn scrub(error: AssistError, key: Option<&str>) -> AssistError {
    let Some(key) = key.filter(|k| k.len() >= 4) else { return error };
    let clean = |s: String| s.replace(key, "***");
    use AssistError::*;
    match error {
        BadKey(m) => BadKey(clean(m)),
        RateLimited { retry_after, message } => RateLimited { retry_after, message: clean(message) },
        Overloaded(m) => Overloaded(clean(m)),
        NotFound(m) => NotFound(clean(m)),
        Server { status, message } => Server { status, message: clean(message) },
        other => other,
    }
}

async fn run(endpoint: &Endpoint, key: Option<&str>, chat: &Chat, on_text: &mut (impl FnMut(&str) + Send)) -> Result<Finish, AssistError> {
    if endpoint.model.is_empty() {
        return Err(AssistError::Invalid("No model is set. Choose one in Preferences → Assistant.".into()));
    }
    let url = http::Url::parse(&endpoint.url)?;
    if key.is_none() && (endpoint.kind == ProviderKind::Anthropic && !url.is_local()) {
        return Err(AssistError::NoKey);
    }
    let provider: &dyn Provider = match endpoint.kind {
        ProviderKind::Anthropic => &Anthropic,
        ProviderKind::OpenAiCompatible => &OpenAi,
    };
    let request = provider.request(endpoint, key, chat);
    let headers: Vec<(&str, &str)> = request.headers.iter().map(|(n, v)| (*n, v.as_str())).collect();
    let body = serde_json::to_vec(&request.body).map_err(|e| AssistError::Protocol(e.to_string()))?;
    let mut response = http::post(&url, request.path, &headers, &body, endpoint.idle_timeout).await?;
    if response.status != 200 {
        return Err(failure(&mut response, key.is_some()).await);
    }

    let mut events = sse::Decoder::default();
    let mut state = State::default();
    let mut ended = false;
    while !state.done && !ended {
        let (batch, cut) = match response.chunk().await {
            Ok(Some(bytes)) => (events.feed(&bytes).map_err(|()| AssistError::Protocol("an event is too long".into()))?, None),
            Ok(None) => {
                ended = true;
                (events.finish(), None)
            }
            // A server that ends the answer and drops the line is fine.
            Err(e) => {
                ended = true;
                (events.finish(), Some(e))
            }
        };
        let mut text = String::new();
        for data in batch {
            if data.trim() == "[DONE]" {
                state.done = true;
                break;
            }
            let value: Value = serde_json::from_str(&data).map_err(|e| AssistError::Protocol(e.to_string()))?;
            let read = provider.event(&value, &mut state, &mut text);
            if read.is_err() {
                on_text(&text);
            }
            read?;
        }
        if !text.is_empty() {
            on_text(&text);
        }
        if let (Some(e), false, None) = (cut, state.done, state.finish) {
            return Err(e);
        }
    }
    match state.finish {
        Some(f) => Ok(f),
        // `[DONE]` without a reason is how a few servers finish.
        None if state.done && endpoint.kind == ProviderKind::OpenAiCompatible => Ok(Finish::Complete),
        None => Err(AssistError::Cut),
    }
}

/// What a status other than 200 means.
async fn failure(response: &mut http::Response, had_key: bool) -> AssistError {
    let mut body = Vec::new();
    while body.len() < 64 * 1024 {
        match response.chunk().await {
            Ok(Some(b)) => body.extend(b),
            _ => break,
        }
    }
    let message = match serde_json::from_slice::<Value>(&body) {
        Ok(v) => message_of(&v),
        Err(_) => String::from_utf8_lossy(&body).split_whitespace().collect::<Vec<_>>().join(" ").chars().take(300).collect(),
    };
    match response.status {
        401 | 403 if !had_key => AssistError::NoKey,
        401 | 403 => AssistError::BadKey(message),
        404 => AssistError::NotFound(message),
        429 => AssistError::RateLimited { retry_after: response.retry_after, message },
        503 | 529 => AssistError::Overloaded(message),
        status => AssistError::Server { status, message },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallbacks_only_for_models_that_take_them() {
        let chat = Chat::default();
        let with = Anthropic.request(&Endpoint::new(ProviderKind::Anthropic, "", "claude-opus-5-6"), Some("k"), &chat);
        assert_eq!(with.body["fallbacks"], "default");
        assert!(with.headers.iter().any(|h| h.0 == "anthropic-beta"));
        let without = Anthropic.request(&Endpoint::new(ProviderKind::Anthropic, "", "claude-haiku-4-5"), Some("k"), &chat);
        assert!(without.body.get("fallbacks").is_none() && !without.headers.iter().any(|h| h.0 == "anthropic-beta"));
    }
}
