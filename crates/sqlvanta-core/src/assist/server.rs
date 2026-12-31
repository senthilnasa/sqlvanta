//! What an OpenAI-compatible address is: Ollama needs its own API to be told
//! how much to read, and every server can say which models it has.

use std::time::Duration;

use serde_json::{json, Value};

use super::{http, AssistError, Endpoint, ProviderKind};

/// Longest wait for a question about the server itself.
const ASK: Duration = Duration::from_secs(5);
const MAX_BODY: usize = 4 * 1024 * 1024;

/// What a compatible address turned out to be.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerInfo {
    pub ollama: bool,
    /// Most tokens the model can read and write together, when the server says.
    pub context: Option<u32>,
}

/// The address of Ollama's own API: the one in the settings without `/v1`.
pub(super) fn ollama_root(url: &http::Url) -> http::Url {
    let mut root = url.clone();
    root.path = url.path.strip_suffix("/v1").unwrap_or(&url.path).to_string();
    root
}

/// Services that are known not to be Ollama and are not asked.
fn hosted(host: &str) -> bool {
    host == "api.openai.com" || host.ends_with(".googleapis.com") || host.ends_with(".openai.azure.com")
}

pub(super) fn auth(kind: ProviderKind, key: Option<&str>) -> Vec<(&'static str, String)> {
    match (kind, key) {
        (ProviderKind::Anthropic, key) => {
            let mut h = vec![("anthropic-version", super::provider::ANTHROPIC_VERSION.to_string())];
            h.extend(key.map(|k| ("x-api-key", k.to_string())));
            h
        }
        (ProviderKind::OpenAiCompatible | ProviderKind::ChatGpt, key) => {
            key.map(|k| ("Authorization", format!("Bearer {k}"))).into_iter().collect()
        }
    }
}

/// Status and JSON body of a short request.
async fn ask(url: &http::Url, path: &str, headers: &[(&str, String)], body: Option<&Value>) -> Result<(u16, Vec<u8>), AssistError> {
    let headers: Vec<(&str, &str)> = headers.iter().map(|(n, v)| (*n, v.as_str())).collect();
    let work = async {
        let mut response = match body {
            Some(b) => http::post(url, path, &headers, b.to_string().as_bytes(), ASK).await?,
            None => http::get(url, path, &headers, ASK).await?,
        };
        let mut out = Vec::new();
        while let Some(piece) = response.chunk().await? {
            out.extend(piece);
            if out.len() > MAX_BODY {
                return Err(AssistError::Protocol("the response is too long".into()));
            }
        }
        Ok((response.status, out))
    };
    tokio::time::timeout(ASK, work).await.map_err(|_| AssistError::Timeout(url.authority()))?
}

/// Whether the address is an Ollama server, and how much its model can read.
/// Anything that cannot be found out counts as "not Ollama": the request
/// itself then says what is wrong.
pub async fn probe(endpoint: &Endpoint, key: Option<&str>) -> ServerInfo {
    let none = ServerInfo::default();
    let Ok(url) = endpoint.address() else { return none };
    if endpoint.kind != ProviderKind::OpenAiCompatible || hosted(&url.host) {
        return none;
    }
    let root = ollama_root(&url);
    let headers = auth(endpoint.kind, key);
    let Ok((200, body)) = ask(&root, "/api/version", &headers, None).await else { return none };
    if !serde_json::from_slice::<Value>(&body).is_ok_and(|v| v["version"].is_string()) {
        return none;
    }
    match ask(&root, "/api/show", &headers, Some(&json!({ "model": endpoint.model }))).await {
        Ok((200, body)) => ServerInfo { ollama: true, context: serde_json::from_slice(&body).ok().and_then(|v| context_of(&v)) },
        // The model is not there; `/api/chat` will say so.
        Ok((404, _)) => ServerInfo { ollama: true, context: None },
        _ => none,
    }
}

