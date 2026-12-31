//! The two request formats: Anthropic's Messages API and the OpenAI chat
//! completions that local servers and many services speak.

use std::time::Duration;

use serde_json::{json, Value};

use super::{http, server, sse, AssistError, CancellationToken, ProviderKind, ServerInfo};

pub(super) const ANTHROPIC_VERSION: &str = "2026-10-21";
/// Lets the API answer with another model when the safety classifiers of the
/// chosen one decline a harmless request.
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
/// Room kept for an answer when sizing Ollama's context, and the least that
/// is still worth asking with.
const ANSWER_TOKENS: usize = 4096;
pub(super) const LEAST_ANSWER_TOKENS: usize = 1024;
/// Ollama reloads the model when the size changes, so sizes come in steps.
const CONTEXT_STEP: usize = 2048;
const LEAST_CONTEXT: usize = 8192;
/// Fewer bytes per token than this is what real tokenisers give; a server
/// that counted far fewer tokens has not read everything.
const CUT_BYTES_PER_TOKEN: usize = 6;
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
    fn bytes(&self) -> usize {
        self.system.len() + self.messages.iter().map(|m| m.text.len()).sum::<usize>()
    }

    /// About how many tokens a model reads for this, erring upwards.
    pub fn estimated_tokens(&self) -> usize {
        self.bytes() / 3 + 8 * (self.messages.len() + 1)
    }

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
    /// What a compatible address is; `None` = ask it first.
    pub server: Option<ServerInfo>,
    /// Plain HTTP may be used on the own network.
    pub own_network_http: bool,
}

impl Endpoint {
    pub fn new(kind: ProviderKind, url: &str, model: &str) -> Self {
        Self {
            kind,
            url: url.into(),
            model: model.into(),
            idle_timeout: Duration::from_secs(180),
            max_tokens: 32_000,
            server: None,
            own_network_http: false,
        }
    }

    pub(crate) fn address(&self) -> Result<http::Url, AssistError> {
        if self.own_network_http {
            http::Url::parse_own_network(&self.url)
        } else {
            http::Url::parse(&self.url)
        }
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
    /// The model said it will not, in the field for that.
    refused: bool,
    /// Tokens of the request, as the server counted them.
    read: Option<u64>,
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
struct ChatGpt;
struct Ollama {
    context: Option<u32>,
}

/// The size of context to ask Ollama for, or why the request cannot fit.
fn context_size(endpoint: &Endpoint, chat: &Chat, most: Option<u32>) -> Result<usize, AssistError> {
    let needed = chat.estimated_tokens();
    let answer = ANSWER_TOKENS.min(endpoint.max_tokens as usize);
    let wanted = (needed + answer).next_multiple_of(CONTEXT_STEP).max(LEAST_CONTEXT);
    let Some(most) = most.map(|m| m as usize) else { return Ok(wanted) };
    if needed + LEAST_ANSWER_TOKENS > most {
        return Err(AssistError::Invalid(format!(
            "The request (about {needed} tokens) does not fit the {most} tokens this model can read. Clear the conversation, send less, or choose a model with a longer context."
        )));
    }
    Ok(wanted.min(most))
}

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
        let headers = server::auth(ProviderKind::OpenAiCompatible, key);
        let body = json!({"model": endpoint.model, "stream": true, "messages": messages, "stream_options": {"include_usage": true}});
        Request { path: "/chat/completions", headers, body }
    }

    fn event(&self, data: &Value, state: &mut State, text: &mut String) -> Result<(), AssistError> {
        if !data["error"].is_null() {
            return Err(AssistError::Server { status: 200, message: message_of(data) });
        }
        if let Some(n) = data["usage"]["prompt_tokens"].as_u64() {
            state.read = Some(n);
        }
        let choice = &data["choices"][0];
        // A server that does not stream sends a `message` instead.
        let said = if choice["delta"].is_null() { &choice["message"] } else { &choice["delta"] };
        text.push_str(said["content"].as_str().unwrap_or_default());
        if let Some(refusal) = said["refusal"].as_str().filter(|r| !r.is_empty()) {
            text.push_str(refusal);
            state.refused = true;
        }
        match choice["finish_reason"].as_str() {
            Some("length") => state.finish = Some(Finish::Truncated),
            Some("content_filter") => state.finish = Some(Finish::Refused),
            Some(_) => state.finish = Some(Finish::Complete),
            None => {}
        }
        Ok(())
    }
}

