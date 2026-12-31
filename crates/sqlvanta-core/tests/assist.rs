//! The assistant against a mock server on this computer, in both formats; the
//! live services are never contacted. What it reads from a database is checked
//! against real servers (`SQLVANTA_TEST_{MYSQL,MARIADB,POSTGRES,MSSQL}_URL`,
//! skipped when unset; databases are called `sv_assist_*` and dropped again).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sqlvanta_core::assist::*;
use sqlvanta_core::db::{CancelToken, ExecOptions};
use sqlvanta_core::engine::{Connection, Session};
use sqlvanta_core::profile::{ConnectionProfile, EngineKind};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// What the server does after reading the request.
#[derive(Clone)]
struct Reply {
    pieces: Vec<Vec<u8>>,
    /// Keep the connection open afterwards.
    hang: bool,
}

/// A server answering every connection with `reply`; returns its address and
/// the requests it got. It is not an Ollama server: that question gets 404.
async fn serve(reply: Reply) -> (String, Arc<Mutex<Vec<String>>>) {
    serve_by(move |request| match request.starts_with("GET ") && request.contains("/api/version ") {
        true => (status("404 Not Found", "", "{}"), false),
        false => (reply.clone(), true),
    })
    .await
}

/// A server whose answer depends on the request; `false` keeps a request out
/// of the list of those it got.
async fn serve_by(route: impl Fn(&str) -> (Reply, bool) + Send + Sync + 'static) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let route = Arc::new(route);
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let (route, log) = (route.clone(), log.clone());
            tokio::spawn(async move {
                let mut got = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    got.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&got).into_owned();
                    if let Some((head, body)) = text.split_once("\r\n\r\n") {
                        let length: usize =
                            head.lines().find_map(|l| l.strip_prefix("Content-Length: ")).and_then(|v| v.parse().ok()).unwrap_or(0);
                        if body.len() >= length {
                            break;
                        }
                    }
                    if n == 0 {
                        return;
                    }
                }
                let request = String::from_utf8_lossy(&got).into_owned();
                let (reply, kept) = route(&request);
                if kept {
                    log.lock().unwrap().push(request);
                }
                let _ = sock.set_nodelay(true);
                for (i, piece) in reply.pieces.iter().enumerate() {
                    let _ = sock.write_all(piece).await;
                    let _ = sock.flush().await;
                    // Let the client read some pieces one by one, without
                    // waiting for a timer tick after every byte.
                    if i % 64 == 0 {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    } else {
                        tokio::task::yield_now().await;
                    }
                }
                if reply.hang {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                }
                let _ = sock.shutdown().await;
            });
        }
    });
    (url, seen)
}

/// A 200 answer with chunked coding, sent `size` bytes at a time, so that
/// head, chunk sizes, events and characters are all cut somewhere.
fn streamed(body: &str, size: usize) -> Reply {
    let mut wire = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
    for chunk in body.as_bytes().chunks(size + 3) {
        wire.extend(format!("{:x}\r\n", chunk.len()).bytes());
        wire.extend(chunk);
        wire.extend(b"\r\n");
    }
    wire.extend(b"0\r\n\r\n");
    Reply { pieces: wire.chunks(size).map(<[u8]>::to_vec).collect(), hang: false }
}

fn status(code: &str, headers: &str, body: &str) -> Reply {
    let wire = format!("HTTP/1.1 {code}\r\n{headers}Content-Length: {}\r\n\r\n{body}", body.len());
    Reply { pieces: vec![wire.into_bytes()], hang: false }
}