/// The models the server offers, for the user to choose from. Sends the key
/// and nothing else.
pub async fn list_models(endpoint: &Endpoint, key: Option<&str>) -> Result<Vec<String>, AssistError> {
    let url = endpoint.address()?;
    let key = key.map(str::trim).filter(|k| !k.is_empty());
    if endpoint.kind == ProviderKind::ChatGpt && key.is_none() {
        return Err(AssistError::NoSignIn);
    }
    if key.is_none() && endpoint.kind == ProviderKind::Anthropic && !url.is_local() {
        return Err(AssistError::NoKey);
    }
    let headers = auth(endpoint.kind, key);
    if probe(endpoint, key).await.ollama {
        if let Ok((200, body)) = ask(&ollama_root(&url), "/api/tags", &headers, None).await {
            return Ok(names(&body, "models", "name"));
        }
    }
    let path = match endpoint.kind {
        ProviderKind::Anthropic => "/v1/models",
        ProviderKind::OpenAiCompatible | ProviderKind::ChatGpt => "/models",
    };
    match ask(&url, path, &headers, None).await? {
        (200, body) if endpoint.kind == ProviderKind::ChatGpt => Ok(plan_models(&body)),
        (200, body) => Ok(names(&body, "data", "id")),
        (401, _) if endpoint.kind == ProviderKind::ChatGpt => Err(AssistError::SignInEnded("the list of models was refused".into())),
        (401 | 403, _) if key.is_none() => Err(AssistError::NoKey),
        (401 | 403, _) => Err(AssistError::BadKey("the list of models was refused".into())),
        (status, _) => Err(AssistError::Server { status, message: "the list of models could not be read".into() }),
    }
}

fn names(body: &[u8], list: &str, field: &str) -> Vec<String> {
    let v: Value = serde_json::from_slice(body).unwrap_or_default();
    let all = v[list].as_array().into_iter().flatten();
    // Gemini names them "models/…" and takes them without.
    all.filter_map(|m| m[field].as_str()).map(|n| n.strip_prefix("models/").unwrap_or(n).to_string()).collect()
}

/// The models of a ChatGPT plan that are meant to be chosen from.
fn plan_models(body: &[u8]) -> Vec<String> {
    let v: Value = serde_json::from_slice(body).unwrap_or_default();
    let all = v["models"].as_array().into_iter().flatten();
    all.filter(|m| m["visibility"] == "list").filter_map(|m| m["slug"].as_str()).map(String::from).collect()
}

/// The model to select when the chosen one is none of the server's: nothing
/// when it is there, or when the user typed a name of their own.
pub fn preselect(models: &[String], chosen: &str) -> Option<String> {
    let chosen = chosen.trim();
    if !(chosen.is_empty() || chosen == super::OPENAI_MODEL) || models.iter().any(|m| m == chosen) {
        return None;
    }
    let tagged = format!("{chosen}:latest");
    let usable = |m: &&String| !m.contains("embed") && !m.contains("whisper") && !m.contains("tts");
    models.iter().find(|m| **m == tagged).or_else(|| models.iter().find(usable)).cloned()
}

/// `model_info` of `/api/show` holds `<architecture>.context_length`.
fn context_of(v: &Value) -> Option<u32> {
    let info = v["model_info"].as_object()?;
    let (_, n) = info.iter().find(|(k, _)| k.ends_with(".context_length"))?;
    u32::try_from(n.as_u64()?).ok().filter(|n| *n > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ollamas_own_api_is_next_to_v1() {
        let root = |u: &str| ollama_root(&http::Url::parse(u).unwrap()).path;
        assert_eq!(root("http://localhost:11434/v1"), "");
        assert_eq!(root("https://example.com/ollama/v1/"), "/ollama");
        assert_eq!(context_of(&json!({"model_info": {"general.architecture": "qwen2", "qwen2.context_length": 32768}})), Some(32768));
        assert_eq!(context_of(&json!({"model_info": {}})), None);
    }

    #[test]
    fn an_installed_model_is_chosen_only_when_none_was() {
        let list: Vec<String> = ["nomic-embed-text:latest", "qwen2.5:3b", "gemma3:4b"].map(String::from).to_vec();
        assert_eq!(preselect(&list, "").as_deref(), Some("qwen2.5:3b"));
        assert_eq!(preselect(&list, "llama3.2").as_deref(), Some("qwen2.5:3b"));
        assert_eq!(preselect(&["llama3.2:latest".to_string()], "llama3.2").as_deref(), Some("llama3.2:latest"));
        assert_eq!(preselect(&list, "gemma3:4b"), None);
        assert_eq!(preselect(&list, "my-own-model"), None);
        assert_eq!(preselect(&[], ""), None);
        let plan = br#"{"models":[{"slug":"a","visibility":"hide"},{"slug":"b","display_name":"B","visibility":"list"}]}"#;
        assert_eq!(plan_models(plan), ["b"]);
    }
}