impl Provider for ChatGpt {
    fn request(&self, endpoint: &Endpoint, key: Option<&str>, chat: &Chat) -> Request {
        let input: Vec<Value> = chat.messages.iter().map(|m| json!({"role": m.role.name(), "content": m.text})).collect();
        // Not kept by OpenAI, and no tools: the answer is text.
        let body = json!({"model": endpoint.model, "instructions": chat.system, "input": input, "store": false, "stream": true});
        Request { path: "/responses", headers: server::auth(ProviderKind::ChatGpt, key), body }
    }

    fn event(&self, data: &Value, state: &mut State, text: &mut String) -> Result<(), AssistError> {
        let response = &data["response"];
        match data["type"].as_str().unwrap_or_default() {
            "response.output_text.delta" => text.push_str(data["delta"].as_str().unwrap_or_default()),
            "response.refusal.delta" => {
                text.push_str(data["delta"].as_str().unwrap_or_default());
                state.refused = true;
            }
            "response.completed" => {
                state.read = response["usage"]["input_tokens"].as_u64();
                state.finish = Some(Finish::Complete);
                state.done = true;
            }
            "response.incomplete" => {
                let refused = response["incomplete_details"]["reason"] == "content_filter";
                state.finish = Some(if refused { Finish::Refused } else { Finish::Truncated });
                state.done = true;
            }
            "response.failed" => return Err(plan_error(200, &response["error"], message_of(response))),
            // The code is beside the message, or in an error of its own.
            "error" => {
                let error = if data["error"].is_object() { &data["error"] } else { data };
                return Err(plan_error(200, error, message_of(data)));
            }
            _ => {}
        }
        Ok(())
    }
}

/// What OpenAI's codes for the use of a ChatGPT plan mean to the user.
fn plan_error(status: u16, error: &Value, message: String) -> AssistError {
    match (error["code"].as_str().unwrap_or_default(), status) {
        ("subscription_sharing_usage_limit_exceeded", _) => AssistError::PlanLimit(message),
        ("subscription_sharing_usage_unavailable" | "subscription_sharing_user_unavailable", _) | (_, 503 | 529) => {
            AssistError::Overloaded(message)
        }
        ("subscription_sharing_invalid_user", _) | (_, 401) => AssistError::SignInEnded(message),
        ("subscription_sharing_user_not_eligible", _) => {
            AssistError::Invalid(format!("This ChatGPT account or workspace may not be used in other apps. ({message})"))
        }
        (_, 404) => AssistError::NotFound(message),
        (_, 429) => AssistError::RateLimited { retry_after: None, message },
        _ => AssistError::Server { status, message },
    }
}

impl Ollama {
    fn request(&self, endpoint: &Endpoint, key: Option<&str>, chat: &Chat) -> Result<Request, AssistError> {
        let mut messages = vec![json!({"role": "system", "content": chat.system})];
        messages.extend(chat.messages.iter().map(|m| json!({"role": m.role.name(), "content": m.text})));
        let body = json!({
            "model": endpoint.model,
            "stream": true,
            "messages": messages,
            // Fail rather than drop part of the request without a word.
            "truncate": false,
            "shift": false,
            "options": {"num_ctx": context_size(endpoint, chat, self.context)?},
        });
        Ok(Request { path: "/api/chat", headers: server::auth(ProviderKind::OpenAiCompatible, key), body })
    }

    /// One line of the answer.
    fn event(&self, data: &Value, state: &mut State, text: &mut String) -> Result<(), AssistError> {
        if !data["error"].is_null() {
            return Err(AssistError::Server { status: 200, message: message_of(data) });
        }
        text.push_str(data["message"]["content"].as_str().unwrap_or_default());
        if data["done"] == true {
            state.done = true;
            state.finish = Some(if data["done_reason"] == "length" { Finish::Truncated } else { Finish::Complete });
        }
        Ok(())
    }
}

