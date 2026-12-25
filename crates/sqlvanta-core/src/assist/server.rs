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
        (ProviderKind::OpenAiCompatible, key) => key.map(|k| ("Authorization", format!("Bearer {k}"))).into_iter().collect(),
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
    let Ok(url) = http::Url::parse(&endpoint.url) else { return none };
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
}