fn anthropic_body(stop: &str) -> String {
    let event = |name: &str, data: &str| format!("event: {name}\ndata: {data}\n\n");
    [
        event("message_start", r#"{"type":"message_start","message":{"id":"m","content":[]}}"#),
        event("content_block_start", r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#),
        event("content_block_delta", r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hidden"}}"#),
        event("ping", r#"{"type":"ping"}"#),
        event("content_block_start", r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#),
        event("content_block_delta", r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Héllo "}}"#),
        event(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"😀\n```sql\nSELECT 1;\n```"}}"#,
        ),
        event("message_delta", &format!(r#"{{"type":"message_delta","delta":{{"stop_reason":"{stop}"}}}}"#)),
        event("message_stop", r#"{"type":"message_stop"}"#),
    ]
    .concat()
}

fn openai_body(finish: &str) -> String {
    format!(
        "data: {{\"choices\":[{{\"delta\":{{\"role\":\"assistant\"}}}}]}}\r\n\r\n\
         data: {{\"choices\":[{{\"delta\":{{\"content\":\"Héllo \"}},\"finish_reason\":null}}]}}\r\n\r\n\
         data: {{\"choices\":[{{\"delta\":{{\"content\":\"😀\\n```sql\\nSELECT 1;\\n```\"}}}}]}}\r\n\r\n\
         data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"{finish}\"}}]}}\r\n\r\n\
         data: [DONE]\r\n\r\n"
    )
}

const ANSWER: &str = "Héllo 😀\n```sql\nSELECT 1;\n```";

fn hello() -> Chat {
    Chat { system: "be brief".into(), messages: vec![Message { role: Role::User, text: "hi".into() }] }
}

async fn ask(kind: ProviderKind, url: &str, key: Option<&str>) -> (Result<Finish, AssistError>, String) {
    let mut endpoint = Endpoint::new(kind, url, "claude-opus-5-6");
    endpoint.idle_timeout = Duration::from_secs(5);
    let mut text = String::new();
    let result = stream(&endpoint, key, &hello(), &CancellationToken::new(), |t| text.push_str(t)).await;
    (result, text)
}

fn body_of(request: &str) -> serde_json::Value {
    serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap()
}

#[tokio::test]
async fn anthropic_streams_however_the_bytes_are_cut() {
    for size in [1, 2, 3, 7, 61, 4096] {
        let (url, seen) = serve(streamed(&anthropic_body("end_turn"), size)).await;
        let (result, text) = ask(ProviderKind::Anthropic, &url, Some("test-key")).await;
        assert_eq!((result, text.as_str()), (Ok(Finish::Complete), ANSWER), "size {size}");
        let request = seen.lock().unwrap()[0].clone();
        assert!(request.starts_with("POST /v1/messages HTTP/1.1\r\n"), "{request}");
        for header in ["x-api-key: test-key", "anthropic-version: 2026-10-21", "anthropic-beta: server-side-fallback-2026-07-01"] {
            assert!(request.contains(header), "{header}");
        }
        let body = body_of(&request);
        assert_eq!(body["model"], "claude-opus-5-6");
        assert_eq!(body["stream"], true);
        assert_eq!(body["system"], "be brief");
        assert_eq!(body["fallbacks"], "default");
        assert_eq!(body["messages"], serde_json::json!([{"role": "user", "content": "hi"}]));
        assert!(body.get("temperature").is_none() && body.get("thinking").is_none());
    }
}

#[tokio::test]
async fn openai_streams_however_the_bytes_are_cut() {
    for size in [1, 5, 33, 4096] {
        let (url, seen) = serve(streamed(&openai_body("stop"), size)).await;
        let (result, text) = ask(ProviderKind::OpenAiCompatible, &format!("{url}/v1"), Some("test-key")).await;
        assert_eq!((result, text.as_str()), (Ok(Finish::Complete), ANSWER), "size {size}");
        let request = seen.lock().unwrap()[0].clone();
        assert!(request.starts_with("POST /v1/chat/completions HTTP/1.1\r\n"), "{request}");
        assert!(request.contains("Authorization: Bearer test-key"));
        assert_eq!(body_of(&request)["messages"][0], serde_json::json!({"role": "system", "content": "be brief"}));
    }
    // A local server needs no key, and gets no header for one.
    let (url, seen) = serve(streamed(&openai_body("stop"), 64)).await;
    assert_eq!(ask(ProviderKind::OpenAiCompatible, &url, None).await.0, Ok(Finish::Complete));
    assert!(!seen.lock().unwrap()[0].contains("Authorization"));
}

#[tokio::test]
async fn an_answer_without_chunked_coding_ends_at_the_close() {
    let wire = format!("HTTP/1.1 200 OK\r\n\r\n{}", openai_body("stop"));
    let (url, _) = serve(Reply { pieces: vec![wire.into_bytes()], hang: false }).await;
    assert_eq!(ask(ProviderKind::OpenAiCompatible, &url, None).await, (Ok(Finish::Complete), ANSWER.into()));
}

#[tokio::test]
async fn truncated_refused_and_cut_answers_are_told_apart() {
    for (kind, body, want) in [
        (ProviderKind::Anthropic, anthropic_body("max_tokens"), Finish::Truncated),
        (ProviderKind::Anthropic, anthropic_body("refusal"), Finish::Refused),
        (ProviderKind::OpenAiCompatible, openai_body("length"), Finish::Truncated),
    ] {
        let (url, _) = serve(streamed(&body, 40)).await;
        assert_eq!(ask(kind, &url, Some("k")).await.0, Ok(want));
    }
    for (kind, body) in [(ProviderKind::Anthropic, anthropic_body("end_turn")), (ProviderKind::OpenAiCompatible, openai_body("stop"))] {
        // The text arrives, the end does not.
        let end = match kind {
            ProviderKind::Anthropic => "event: message_delta",
            ProviderKind::OpenAiCompatible => "data: {\"choices\":[{\"delta\":{},",
            // Has its own tests, next to the code.
            ProviderKind::ChatGpt => unreachable!(),
        };
        let half = &body[..body.find(end).unwrap()];
        let (url, _) = serve(streamed(half, 40)).await;
        let (result, text) = ask(kind, &url, Some("k")).await;
        assert_eq!(result, Err(AssistError::Cut), "{half}");
        assert!(text.starts_with("Héllo"));
        // The same when the connection drops inside the chunked coding.
        let mut reply = streamed(half, 4096);
        let all = reply.pieces.concat();
        reply.pieces = vec![all[..all.len() - 8].to_vec()];
        let (url, _) = serve(reply).await;
        assert_eq!(ask(kind, &url, Some("k")).await.0, Err(AssistError::Cut));
    }
}

#[tokio::test]
async fn an_error_event_in_the_middle_is_reported_after_the_text() {
    let body = anthropic_body("end_turn");
    let body = format!(
        "{}data: {{\"type\":\"error\",\"error\":{{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}}}\n\n",
        body.split("event: message_delta").next().unwrap()
    );
    let (url, _) = serve(streamed(&body, 4096)).await;
    let (result, text) = ask(ProviderKind::Anthropic, &url, Some("k")).await;
    assert_eq!(result, Err(AssistError::Overloaded("Overloaded".into())));
    assert_eq!(text, ANSWER);
}

#[tokio::test]
async fn errors_are_named_and_never_repeat_the_key() {
    let body = r#"{"type":"error","error":{"type":"x","message":"bad key secret-key-123 given"}}"#;
    for (code, headers) in [
        ("401 Unauthorized", ""),
        ("404 Not Found", ""),
        ("429 Too Many Requests", "retry-after: 30\r\n"),
        ("529 Overloaded", ""),
        ("500 Oops", ""),
        ("400 Bad Request", ""),
    ] {
        for kind in ProviderKind::ALL {
            let (url, _) = serve(status(code, headers, body)).await;
            let error = ask(kind, &url, Some("secret-key-123")).await.0.unwrap_err();
            let shown = error.to_string();
            assert!(!shown.contains("secret-key-123") && shown.contains("bad key ***"), "{shown}");
            match (&code[..3], error) {
                ("401", AssistError::SignInEnded(_)) => assert_eq!(kind, ProviderKind::ChatGpt),
                ("401", AssistError::BadKey(_)) => assert_ne!(kind, ProviderKind::ChatGpt),
                ("404", AssistError::NotFound(_)) | ("529", AssistError::Overloaded(_)) => {}
                ("429", AssistError::RateLimited { retry_after: Some(30), .. }) => assert!(shown.contains("30 s")),
                ("500", AssistError::Server { status: 500, .. }) | ("400", AssistError::Server { status: 400, .. }) => {}
                (_, e) => panic!("{code}: {e:?}"),
            }
        }
    }
    // Ollama's shape, and a page that is not JSON.
    let (url, _) = serve(status("404 Not Found", "", r#"{"error":"model not found"}"#)).await;
    assert_eq!(ask(ProviderKind::OpenAiCompatible, &url, None).await.0, Err(AssistError::NotFound("model not found".into())));
    let (url, _) = serve(status("502 Bad Gateway", "", "<html>\n  oops\n</html>")).await;
    let want = AssistError::Server { status: 502, message: "<html> oops </html>".into() };
    assert_eq!(ask(ProviderKind::OpenAiCompatible, &url, None).await.0, Err(want));
    // A server that wants a key, when none is saved.
    let (url, _) = serve(status("401 Unauthorized", "", "{}")).await;
    assert_eq!(ask(ProviderKind::OpenAiCompatible, &url, None).await.0, Err(AssistError::NoKey));
}

#[tokio::test]
async fn no_key_offline_and_plain_http() {
    let (result, _) = ask(ProviderKind::Anthropic, ANTHROPIC_URL, None).await;
    assert_eq!(result, Err(AssistError::NoKey));
    let (result, _) = ask(ProviderKind::Anthropic, ANTHROPIC_URL, Some("  ")).await;
    assert_eq!(result, Err(AssistError::NoKey));
    // Refused before anything is connected to.
    let (result, _) = ask(ProviderKind::OpenAiCompatible, "http://example.com/v1", Some("k")).await;
    assert!(matches!(result, Err(AssistError::Invalid(_))), "{result:?}");
    // Nothing listens on a port just freed.
    let port = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port();
    let (result, _) = ask(ProviderKind::OpenAiCompatible, &format!("http://127.0.0.1:{port}"), None).await;
    assert!(matches!(result, Err(AssistError::Offline { .. })), "{result:?}");
    // A key with a line break cannot add headers.
    let (url, seen) = serve(streamed(&openai_body("stop"), 64)).await;
    let (result, _) = ask(ProviderKind::OpenAiCompatible, &url, Some("a\r\nX: y")).await;
    assert!(matches!(result, Err(AssistError::Invalid(_))));
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_silent_server_times_out_and_stop_ends_a_stream() {
    let (url, _) = serve(Reply { pieces: Vec::new(), hang: true }).await;
    let mut endpoint = Endpoint::new(ProviderKind::OpenAiCompatible, &url, "m");
    endpoint.idle_timeout = Duration::from_millis(200);
    let result = stream(&endpoint, None, &hello(), &CancellationToken::new(), |_| {}).await;
    assert!(matches!(result, Err(AssistError::Timeout(_))), "{result:?}");

    let first = "HTTP/1.1 200 OK\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"part\"}}]}\n\n";
    let (url, _) = serve(Reply { pieces: vec![first.into()], hang: true }).await;
    let endpoint = Endpoint::new(ProviderKind::OpenAiCompatible, &url, "m");
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    let mut text = String::new();
    let chat = hello();
    let run = stream(&endpoint, None, &chat, &cancel, |t| {
        text.push_str(t);
        stop.cancel();
    });
    let result = tokio::time::timeout(Duration::from_secs(5), run).await.expect("cancel returns at once");
    assert_eq!(result, Err(AssistError::Cancelled));
    assert_eq!(text, "part");
}

/// The whole path: what a request holds, with a connection full of secrets.
#[tokio::test]
async fn secrets_stay_here_and_rows_go_only_when_allowed() {
    let profile = ConnectionProfile {
        name: "Acme Production".into(),
        host: "db.internal.acme.example".into(),
        username: "acme_admin".into(),
        ..Default::default()
    };
    let schema = Schema {
        tables: vec![TableInfo { name: "orders".into(), columns: vec![("id".into(), "int".into(), true)], ..Default::default() }],
    };
    let samples = BTreeMap::from([("orders".to_string(), "sample rows of orders:\nid\n4242424242\n".to_string())]);
    let redactor = Redactor::for_profile(&profile);
    let history = [Turn { sent: "earlier question".into(), answer: "earlier answer".into() }];
    let materials = Materials {
        dialect: "MySQL",
        server_version: "8.4.0",
        schema: Some(&schema),
        samples: &samples,
        redactor: &redactor,
        history: &history,
        fit: Fit::default(),
        picked: &[],
        action: Action::Fix,
        inputs: Inputs {
            sql: "GRANT SELECT ON orders TO 'acme_admin'@'10.0.0.7' IDENTIFIED BY 'pa55word';",
            error: "Access denied for user 'acme_admin'@'10.0.0.7' at db.internal.acme.example (Acme Production)",
            ..Default::default()
        },
    };
    let mut config = AssistConfig { enabled: true, ..Default::default() };
    let secrets = ["acme_admin", "db.internal.acme.example", "Acme Production", "10.0.0.7", "pa55word"];

    for (schema_on, samples_on) in [(true, false), (true, true), (false, true), (false, false)] {
        config.share_schema = schema_on;
        config.share_samples = samples_on;
        let prepared = compose(&config, &materials).unwrap();
        let (url, seen) = serve(streamed(&anthropic_body("end_turn"), 4096)).await;
        let endpoint = Endpoint::new(ProviderKind::Anthropic, &url, "claude-opus-5-6");
        stream(&endpoint, Some("k"), &prepared.chat, &CancellationToken::new(), |_| {}).await.unwrap();
        let sent = seen.lock().unwrap()[0].clone();
        for secret in secrets {
            assert!(!sent.contains(secret), "{secret} in {sent}");
            assert!(!prepared.chat.preview().contains(secret));
        }
        assert_eq!(sent.contains("table orders ("), schema_on);
        assert_eq!(sent.contains("4242424242"), schema_on && samples_on, "{schema_on} {samples_on}");
        assert!(sent.contains("earlier answer"));
        // What the preview shows is what is sent.
        let body = body_of(&sent);
        assert!(prepared.chat.preview().contains(body["system"].as_str().unwrap()));
        for m in body["messages"].as_array().unwrap() {
            assert!(prepared.chat.preview().contains(m["content"].as_str().unwrap()));
        }
    }

    // Rows that are wanted and not read yet are asked for, not skipped.
    config.share_schema = true;
    config.share_samples = true;
    let none = BTreeMap::new();
    let prepared = compose(&config, &Materials { samples: &none, ..materials }).unwrap();
    assert_eq!(prepared.missing_samples, ["orders"]);
    assert_eq!(prepared.tables, (1, 1));
}

#[tokio::test]
async fn other_servers_shapes_are_understood() {
    let url_of = |reply: Reply| async move { serve(reply).await.0 };
    for (body, want) in [
        (r#"[{"error":{"code":400,"message":"API key not valid"}}]"#, "API key not valid"),
        (r#"{"detail":"Unsupported model"}"#, "Unsupported model"),
        (r#"{"detail":[{"loc":["body"],"msg":"field required"}]}"#, "field required"),
        (r#"{"code":7,"why":"quota"}"#, r#"{"code":7,"why":"quota"}"#),
    ] {
        let url = url_of(status("418 Teapot", "", body)).await;
        let want = AssistError::Server { status: 418, message: want.into() };
        assert_eq!(ask(ProviderKind::OpenAiCompatible, &url, None).await.0, Err(want));
    }
    // A redirect is named, not followed.
    let url = url_of(status("307 Temporary Redirect", "Location: https://elsewhere.example/v1?t=1\r\n", "")).await;
    let shown = ask(ProviderKind::OpenAiCompatible, &url, Some("k")).await.0.unwrap_err().to_string();
    assert!(shown.contains("moved to https://elsewhere.example/v1.") && !shown.contains("t=1"), "{shown}");
    // A server that does not stream.
    let json = "Content-Type: application/json\r\n";
    let body = r#"{"choices":[{"message":{"role":"assistant","content":"<think>hm</think>whole"},"finish_reason":"stop"}]}"#;
    let url = url_of(status("200 OK", json, body)).await;
    assert_eq!(ask(ProviderKind::OpenAiCompatible, &url, None).await, (Ok(Finish::Complete), "whole".into()));
    let body = r#"{"content":[{"type":"text","text":"whole"}],"stop_reason":"max_tokens"}"#;
    let url = url_of(status("200 OK", json, body)).await;
    assert_eq!(ask(ProviderKind::Anthropic, &url, Some("k")).await, (Ok(Finish::Truncated), "whole".into()));
    // A refusal in its own field.
    let body = "data: {\"choices\":[{\"delta\":{\"refusal\":\"I will not.\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    let url = url_of(streamed(body, 64)).await;
    assert_eq!(ask(ProviderKind::OpenAiCompatible, &url, None).await, (Ok(Finish::Refused), "I will not.".into()));
}

#[tokio::test]
async fn inline_reasoning_is_not_shown() {
    let event = |t: &str| format!("data: {}\n\n", serde_json::json!({"choices": [{"delta": {"content": t}}]}));
    for (pieces, want) in [
        (vec!["<th", "ink>a <b> c</thi", "nk>\n\nSELECT", " 1"], "SELECT 1"),
        (vec!["<", "p> is html"], "<p> is html"),
        (vec!["x <think>kept</think>"], "x <think>kept</think>"),
        (vec!["<thi"], "<thi"),
    ] {
        let body: String = pieces.iter().map(|p| event(p)).collect();
        let (url, _) = serve(streamed(&format!("{body}data: [DONE]\n\n"), 4096)).await;
        assert_eq!(ask(ProviderKind::OpenAiCompatible, &url, None).await, (Ok(Finish::Complete), want.into()), "{pieces:?}");
    }
}

/// An Ollama server with a model that reads `context` tokens.
async fn ollama(context: u32, answer: Reply) -> (String, Arc<Mutex<Vec<String>>>) {
    serve_by(move |request| {
        let line = request.lines().next().unwrap_or_default();
        let reply = match line {
            "GET /api/version HTTP/1.1" => status("200 OK", "", r#"{"version":"0.40.0"}"#),
            "POST /api/show HTTP/1.1" => {
                status("200 OK", "", &format!(r#"{{"model_info":{{"general.architecture":"qwen2","qwen2.context_length":{context}}}}}"#))
            }
            "POST /api/chat HTTP/1.1" => answer.clone(),
            _ => status("404 Not Found", "", r#"{"error":"the compatible API would cut the request"}"#),
        };
        (reply, true)
    })
    .await
}

fn ndjson(reason: &str) -> String {
    format!(
        "{}\n{}\n{}\n",
        r#"{"message":{"role":"assistant","content":"","thinking":"hidden"},"done":false}"#,
        r#"{"message":{"role":"assistant","content":"Héllo 😀\n```sql\nSELECT 1;\n```"},"done":false}"#,
        format_args!(r#"{{"message":{{"role":"assistant","content":""}},"done":true,"done_reason":"{reason}","prompt_eval_count":3}}"#),
    )
}

fn long(bytes: usize) -> Chat {
    Chat { system: "x".repeat(bytes), ..hello() }
}

async fn ask_with(url: &str, key: Option<&str>, chat: &Chat) -> (Result<Finish, AssistError>, String, String) {
    let endpoint = Endpoint::new(ProviderKind::OpenAiCompatible, &format!("{url}/v1"), "qwen2.5:3b");
    let (mut text, mut notes) = (String::new(), String::new());
    let result = stream_noted(&endpoint, key, chat, &CancellationToken::new(), |t| text.push_str(t), |n| notes.push_str(&n)).await;
    (result, text, notes)
}

#[tokio::test]
async fn ollama_is_told_how_much_to_read() {
    for (size, reason, want) in [(1, "stop", Finish::Complete), (37, "length", Finish::Truncated), (4096, "stop", Finish::Complete)] {
        let (url, seen) = ollama(32_768, streamed(&ndjson(reason), size)).await;
        let (result, text, notes) = ask_with(&url, Some("test-key"), &long(30_000)).await;
        assert_eq!((result, text.as_str(), notes.as_str()), (Ok(want), ANSWER, ""), "size {size}");
        let seen = seen.lock().unwrap();
        assert!(seen.iter().all(|r| r.contains("Authorization: Bearer test-key")));
        let body = body_of(seen.last().unwrap());
        // Room for all of it and an answer: (30000 / 3 + 4096) in steps of 2048.
        assert_eq!(body["options"]["num_ctx"], 14_336);
        assert_eq!((&body["truncate"], &body["shift"]), (&serde_json::json!(false), &serde_json::json!(false)));
        assert_eq!(body["messages"][0]["content"].as_str().unwrap().len(), 30_000);
    }
    // No more than the model has.
    let (url, seen) = ollama(12_000, streamed(&ndjson("stop"), 64)).await;
    assert_eq!(ask_with(&url, None, &long(30_000)).await.0, Ok(Finish::Complete));
    assert_eq!(body_of(seen.lock().unwrap().last().unwrap())["options"]["num_ctx"], 12_000);
    // What cannot fit is not sent at all.
    let (url, seen) = ollama(4096, streamed(&ndjson("stop"), 64)).await;
    let (result, _, _) = ask_with(&url, None, &long(30_000)).await;
    assert!(matches!(&result, Err(AssistError::Invalid(m)) if m.contains("4096")), "{result:?}");
    assert!(!seen.lock().unwrap().iter().any(|r| r.starts_with("POST /api/chat")));
}

#[tokio::test]
async fn the_models_are_the_ones_the_server_has() {
    let listed = |body: &'static str| {
        serve_by(move |request| match request.starts_with("GET ") && request.contains("/api/version ") {
            true => (status("404 Not Found", "", "{}"), false),
            false => (status("200 OK", "", body), true),
        })
    };
    let (url, seen) = listed(r#"{"data":[{"id":"models/gemini-x"},{"id":"gpt-y"}]}"#).await;
    let e = Endpoint::new(ProviderKind::OpenAiCompatible, &format!("{url}/v1"), "");
    assert_eq!(list_models(&e, Some("k")).await.unwrap(), ["gemini-x", "gpt-y"]);
    assert!(seen.lock().unwrap()[0].starts_with("GET /v1/models HTTP/1.1\r\n"));
    assert!(seen.lock().unwrap()[0].contains("Authorization: Bearer k"));

    let (url, seen) = listed(r#"{"data":[{"id":"claude-z"}]}"#).await;
    let e = Endpoint::new(ProviderKind::Anthropic, &url, "");
    assert_eq!(list_models(&e, Some("k")).await.unwrap(), ["claude-z"]);
    assert!(seen.lock().unwrap()[0].contains("x-api-key: k") && seen.lock().unwrap()[0].contains("anthropic-version: "));
    let e = Endpoint::new(ProviderKind::Anthropic, ANTHROPIC_URL, "");
    assert_eq!(list_models(&e, None).await, Err(AssistError::NoKey));

    let (url, seen) = serve_by(|request| {
        let reply = match request.lines().next().unwrap_or_default() {
            "GET /api/version HTTP/1.1" => status("200 OK", "", r#"{"version":"0.40.0"}"#),
            "GET /api/tags HTTP/1.1" => status("200 OK", "", r#"{"models":[{"name":"qwen2.5:3b"}]}"#),
            _ => status("404 Not Found", "", "{}"),
        };
        (reply, true)
    })
    .await;
    let e = Endpoint::new(ProviderKind::OpenAiCompatible, &format!("{url}/v1"), "llama3.2");
    assert_eq!(list_models(&e, None).await.unwrap(), ["qwen2.5:3b"]);
    assert!(seen.lock().unwrap().iter().any(|r| r.starts_with("GET /api/tags ")));
}

#[tokio::test]
async fn a_server_that_reads_only_part_of_a_request_is_reported() {
    let body = |read: u32| {
        format!(
            "{}data: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":{read}}}}}\n\ndata: [DONE]\n\n",
            openai_body("stop").replace("data: [DONE]\r\n\r\n", "")
        )
    };
    let (url, seen) = serve(streamed(&body(2050), 512)).await;
    let (result, text, notes) = ask_with(&url, None, &long(25_000)).await;
    assert_eq!((result, text.as_str()), (Ok(Finish::Complete), ANSWER));
    assert!(notes.contains("read only 2050 tokens"), "{notes}");
    assert_eq!(body_of(&seen.lock().unwrap()[0])["stream_options"]["include_usage"], true);
    let (url, _) = serve(streamed(&body(7000), 512)).await;
    assert_eq!(ask_with(&url, None, &long(25_000)).await.2, "");
    // A server that refuses to be asked for the count is asked without.
    let (url, seen) = serve_by(|request| {
        let reply = match request {
            r if r.starts_with("GET ") => status("404 Not Found", "", "{}"),
            r if r.contains("stream_options") => status("400 Bad Request", "", r#"{"error":{"message":"unknown field stream_options"}}"#),
            _ => streamed(&openai_body("stop"), 64),
        };
        (reply, request.starts_with("POST "))
    })
    .await;
    assert_eq!(ask_with(&url, None, &hello()).await.0, Ok(Finish::Complete));
    assert_eq!(seen.lock().unwrap().len(), 2);
}

#[test]
fn the_schema_shrinks_to_fit_a_small_model() {
    let tables = (0..400).map(|i| TableInfo {
        name: format!("table_number_{i}"),
        columns: (0..10).map(|c| (format!("column_{c}"), "varchar(200)".into(), c == 0)).collect(),
        ..Default::default()
    });
    let schema = Schema { tables: tables.collect() };
    let config = AssistConfig { enabled: true, ..Default::default() };
    let none = BTreeMap::new();
    let redactor = Redactor::default();
    let history = [Turn { sent: "q".repeat(5000), answer: "a".repeat(5000) }];
    let materials = |window| Materials {
        dialect: "MySQL",
        server_version: "8.4.0",
        schema: Some(&schema),
        samples: &none,
        redactor: &redactor,
        history: &history,
        fit: Fit { window },
        picked: &[],
        action: Action::Chat,
        inputs: Inputs { prompt: "count table_number_7", ..Default::default() },
    };
    let full = compose(&config, &materials(None)).unwrap();
    assert!(full.notes.is_empty() && full.chat.estimated_tokens() > 4096);
    let fitted = compose(&config, &materials(Some(4096))).unwrap();
    assert!(fitted.chat.estimated_tokens() + 1024 <= 4096, "{}", fitted.chat.estimated_tokens());
    assert!(fitted.tables.0 < full.tables.0 && fitted.chat.system.contains("table table_number_7 ("));
    assert!(fitted.notes.iter().any(|n| n.contains("the schema is shortened")), "{:?}", fitted.notes);
    assert!(compose(&config, &materials(Some(1100))).is_err());
}

fn server_profile(var: &str) -> Option<(ConnectionProfile, String)> {
    let url = std::env::var(var).ok()?;
    let (scheme, rest) = url.split_once("://")?;
    let (auth, rest) = rest.rsplit_once('@')?;
    let (user, password) = auth.split_once(':')?;
    let (host, database) = rest.split_once('/').unwrap_or((rest, ""));
    let (host, port) = host.split_once(':')?;
    let engine = match scheme {
        "postgres" => EngineKind::Postgres,
        "sqlserver" => EngineKind::SqlServer,
        _ => EngineKind::MySql,
    };
    let profile = ConnectionProfile {
        engine,
        host: host.into(),
        port: port.parse().ok()?,
        username: user.into(),
        database: database.into(),
        ..Default::default()
    };
    Some((profile, password.into()))
}

async fn exec(c: &mut Connection, sql: &str) {
    let out = c.execute_script(sql, &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
    if let Some(e) = out.iter().find_map(|o| o.error.clone()) {
        panic!("{sql}\n=> {e}");
    }
}

/// Names, keys, rows and a plan, as the panel reads them.
async fn check(session: Arc<Session>, db: &str) {
    let schema = read_schema(session.clone(), db.to_string()).await.expect("schema");
    let child = schema.tables.iter().find(|t| t.name == "sv_child").expect("the table");
    assert!(child.columns.iter().any(|c| c.0 == "id" && c.2), "{:?}", child.columns);
    assert_eq!(child.foreign_keys.iter().map(|f| f.ref_table.as_str()).collect::<Vec<_>>(), ["sv_parent"]);
    let context = build_schema(&schema, &["rows of sv_child"], None, MAX_SCHEMA_CHARS);
    assert_eq!(context.relevant, ["sv_child", "sv_parent"]);
    let parent = schema.tables.iter().find(|t| t.name == "sv_parent").expect("the table");
    assert!(parent.columns.iter().any(|c| c.0 == "name" && c.1.ends_with(" not null")), "{:?}", parent.columns);
    let indexes = read_indexes(session.clone(), db.to_string(), vec!["sv_parent".into()]).await;
    assert!(indexes[0].1.iter().any(|i| i.contains("sv_parent_name (name)")), "{indexes:?}");

    let rows = read_samples(session.clone(), db.to_string(), vec!["sv_parent".into(), "sv_child".into(), "sv_missing".into()]).await;
    assert!(rows[0].1.starts_with("sample rows of sv_parent:\nid | name\n"), "{rows:?}");
    assert_eq!(rows[0].1.lines().count(), 5, "three rows: {rows:?}");
    assert!(rows[1].1.is_empty() && rows[2].1.is_empty(), "{rows:?}");

    let mut c = session.conn().await.expect("connection");
    c.use_database(db).await.expect("use");
    let sql = explainable("SELECT * FROM sv_parent WHERE name = 'a';", session.dialect()).expect("explainable");
    let sql = if session.kind() == EngineKind::Postgres { sql.replace("sv_parent", &format!("{db}.sv_parent")) } else { sql };
    let plan = read_plan(&mut c, &sql).await.expect("plan");
    assert!(plan.lines().count() >= 2, "{plan}");
    // Explaining a change does not make it.
    let delete =
        if session.kind() == EngineKind::Postgres { format!("DELETE FROM {db}.sv_parent") } else { "DELETE FROM sv_parent".into() };
    read_plan(&mut c, &delete).await.expect("plan of a delete");
    let again = read_samples(session.clone(), db.to_string(), vec!["sv_parent".into()]).await;
    assert_eq!(again[0].1.lines().count(), 5);
}

fn fill(prefix: &str) -> [String; 4] {
    [
        format!("CREATE TABLE {prefix}sv_parent (id INT PRIMARY KEY, name VARCHAR(20) NOT NULL)"),
        format!(
            "CREATE TABLE {prefix}sv_child (id INT PRIMARY KEY, parent_id INT, FOREIGN KEY (parent_id) REFERENCES {prefix}sv_parent(id))"
        ),
        format!("INSERT INTO {prefix}sv_parent VALUES (1, 'a'), (2, 'b'), (3, 'c'), (4, 'd')"),
        format!("CREATE INDEX sv_parent_name ON {prefix}sv_parent (name)"),
    ]
}

#[tokio::test]
async fn reads_from_real_servers() {
    for var in ["MYSQL", "MARIADB", "POSTGRES", "MSSQL"] {
        let Some((profile, password)) = server_profile(&format!("SQLVANTA_TEST_{var}_URL")) else { continue };
        let session = Arc::new(Session::connect(profile, Some(&password)).await.expect("connect"));
        let db = format!("sv_assist_{}", std::process::id());
        let kind = session.kind();
        let mut c = session.conn().await.expect("connection");
        // A schema of the connection's database on PostgreSQL.
        let (create, drop, prefix) = match kind {
            EngineKind::Postgres => (format!("CREATE SCHEMA {db}"), format!("DROP SCHEMA {db} CASCADE"), format!("{db}.")),
            _ => (format!("CREATE DATABASE {db}"), format!("DROP DATABASE {db}"), String::new()),
        };
        exec(&mut c, &create).await;
        if kind != EngineKind::Postgres {
            c.use_database(&db).await.expect("use");
        }
        for sql in fill(&prefix) {
            exec(&mut c, &sql).await;
        }
        let checked = tokio::spawn({
            let (session, db) = (session.clone(), db.clone());
            async move { check(session, &db).await }
        })
        .await;
        match kind {
            EngineKind::Postgres => {}
            EngineKind::SqlServer => c.use_database("master").await.expect("use"),
            _ => c.use_database("mysql").await.expect("use"),
        }
        exec(&mut c, &drop).await;
        checked.unwrap_or_else(|e| panic!("{var}: {e}"));
    }
}

#[tokio::test]
async fn reads_from_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let profile = ConnectionProfile {
        engine: EngineKind::Sqlite,
        host: dir.path().join("a.db").to_string_lossy().into_owned(),
        port: 0,
        username: String::new(),
        ..Default::default()
    };
    let session = Arc::new(Session::connect(profile, None).await.expect("open"));
    let mut c = session.conn().await.expect("connection");
    for sql in fill("") {
        exec(&mut c, &sql).await;
    }
    drop(c);
    check(session, "main").await;
}

// ---- MongoDB and Redis (`SQLVANTA_TEST_{MONGODB,REDIS}_URL`) ----

async fn open_url(var: &str) -> Option<Arc<Session>> {
    let url = std::env::var(var).ok().filter(|s| !s.is_empty())?;
    let (profile, password) = ConnectionProfile::from_url("assist-test", &url).expect("url");
    Some(Arc::new(Session::connect(profile, password.as_deref()).await.expect("connect")))
}

/// What goes to the server for a question about `outline`, with rows allowed
/// or not; the values are read as the panel reads them.
async fn request_about(
    session: Arc<Session>,
    db: &str,
    outline: Arc<Schema>,
    language: Language,
    question: &str,
    statement: &str,
    share_samples: bool,
) -> String {
    let config = AssistConfig { enabled: true, share_samples, ..Default::default() };
    let redactor = Redactor::for_profile(session.profile());
    let mut samples = BTreeMap::new();
    loop {
        let prepared = compose(
            &config,
            &Materials {
                dialect: session.kind().label(),
                server_version: &session.info().version,
                schema: Some(&outline),
                samples: &samples,
                redactor: &redactor,
                history: &[],
                action: Action::Chat,
                inputs: Inputs { prompt: question, sql: statement, language, ..Default::default() },
                fit: Fit::default(),
                picked: &[],
            },
        )
        .unwrap();
        assert!(prepared.missing_indexes.is_empty());
        if prepared.missing_samples.is_empty() {
            let (url, seen) = serve(streamed(&anthropic_body("end_turn"), 4096)).await;
            let endpoint = Endpoint::new(ProviderKind::Anthropic, &url, "claude-opus-5-6");
            stream(&endpoint, Some("k"), &prepared.chat, &CancellationToken::new(), |_| {}).await.unwrap();
            let sent = seen.lock().unwrap()[0].clone();
            let body = body_of(&sent);
            assert!(prepared.chat.preview().contains(body["system"].as_str().unwrap()), "the preview is what is sent");
            return prepared.chat.preview();
        }
        assert!(share_samples);
        samples.extend(read_rows(session.clone(), db.to_string(), outline.clone(), prepared.missing_samples).await);
    }
}

#[tokio::test]
async fn mongodb_names_and_types_go_but_values_only_when_allowed() {
    use sqlvanta_core::mongo::{doc, Document};
    let Some(session) = open_url("SQLVANTA_TEST_MONGODB_URL").await else { return };
    let m = session.as_mongo().unwrap();
    let db = format!("sv_assist_{}", std::process::id());
    m.create_database(&db, "orders").await.unwrap();
    let docs: Vec<Document> = (0..30)
        .map(|i| {
            let mut scores = doc! {};
            scores.insert(format!("member{i}@secret.example"), i);
            doc! { "_id": i, "customer": { "email": "ann@secret.example" }, "total": 10.5, "items": [ { "sku": "SECRET-SKU" } ],
            "by_person": scores }
        })
        .collect();
    m.insert(&db, "orders", docs).await.unwrap();
    m.create_index(&db, "orders", doc! { "customer.email": 1 }, doc! {}).await.unwrap();
    m.create_collection(&db, "empty one", Document::new()).await.unwrap();

    let outline = read_outline(session.clone(), db.clone()).await;
    let checked = async {
        let outline = outline.expect("outline");
        let ask = |samples| request_about(session.clone(), &db, outline.clone(), Language::Mongo, "newest orders", "", samples);
        let sent = ask(false).await;
        for want in [
            "MongoDB assistant",
            "collection orders (_id int pk, customer object, customer.email string, total double",
            "items[].sku string",
            "by_person.* int",
            "index customer.email_1 (customer.email)",
            "collection empty one (",
        ] {
            assert!(sent.contains(want), "{want}\n{sent}");
        }
        for value in ["ann@secret.example", "SECRET-SKU", "member1@secret", "10.5"] {
            assert!(!sent.contains(value), "{value}\n{sent}");
        }
        let sent = ask(true).await;
        assert!(sent.contains("sample rows of orders:") && sent.contains("ann@secret.example"), "{sent}");
        // A plan is made without running the statement.
        let statement = mongo_explainable("db.orders.find({'customer.email': 'x'})").unwrap();
        let plan = read_mongo_plan(session.clone(), db.clone(), statement).await.expect("plan");
        assert!(plan.contains("IXSCAN") || plan.to_lowercase().contains("index"), "{plan}");
    };
    let checked = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(checked)).await;
    m.drop_database(&db).await.unwrap();
    checked.unwrap();
}

#[tokio::test]
async fn redis_patterns_go_but_names_and_values_only_when_allowed() {
    use sqlvanta_core::kv::keys::Edit;
    let Some(session) = open_url("SQLVANTA_TEST_REDIS_URL").await else { return };
    let r = session.as_redis().unwrap();
    // A database of its own, emptied before and after.
    const DB: u32 = 11;
    let run = |line: &'static str| {
        let r = session.as_redis().unwrap();
        async move {
            let mut conn = r.dedicated(DB).await.unwrap();
            r.console(&mut conn, &sqlvanta_core::kv::commands::split(line).unwrap()).await.unwrap();
        }
    };
    run("flushdb").await;
    for i in 0..200 {
        let key = format!("user:{}", 7000 + i);
        r.create(DB, key.as_bytes(), &Edit::SetField { old_field: None, field: b"mail".to_vec(), value: b"TOPSECRET".to_vec() })
            .await
            .unwrap();
    }
    for name in ["annabel", "bobby", "cydney"] {
        r.create(DB, format!("cart:{name}:items").as_bytes(), &Edit::PushItem { value: b"HIDDENITEM".to_vec(), front: false })
            .await
            .unwrap();
    }
    run("set dave.smith@secret.example PRIVATE").await;
    run("zadd leaderboard 5 ZMEMBER").await;
    run("sadd tags:ids SETMEMBER").await;
    run("xadd events:log * what STREAMVALUE").await;

    let db = DB.to_string();
    let outline = read_outline(session.clone(), db.clone()).await;
    let checked = async {
        let outline = outline.expect("outline");
        let question = "how many users and carts are there, and the leaderboard?";
        let ask = |samples| request_about(session.clone(), &db, outline.clone(), Language::Redis, question, "AUTH hunter2", samples);
        let sent = ask(false).await;
        for want in
            ["Redis assistant", "keys user:*  (hash × 200)", "keys cart:*:items  (list × 3)", "keys leaderboard  (zset × 1)", "AUTH ***"]
        {
            assert!(sent.contains(want), "{want}\n{sent}");
        }
        for secret in ["7000", "7123", "annabel", "bobby", "cydney", "dave", "TOPSECRET", "HIDDENITEM", "PRIVATE", "ZMEMBER", "hunter2"] {
            assert!(!sent.contains(secret), "{secret}\n{sent}");
        }
        let sent = ask(true).await;
        for want in ["sample keys of user:*:", "(hash): mail | TOPSECRET", "(list): HIDDENITEM", "(zset): ZMEMBER | 5"] {
            assert!(sent.contains(want), "{want}\n{sent}");
        }
        assert!(!sent.contains("hunter2"));
    };
    let checked = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(checked)).await;
    run("flushdb").await;
    checked.unwrap();
}