/// The message of an error body, in any of the shapes servers use.
fn message_of(v: &Value) -> String {
    // Gemini wraps the error in a list.
    let v = v.get(0).unwrap_or(v);
    let e = &v["error"];
    let detail = &v["detail"];
    let known = e["message"].as_str().or(e.as_str()).or(v["message"].as_str());
    let text = known.or(detail.as_str()).or(detail[0]["msg"].as_str()).map(str::to_string);
    let text =
        text.unwrap_or_else(
            || if v.is_null() || v.as_object().is_some_and(|o| o.is_empty()) { "no details".into() } else { v.to_string() },
        );
    text.chars().take(300).collect()
}

/// Drops the reasoning some servers put at the start of an answer, between
/// `<think>` and `</think>`, however it is cut into pieces.
#[derive(Default)]
struct Thinking {
    held: String,
    state: Think,
}

#[derive(Default, PartialEq)]
enum Think {
    #[default]
    Start,
    Inside,
    Over,
}

impl Thinking {
    const OPEN: &'static str = "<think>";
    const CLOSE: &'static str = "</think>";

    /// What of `piece` belongs to the answer.
    fn feed(&mut self, piece: String) -> String {
        if self.state == Think::Over {
            return piece;
        }
        self.held.push_str(&piece);
        if self.state == Think::Start {
            let start = self.held.trim_start();
            if start.starts_with(Self::OPEN) {
                self.state = Think::Inside;
            } else if Self::OPEN.starts_with(start) {
                return String::new();
            } else {
                self.state = Think::Over;
                return std::mem::take(&mut self.held);
            }
        }
        match self.held.find(Self::CLOSE) {
            Some(i) => {
                self.state = Think::Over;
                let rest = self.held[i + Self::CLOSE.len()..].trim_start().to_string();
                self.held.clear();
                rest
            }
            None => String::new(),
        }
    }

    /// Text held back that turned out to be no reasoning.
    fn finish(&mut self) -> String {
        match self.state {
            Think::Start => std::mem::take(&mut self.held),
            _ => String::new(),
        }
    }
}

/// Send `chat` and pass the answer to `on_text` as it arrives. Cancelling
/// drops the connection.
pub async fn stream(
    endpoint: &Endpoint,
    key: Option<&str>,
    chat: &Chat,
    cancel: &CancellationToken,
    on_text: impl FnMut(&str) + Send,
) -> Result<Finish, AssistError> {
    stream_noted(endpoint, key, chat, cancel, on_text, |_| {}).await
}

/// [`stream`], and pass to `on_note` what the user should know about how the
/// request was handled.
pub async fn stream_noted(
    endpoint: &Endpoint,
    key: Option<&str>,
    chat: &Chat,
    cancel: &CancellationToken,
    mut on_text: impl FnMut(&str) + Send,
    mut on_note: impl FnMut(String) + Send,
) -> Result<Finish, AssistError> {
    let key = key.map(str::trim).filter(|k| !k.is_empty());
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(AssistError::Cancelled),
        r = run(endpoint, key, chat, &mut on_text, &mut on_note) => r,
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
        SignInEnded(m) => SignInEnded(clean(m)),
        PlanLimit(m) => PlanLimit(clean(m)),
        other => other,
    }
}

async fn run(
    endpoint: &Endpoint,
    key: Option<&str>,
    chat: &Chat,
    on_text: &mut (impl FnMut(&str) + Send),
    on_note: &mut (impl FnMut(String) + Send),
) -> Result<Finish, AssistError> {
    if endpoint.model.is_empty() {
        return Err(AssistError::Invalid("No model is set. Choose one in Preferences, Assistant.".into()));
    }
    let url = endpoint.address()?;
    if key.is_none() && (endpoint.kind == ProviderKind::Anthropic && !url.is_local()) {
        return Err(AssistError::NoKey);
    }
    if key.is_none() && endpoint.kind == ProviderKind::ChatGpt {
        return Err(AssistError::NoSignIn);
    }
    let info = match &endpoint.server {
        Some(info) => info.clone(),
        None => server::probe(endpoint, key).await,
    };
    let ollama = Ollama { context: info.context };
    let provider: &dyn Provider = match endpoint.kind {
        ProviderKind::Anthropic => &Anthropic,
        ProviderKind::OpenAiCompatible => &OpenAi,
        ProviderKind::ChatGpt => &ChatGpt,
    };
    let (url, mut request) = match info.ollama && endpoint.kind == ProviderKind::OpenAiCompatible {
        true => (server::ollama_root(&url), ollama.request(endpoint, key, chat)?),
        false => (url, provider.request(endpoint, key, chat)),
    };
    let mut response = send(&url, &request, endpoint.idle_timeout).await?;
    // Not every server takes the request for a token count.
    if matches!(response.status, 400 | 422) && request.body.as_object_mut().is_some_and(|b| b.remove("stream_options").is_some()) {
        response = send(&url, &request, endpoint.idle_timeout).await?;
    }
    if response.status != 200 {
        return Err(failure(&mut response, endpoint.kind, key.is_some()).await);
    }
    // A server that ignores `stream` sends the whole answer as one body.
    if response.content_type.starts_with("application/json") && request.path != "/api/chat" {
        return whole(&mut response, provider, endpoint.kind, on_text).await;
    }

    let lines = request.path == "/api/chat";
    let mut events = if lines { sse::Decoder::lines() } else { sse::Decoder::default() };
    let mut state = State::default();
    let mut thinking = Thinking::default();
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
            let read = if lines { ollama.event(&value, &mut state, &mut text) } else { provider.event(&value, &mut state, &mut text) };
            if read.is_err() {
                on_text(&text);
            }
            read?;
        }
        if endpoint.kind == ProviderKind::OpenAiCompatible {
            text = thinking.feed(text);
        }
        if state.done || ended {
            text.push_str(&thinking.finish());
        }
        if !text.is_empty() {
            on_text(&text);
        }
        if let (Some(e), false, None) = (cut, state.done, state.finish) {
            return Err(e);
        }
    }
    if let Some(note) = state.read.and_then(|read| cut_short(chat, read)) {
        on_note(note);
    }
    // A server that finishes without `[DONE]` or a closing line.
    let held = thinking.finish();
    if !held.is_empty() {
        on_text(&held);
    }
    match state.finish {
        _ if state.refused => Ok(Finish::Refused),
        Some(f) => Ok(f),
        // `[DONE]` without a reason is how a few servers finish.
        None if state.done && endpoint.kind == ProviderKind::OpenAiCompatible => Ok(Finish::Complete),
        None => Err(AssistError::Cut),
    }
}

async fn read_body(response: &mut http::Response, most: usize) -> Vec<u8> {
    let mut body = Vec::new();
    while body.len() < most {
        match response.chunk().await {
            Ok(Some(b)) => body.extend(b),
            _ => break,
        }
    }
    body
}

/// An answer that came in one piece.
async fn whole(
    response: &mut http::Response,
    provider: &dyn Provider,
    kind: ProviderKind,
    on_text: &mut (impl FnMut(&str) + Send),
) -> Result<Finish, AssistError> {
    let body = read_body(response, 4 * 1024 * 1024).await;
    let value: Value = serde_json::from_slice(&body).map_err(|e| AssistError::Protocol(e.to_string()))?;
    let mut state = State::default();
    let mut text = String::new();
    match kind {
        ProviderKind::OpenAiCompatible => {
            provider.event(&value, &mut state, &mut text)?;
            let mut thinking = Thinking::default();
            text = thinking.feed(text);
            text.push_str(&thinking.finish());
        }
        // It is only ever asked to stream.
        ProviderKind::ChatGpt => return Err(plan_error(200, &value["error"], message_of(&value))),
        ProviderKind::Anthropic => {
            if !value["error"].is_null() {
                return Err(AssistError::Server { status: 200, message: message_of(&value) });
            }
            let blocks = value["content"].as_array().into_iter().flatten();
            text = blocks.filter_map(|b| b["text"].as_str()).collect();
            let data = json!({"type": "message_delta", "delta": {"stop_reason": value["stop_reason"]}});
            provider.event(&data, &mut state, &mut String::new())?;
        }
    }
    on_text(&text);
    match state.finish {
        _ if state.refused => Ok(Finish::Refused),
        Some(f) => Ok(f),
        None => Err(AssistError::Cut),
    }
}

async fn send(url: &http::Url, request: &Request, idle: Duration) -> Result<http::Response, AssistError> {
    let headers: Vec<(&str, &str)> = request.headers.iter().map(|(n, v)| (*n, v.as_str())).collect();
    let body = serde_json::to_vec(&request.body).map_err(|e| AssistError::Protocol(e.to_string()))?;
    http::post(url, request.path, &headers, &body, idle).await
}

/// A warning when the server counted far fewer tokens than were sent.
fn cut_short(chat: &Chat, read: u64) -> Option<String> {
    let least = chat.bytes() / CUT_BYTES_PER_TOKEN;
    (least > 1000 && read < least as u64).then(|| {
        format!(
            "The server read only {read} tokens of a request of about {}. It probably cut the request, so the answer may ignore the instructions or the schema. Raise the server's context length.",
            chat.estimated_tokens()
        )
    })
}

/// What a status other than 200 means.
async fn failure(response: &mut http::Response, kind: ProviderKind, had_key: bool) -> AssistError {
    if let (300..=399, Some(to)) = (response.status, &response.location) {
        // Not followed: the key belongs to the address it was saved for.
        let message = format!("the address moved to {to}. If that is right, put it in Preferences, Assistant.");
        return AssistError::Server { status: response.status, message };
    }
    let body = read_body(response, 64 * 1024).await;
    let value = serde_json::from_slice::<Value>(&body);
    let message = match &value {
        Ok(v) => message_of(v),
        Err(_) => String::from_utf8_lossy(&body).split_whitespace().collect::<Vec<_>>().join(" ").chars().take(300).collect(),
    };
    if kind == ProviderKind::ChatGpt {
        return match plan_error(response.status, &value.unwrap_or_default()["error"], message) {
            AssistError::RateLimited { message, .. } => AssistError::RateLimited { retry_after: response.retry_after, message },
            other => other,
        };
    }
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

    #[test]
    fn answers_and_errors_of_a_chatgpt_plan() {
        let chat = Chat { system: "sys".into(), messages: vec![Message { role: Role::User, text: "hi".into() }] };
        let r = ChatGpt.request(&Endpoint::new(ProviderKind::ChatGpt, "", "m"), Some("t"), &chat);
        assert_eq!(
            r.body,
            json!({"model": "m", "instructions": "sys", "input": [{"role": "user", "content": "hi"}], "store": false, "stream": true})
        );
        assert_eq!((r.path, r.headers[0].1.as_str()), ("/responses", "Bearer t"));
        let read = |events: &[Value]| {
            let (mut state, mut text) = (State::default(), String::new());
            events.iter().try_for_each(|e| ChatGpt.event(e, &mut state, &mut text)).map(|()| (text, state.finish, state.refused))
        };
        let delta = json!({"type": "response.output_text.delta", "delta": "SELECT 1"});
        let done = json!({"type": "response.completed", "response": {"usage": {"input_tokens": 5}}});
        assert_eq!(
            read(&[json!({"type": "response.created"}), delta.clone(), done]).unwrap(),
            ("SELECT 1".into(), Some(Finish::Complete), false)
        );
        let cut = json!({"type": "response.incomplete", "response": {"incomplete_details": {"reason": "max_output_tokens"}}});
        assert_eq!(read(&[delta, cut]).unwrap().1, Some(Finish::Truncated));
        let limit = json!({"code": "subscription_sharing_usage_limit_exceeded", "message": "limit"});
        for event in [json!({"type": "response.failed", "response": {"error": limit}}), json!({"type": "error", "error": limit})] {
            assert_eq!(read(&[event]).unwrap_err(), AssistError::PlanLimit("limit".into()));
        }
        assert!(matches!(plan_error(401, &Value::Null, String::new()), AssistError::SignInEnded(_)));
        assert!(matches!(plan_error(503, &Value::Null, String::new()), AssistError::Overloaded(_)));
    }
}
