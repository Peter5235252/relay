//! End-to-end tests for the local IPC daemon.
// Test code: panicking on unexpected failures is the desired behaviour.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use relay_core::AppSettings;
use relay_daemon::client::Client;
use relay_daemon::{DaemonOptions, read_info_from, run};
use relay_engine::bundled;
use relay_store::{DatabaseKey, Store};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

const TOKEN: &str = "test-token";

fn runtime_dir(_label: &str) -> PathBuf {
    // Unix socket paths are limited to ~104 bytes on macOS, and its temp_dir is
    // far too deep, so keep the directory short and rooted at /tmp.
    let id = uuid::Uuid::new_v4().simple().to_string();
    #[cfg(unix)]
    let base = PathBuf::from("/tmp");
    #[cfg(not(unix))]
    let base = std::env::temp_dir();
    let dir = base.join(format!("rd-{}", &id[..8]));
    std::fs::create_dir_all(&dir).expect("create runtime dir");
    dir
}

fn open_store(settings: &AppSettings) -> Store {
    let store = Store::open_in_memory(&DatabaseKey::new([7u8; 32])).expect("open in-memory store");
    store.save_settings(settings).expect("save settings");
    store
}

async fn start_daemon(dir: &Path, settings: AppSettings) -> JoinHandle<Result<(), String>> {
    let store = open_store(&settings);
    tokio::spawn(run(DaemonOptions {
        store,
        settings,
        runtime: tokio::runtime::Handle::current(),
        bundled: Arc::new(Mutex::new(bundled::BundledState::default())),
        runtime_dir: Some(dir.to_path_buf()),
        token: Some(TOKEN.to_owned()),
    }))
}

async fn connect(dir: &Path) -> Client {
    for _ in 0..400 {
        if let Ok(client) = Client::connect_dir(dir).await {
            return client;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("daemon did not accept connections in {}", dir.display());
}

async fn stop(client: &mut Client, handle: JoinHandle<Result<(), String>>) {
    let _ = client.call("daemon.shutdown", json!({})).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serves_conversations_settings_and_memory() {
    let dir = runtime_dir("crud");
    let handle = start_daemon(&dir, AppSettings::default()).await;
    let mut client = connect(&dir).await;

    let pong = client.call("ping", json!({})).await.expect("ping");
    assert_eq!(pong["pong"], json!(true));

    let status = client
        .call("daemon.status", json!({}))
        .await
        .expect("status");
    assert_eq!(status["daemon"]["protocol"], json!(1));
    assert_eq!(status["clients"], json!(1));

    let created = client
        .call("conversations.create", json!({}))
        .await
        .expect("create conversation");
    let conversation_id = created["conversation"]["id"]
        .as_str()
        .expect("conversation id")
        .to_owned();

    let listed = client
        .call("conversations.list", json!({}))
        .await
        .expect("list conversations");
    assert_eq!(listed["conversations"].as_array().map(Vec::len), Some(1));

    let renamed = client
        .call(
            "conversations.rename",
            json!({"conversation_id": conversation_id, "title": "IPC test"}),
        )
        .await
        .expect("rename conversation");
    assert_eq!(renamed["conversation"]["title"], json!("IPC test"));

    client
        .call(
            "conversations.pin",
            json!({"conversation_id": conversation_id, "pinned": true}),
        )
        .await
        .expect("pin conversation");
    let pinned = client
        .call(
            "conversations.get",
            json!({"conversation_id": conversation_id}),
        )
        .await
        .expect("get conversation");
    assert_eq!(pinned["conversation"]["pinned"], json!(true));

    let updated = client
        .call(
            "settings.update",
            json!({"patch": {"temperature": 0.4, "show_thinking": false}}),
        )
        .await
        .expect("update settings");
    assert_eq!(updated["settings"]["temperature"], json!(0.4));
    assert_eq!(updated["settings"]["show_thinking"], json!(false));

    let settings = client
        .call("settings.get", json!({}))
        .await
        .expect("get settings");
    assert_eq!(settings["settings"]["temperature"], json!(0.4));

    let memory = client
        .call(
            "memory.add",
            json!({"content": "The user prefers dark mode."}),
        )
        .await
        .expect("add memory");
    let memory_id = memory["id"].as_str().expect("memory id").to_owned();
    let memories = client
        .call("memory.list", json!({}))
        .await
        .expect("list memories");
    assert_eq!(memories["memories"].as_array().map(Vec::len), Some(1));

    client
        .call("memory.delete", json!({"id": memory_id}))
        .await
        .expect("delete memory");
    let memories = client
        .call("memory.list", json!({}))
        .await
        .expect("list memories after delete");
    assert_eq!(memories["memories"].as_array().map(Vec::len), Some(0));

    let tools = client
        .call("tools.list", json!({}))
        .await
        .expect("list tools");
    assert!(
        tools["tools"]
            .as_array()
            .is_some_and(|tools| !tools.is_empty())
    );

    let presets = client
        .call("presets.list", json!({}))
        .await
        .expect("list presets");
    assert!(
        presets["presets"]
            .as_array()
            .is_some_and(|items| !items.is_empty())
    );

    let models = client
        .call("models.list", json!({}))
        .await
        .expect("list models");
    assert!(
        models["models"]
            .as_array()
            .is_some_and(|models| !models.is_empty())
    );

    stop(&mut client, handle).await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejects_a_wrong_token() {
    let dir = runtime_dir("auth");
    let handle = start_daemon(&dir, AppSettings::default()).await;

    // Wait until the discovery document is available.
    for _ in 0..400 {
        if read_info_from(&dir).is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let info = read_info_from(&dir).expect("discovery document");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(relay_daemon::token_path(&dir))
            .expect("token metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "token file must not be group/world readable");
    }
    let error = Client::connect_info(&info, "not-the-token")
        .await
        .expect_err("wrong token must fail");
    assert!(error.contains("authentication required"), "{error}");

    let mut client = connect(&dir).await;
    stop(&mut client, handle).await;
    let _ = std::fs::remove_dir_all(dir);
}

/// Wrap SSE `data:` lines in an HTTP response.
fn sse_response(chunks: &[&str]) -> String {
    let mut body = String::from(concat!(
        "HTTP/1.1 200 OK\r\n",
        "Content-Type: text/event-stream\r\n",
        "Cache-Control: no-cache\r\n",
        "Connection: close\r\n",
        "\r\n",
    ));
    for chunk in chunks {
        body.push_str("data: ");
        body.push_str(chunk);
        body.push_str("\n\n");
    }
    body.push_str("data: [DONE]\n\n");
    body
}

/// A minimal OpenAI-compatible SSE endpoint used to exercise the turn pipeline
/// without a network provider or an API key. It answers the Nth connection
/// with the Nth scripted response (the last one repeats), after `delay`.
async fn fake_openai_script(delay: Duration, responses: Vec<String>) -> String {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind fake endpoint");
    let address = listener.local_addr().expect("fake endpoint address");
    tokio::spawn(async move {
        let mut served = 0usize;
        while let Ok((mut socket, _)) = listener.accept().await {
            let index = served.min(responses.len() - 1);
            served += 1;
            let response = responses[index].clone();
            tokio::spawn(async move {
                let mut buffer = [0u8; 65536];
                let _ = socket.read(&mut buffer).await;
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    format!("http://{address}/v1")
}

async fn fake_openai(delay: Duration) -> String {
    let response = sse_response(&[
        "{\"choices\":[{\"delta\":{\"content\":\"Hello\"}}]}",
        concat!(
            "{\"choices\":[{\"delta\":{\"content\":\" from the daemon.\"}}],",
            "\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}"
        ),
    ]);
    fake_openai_script(delay, vec![response]).await
}

fn local_settings(endpoint: &str) -> AppSettings {
    AppSettings {
        local_base_url: endpoint.to_owned(),
        local_model: "test-model".to_owned(),
        ..AppSettings::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streams_a_chat_turn_and_persists_it() {
    let endpoint = fake_openai(Duration::ZERO).await;
    let dir = runtime_dir("turn");
    let handle = start_daemon(&dir, local_settings(&endpoint)).await;
    let mut client = connect(&dir).await;

    let mut events = Vec::new();
    let result = client
        .call_with_events(
            "chat.send",
            json!({"message": "Say hello", "model": "local/test-model"}),
            |event| events.push(event.method.clone()),
        )
        .await
        .expect("chat.send");

    assert_eq!(result["text"], json!("Hello from the daemon."));
    assert_eq!(result["usage"]["input_tokens"], json!(10));
    assert_eq!(result["usage"]["output_tokens"], json!(5));
    assert!(result["message_id"].is_string());
    assert_eq!(result["cancelled"], json!(false));
    assert!(
        events.iter().any(|event| event == "turn.started"),
        "{events:?}"
    );
    assert!(
        events.iter().any(|event| event == "turn.text"),
        "{events:?}"
    );
    assert!(
        events.iter().any(|event| event == "turn.completed"),
        "{events:?}"
    );

    let conversation_id = result["conversation_id"].as_str().expect("conversation id");
    let stored = client
        .call(
            "conversations.get",
            json!({"conversation_id": conversation_id}),
        )
        .await
        .expect("stored conversation");
    assert_eq!(stored["conversation"]["message_count"], json!(2));
    assert_eq!(stored["messages"][0]["role"], json!("user"));
    assert_eq!(stored["messages"][1]["role"], json!("assistant"));

    stop(&mut client, handle).await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejects_a_second_turn_and_cancels_the_first() {
    let endpoint = fake_openai(Duration::from_secs(5)).await;
    let dir = runtime_dir("conflict");
    let handle = start_daemon(&dir, local_settings(&endpoint)).await;
    let mut client = connect(&dir).await;

    let started = client
        .call(
            "chat.start",
            json!({"message": "hold on", "model": "local/test-model"}),
        )
        .await
        .expect("chat.start");
    let turn_id = started["turn_id"].as_str().expect("turn id").to_owned();
    let conversation_id = started["conversation_id"]
        .as_str()
        .expect("conversation id")
        .to_owned();

    let error = client
        .call(
            "chat.start",
            json!({
                "message": "second",
                "conversation_id": conversation_id,
                "model": "local/test-model",
            }),
        )
        .await
        .expect_err("a concurrent turn must be rejected");
    assert!(error.contains("already has active turn"), "{error}");

    client
        .call("chat.cancel", json!({"turn_id": turn_id}))
        .await
        .expect("cancel");
    let result = client
        .call(
            "chat.wait",
            json!({"turn_id": turn_id, "timeout_ms": 10_000}),
        )
        .await
        .expect("wait for cancelled turn");
    assert_eq!(result["cancelled"], json!(true));
    assert!(result["error"].is_null());

    stop(&mut client, handle).await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reports_unknown_methods_and_models() {
    let dir = runtime_dir("errors");
    let handle = start_daemon(&dir, AppSettings::default()).await;
    let mut client = connect(&dir).await;

    let error = client
        .call("does.not.exist", json!({}))
        .await
        .expect_err("unknown method");
    assert!(error.contains("unknown method"), "{error}");

    let error = client
        .call("conversations.create", json!({"model": "nope/nope"}))
        .await
        .expect_err("unknown model");
    assert!(error.contains("unknown model"), "{error}");

    let error = client
        .call("chat.wait", json!({"turn_id": "missing"}))
        .await
        .expect_err("unknown turn");
    assert!(error.contains("does not exist"), "{error}");

    let unknown: Value = client
        .call("daemon.status", json!({}))
        .await
        .expect("status");
    assert_eq!(unknown["active_turns"], json!(0));

    stop(&mut client, handle).await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_and_image_attachments_reach_the_stored_user_message() {
    let endpoint = fake_openai(Duration::ZERO).await;
    let dir = runtime_dir("attach");
    let handle = start_daemon(&dir, local_settings(&endpoint)).await;
    let mut client = connect(&dir).await;

    let result = client
        .call(
            "chat.send",
            json!({
                "message": "Summarize these",
                "model": "local/test-model",
                "attachments": [
                    {"type": "image", "media_type": "image/png", "data": "iVBORw0KGgo=", "name": "a.png"},
                    {"type": "text", "text": "--- notes.txt ---\nhello notes"},
                ],
            }),
        )
        .await
        .expect("chat.send with attachments");
    let conversation_id = result["conversation_id"].as_str().expect("conversation id");
    let stored = client
        .call(
            "conversations.get",
            json!({"conversation_id": conversation_id}),
        )
        .await
        .expect("stored conversation");
    let blocks = stored["messages"][0]["blocks"]
        .as_array()
        .expect("user blocks");
    let kinds: Vec<_> = blocks.iter().map(|block| block["type"].clone()).collect();
    assert_eq!(kinds, [json!("text"), json!("image"), json!("text")]);
    assert_eq!(blocks[0]["text"], json!("Summarize these"));
    assert_eq!(blocks[2]["text"], json!("--- notes.txt ---\nhello notes"));

    // An attachment alone is a valid message.
    let result = client
        .call(
            "chat.send",
            json!({
                "model": "local/test-model",
                "attachments": [{"type": "text", "text": "--- only.txt ---\nx"}],
            }),
        )
        .await
        .expect("attachment-only message");
    assert_eq!(result["text"], json!("Hello from the daemon."));

    stop(&mut client, handle).await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_attachments_are_rejected_before_anything_is_created() {
    let dir = runtime_dir("attach-bad");
    let handle = start_daemon(&dir, AppSettings::default()).await;
    let mut client = connect(&dir).await;

    let nine: Vec<Value> = (0..9)
        .map(|i| json!({"type": "text", "text": format!("--- {i}.txt ---\nx")}))
        .collect();
    let error = client
        .call(
            "chat.start",
            json!({"message": "hi", "model": "local/test-model", "attachments": nine}),
        )
        .await
        .expect_err("too many attachments");
    assert!(error.contains("too many attachments (max 8)"), "{error}");

    let error = client
        .call(
            "chat.start",
            json!({
                "message": "hi",
                "model": "local/test-model",
                "attachments": [{"type": "tool_result", "id": "1", "output": "x"}],
            }),
        )
        .await
        .expect_err("unsupported block");
    assert!(error.contains("unsupported attachment"), "{error}");

    let big = "a".repeat(2 * 1024 * 1024 + 1);
    let error = client
        .call(
            "chat.start",
            json!({
                "message": "hi",
                "model": "local/test-model",
                "attachments": [{"type": "text", "text": big}],
            }),
        )
        .await
        .expect_err("oversized text");
    assert!(error.contains("too large"), "{error}");

    let error = client
        .call("chat.start", json!({"model": "local/test-model"}))
        .await
        .expect_err("empty request");
    assert!(error.contains("message or attachment required"), "{error}");

    let listed = client
        .call("conversations.list", json!({}))
        .await
        .expect("list conversations");
    assert_eq!(listed["conversations"].as_array().map(Vec::len), Some(0));

    stop(&mut client, handle).await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn usage_merges_across_requests_and_failed_tools_are_flagged() {
    // First request: the model says what it will do, then asks to read a file
    // that does not exist.
    let first = sse_response(&[
        "{\"choices\":[{\"delta\":{\"content\":\"Reading the file. \"}}]}",
        concat!(
            "{\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",",
            "\"function\":{\"name\":\"read_file\",",
            "\"arguments\":\"{\\\"path\\\":\\\"/nonexistent/relay-ipc-test.txt\\\"}\"}}]}}],",
            "\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":8,\"total_tokens\":18}}"
        ),
    ]);
    // Second request: a final answer with a larger prompt but fewer outputs.
    let second = sse_response(&[concat!(
        "{\"choices\":[{\"delta\":{\"content\":\"Could not read it.\"}}],",
        "\"usage\":{\"prompt_tokens\":20,\"completion_tokens\":3,\"total_tokens\":23}}"
    )]);
    let endpoint = fake_openai_script(Duration::ZERO, vec![first, second]).await;
    let dir = runtime_dir("tools");
    let settings = AppSettings {
        tool_approval: relay_core::ToolApproval::All,
        ..local_settings(&endpoint)
    };
    let handle = start_daemon(&dir, settings).await;
    let mut client = connect(&dir).await;

    let mut tool_results = Vec::new();
    let mut usage_events = Vec::new();
    let result = client
        .call_with_events(
            "chat.send",
            json!({"message": "read it", "model": "local/test-model"}),
            |event| match event.method.as_str() {
                "turn.tool_result" => tool_results.push(event.params.clone()),
                "turn.usage" => usage_events.push(event.params["usage"].clone()),
                _ => {}
            },
        )
        .await
        .expect("chat.send with a tool loop");

    assert_eq!(tool_results.len(), 1, "{tool_results:?}");
    assert_eq!(tool_results[0]["is_error"], json!(true), "{tool_results:?}");
    assert!(
        tool_results[0]["output"]
            .as_str()
            .is_some_and(|output| output.starts_with("error:")),
        "{tool_results:?}"
    );
    // Largest value of each counter across both requests, not the last report.
    assert_eq!(result["usage"]["input_tokens"], json!(20));
    assert_eq!(result["usage"]["output_tokens"], json!(8));
    let last = usage_events.last().expect("usage event");
    assert_eq!(last["input_tokens"], json!(20));
    assert_eq!(last["output_tokens"], json!(8));

    // The text before and after the tool call is joined with a paragraph break.
    assert_eq!(
        result["text"],
        json!("Reading the file. \n\nCould not read it.")
    );
    // The stored assistant message is chronological: text, call, result, text.
    let conversation_id = result["conversation_id"].as_str().expect("conversation id");
    let stored = client
        .call(
            "conversations.get",
            json!({"conversation_id": conversation_id}),
        )
        .await
        .expect("stored conversation");
    let blocks = stored["messages"][1]["blocks"].as_array().expect("blocks");
    let kinds: Vec<&str> = blocks
        .iter()
        .map(|block| block["type"].as_str().expect("block type"))
        .collect();
    assert_eq!(
        kinds,
        ["text", "tool_use", "tool_result", "text"],
        "{blocks:?}"
    );
    assert_eq!(blocks[0]["text"], json!("Reading the file. "));
    assert_eq!(blocks[3]["text"], json!("Could not read it."));

    stop(&mut client, handle).await;
    let _ = std::fs::remove_dir_all(dir);
}

/// Like `fake_openai`, but records every request body it receives.
async fn recording_openai() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind fake endpoint");
    let address = listener.local_addr().expect("fake endpoint address");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    let response = sse_response(&["{\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}"]);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let response = response.clone();
            let log = Arc::clone(&log);
            tokio::spawn(async move {
                let mut data = Vec::new();
                let mut buffer = [0u8; 65536];
                // Read until the JSON body is complete (headers + content-length).
                while let Ok(n) = socket.read(&mut buffer).await {
                    if n == 0 {
                        break;
                    }
                    data.extend_from_slice(&buffer[..n]);
                    let text = String::from_utf8_lossy(&data).into_owned();
                    if let Some((head, body)) = text.split_once("\r\n\r\n") {
                        let length = head
                            .to_ascii_lowercase()
                            .lines()
                            .find_map(|line| {
                                line.strip_prefix("content-length:")?.trim().parse().ok()
                            })
                            .unwrap_or(0usize);
                        if body.len() >= length {
                            break;
                        }
                    }
                }
                log.lock()
                    .expect("log")
                    .push(String::from_utf8_lossy(&data).into_owned());
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    (format!("http://{address}/v1"), seen)
}

/// Appends every string found anywhere in a JSON value, one per line.
fn collect_strings(value: &Value, out: &mut String) {
    match value {
        Value::String(text) => {
            out.push_str(text);
            out.push('\n');
        }
        Value::Array(items) => items.iter().for_each(|item| collect_strings(item, out)),
        Value::Object(map) => map.values().for_each(|item| collect_strings(item, out)),
        _ => {}
    }
}

/// The decoded text of the last recorded provider request body.
///
/// The raw body is JSON, where Windows path separators are escaped (`\\`), so
/// assertions must run against the decoded strings rather than the raw bytes.
fn last_request(seen: &Arc<Mutex<Vec<String>>>) -> String {
    let raw = seen
        .lock()
        .expect("log")
        .last()
        .cloned()
        .expect("a provider request");
    let body = raw.split_once("\r\n\r\n").map_or(raw.as_str(), |(_, b)| b);
    let json: Value = serde_json::from_str(body).expect("request body is JSON");
    let mut text = String::new();
    collect_strings(&json, &mut text);
    text
}

fn temp_workspace() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("relay-ws-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).expect("workspace dir");
    std::fs::canonicalize(dir).expect("canonical workspace")
}

fn listed_count(value: &Value) -> usize {
    value["conversations"].as_array().map_or(0, Vec::len)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turn_workspace_resolution() {
    let (endpoint, seen) = recording_openai().await;
    let dir = runtime_dir("workspace");
    let handle = start_daemon(&dir, local_settings(&endpoint)).await;
    let mut client = connect(&dir).await;
    let model = "local/test-model";

    // (a) An explicit folder is used and stored on the new conversation.
    let first = temp_workspace();
    let result = client
        .call(
            "chat.send",
            json!({"message": "hi", "model": model, "workspace": first}),
        )
        .await
        .expect("explicit workspace");
    let id = result["conversation_id"].as_str().expect("id").to_owned();
    assert!(
        last_request(&seen).contains(&format!("Workspace root: {}", first.display())),
        "request should name the explicit root"
    );
    let stored = client
        .call("conversations.get", json!({"conversation_id": id}))
        .await
        .expect("get");
    assert_eq!(
        stored["conversation"]["workspace"],
        json!(first.to_string_lossy())
    );
    let listed = client
        .call("conversations.list", json!({}))
        .await
        .expect("list");
    assert_eq!(
        listed["conversations"][0]["workspace"],
        json!(first.to_string_lossy())
    );

    // (b) With no param, the stored folder is used.
    client
        .call(
            "chat.send",
            json!({"conversation_id": id, "message": "again", "model": model}),
        )
        .await
        .expect("stored workspace");
    assert!(
        last_request(&seen).contains(&format!("Workspace root: {}", first.display())),
        "request should name the stored root"
    );

    // (a) A different explicit folder wins and updates the stored value.
    let second = temp_workspace();
    client
        .call(
            "chat.send",
            json!({
                "conversation_id": id, "message": "move", "model": model,
                "workspace": second,
            }),
        )
        .await
        .expect("switch workspace");
    assert!(last_request(&seen).contains(&format!("Workspace root: {}", second.display())));
    let stored = client
        .call("conversations.get", json!({"conversation_id": id}))
        .await
        .expect("get");
    assert_eq!(
        stored["conversation"]["workspace"],
        json!(second.to_string_lossy())
    );

    // (a) An invalid explicit folder is an error and starts nothing.
    let before = seen.lock().expect("log").len();
    let count = listed_count(
        &client
            .call("conversations.list", json!({}))
            .await
            .expect("list"),
    );
    let missing = first.join("does-not-exist");
    for params in [
        json!({"message": "x", "model": model, "workspace": missing}),
        json!({"conversation_id": id, "message": "x", "model": model, "workspace": missing}),
    ] {
        let error = client
            .call("chat.send", params)
            .await
            .expect_err("missing workspace");
        assert!(error.contains("workspace"), "{error}");
    }
    let file = first.join("file.txt");
    std::fs::write(&file, "x").expect("file");
    let error = client
        .call(
            "chat.send",
            json!({"message": "x", "model": model, "workspace": file}),
        )
        .await
        .expect_err("file workspace");
    assert!(error.contains("not a directory"), "{error}");
    assert_eq!(seen.lock().expect("log").len(), before);
    let after = listed_count(
        &client
            .call("conversations.list", json!({}))
            .await
            .expect("list"),
    );
    assert_eq!(after, count);
    let stored = client
        .call("conversations.get", json!({"conversation_id": id}))
        .await
        .expect("get");
    assert_eq!(
        stored["conversation"]["workspace"],
        json!(second.to_string_lossy())
    );

    // (b) A stored folder that has since disappeared is an error.
    let gone = temp_workspace();
    let moved = gone.with_extension("gone");
    let result = client
        .call(
            "chat.send",
            json!({"message": "hi", "model": model, "workspace": gone}),
        )
        .await
        .expect("create in gone");
    let gone_id = result["conversation_id"].as_str().expect("id").to_owned();
    std::fs::rename(&gone, &moved).expect("move folder away");
    let before = seen.lock().expect("log").len();
    let error = client
        .call(
            "chat.send",
            json!({"conversation_id": gone_id, "message": "x", "model": model}),
        )
        .await
        .expect_err("stored folder missing");
    assert!(error.contains("no longer exists"), "{error}");
    assert_eq!(seen.lock().expect("log").len(), before);

    // (c) With nothing stored and no param, fall back to the process directory.
    let result = client
        .call("chat.send", json!({"message": "hi", "model": model}))
        .await
        .expect("fallback");
    let cwd = std::fs::canonicalize(std::env::current_dir().expect("cwd")).expect("canonical");
    assert!(
        last_request(&seen).contains(&format!("Workspace root: {}", cwd.display())),
        "request should name the process directory"
    );
    let fallback_id = result["conversation_id"].as_str().expect("id");
    let stored = client
        .call("conversations.get", json!({"conversation_id": fallback_id}))
        .await
        .expect("get");
    assert_eq!(stored["conversation"]["workspace"], Value::Null);

    stop(&mut client, handle).await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_rpcs_accept_old_and_new_params() {
    let dir = runtime_dir("memory-v2");
    let handle = start_daemon(&dir, AppSettings::default()).await;
    let mut client = connect(&dir).await;
    let workspace = runtime_dir("memory-workspace");
    let canonical = std::fs::canonicalize(&workspace).expect("canonical");
    let scope = format!("workspace:{}", canonical.display());

    // Old shape: content only, no params to list.
    let old = client
        .call("memory.add", json!({"content": "  old style  "}))
        .await
        .expect("old add");
    assert!(old["id"].is_string());
    assert_eq!(old["content"], json!("old style"));
    assert_eq!(old["scope"], json!("global"));
    assert_eq!(old["kind"], json!("note"));
    assert_eq!(old["source"], json!("user"));
    assert_eq!(old["pinned"], json!(false));

    // Re-adding the same text returns the same memory.
    let again = client
        .call("memory.add", json!({"content": "old style"}))
        .await
        .expect("dedupe");
    assert_eq!(again["id"], old["id"]);

    let new = client
        .call(
            "memory.add",
            json!({
                "content": "uses cargo",
                "scope": scope,
                "kind": "project",
                "pinned": true,
            }),
        )
        .await
        .expect("new add");
    assert_eq!(new["scope"], json!(scope));
    assert_eq!(new["kind"], json!("project"));
    assert_eq!(new["pinned"], json!(true));

    let all = client
        .call("memory.list", json!({}))
        .await
        .expect("list all");
    let items = all["memories"].as_array().expect("array");
    assert_eq!(items.len(), 2);
    // Pinned first.
    assert_eq!(items[0]["content"], json!("uses cargo"));
    assert!(items[1].get("id").is_some() && items[1].get("content").is_some());

    let global_only = client
        .call("memory.list", json!({"scope": "global"}))
        .await
        .expect("global");
    assert_eq!(global_only["memories"].as_array().map(Vec::len), Some(1));
    let workspace_only = client
        .call("memory.list", json!({"scope": scope}))
        .await
        .expect("workspace");
    assert_eq!(workspace_only["memories"].as_array().map(Vec::len), Some(1));
    let both = client
        .call(
            "memory.list",
            json!({"scope": scope, "include_global": true, "query": "STYLE"}),
        )
        .await
        .expect("both");
    assert_eq!(both["memories"].as_array().map(Vec::len), Some(1));

    for bad in [
        json!({"content": "x", "kind": "bogus"}),
        json!({"content": "x", "scope": "elsewhere"}),
        json!({"content": "x", "scope": "workspace:relative/path"}),
        json!({"content": "   "}),
    ] {
        let error = client
            .call("memory.add", bad.clone())
            .await
            .expect_err("rejected");
        assert!(!error.is_empty(), "{bad}");
    }

    stop(&mut client, handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_memory_changes_are_announced_and_undoable() {
    let first = sse_response(&[concat!(
        "{\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",",
        "\"function\":{\"name\":\"memory_save\",",
        "\"arguments\":\"{\\\"content\\\":\\\"Prefers tabs\\\",\\\"kind\\\":\\\"preference\\\"}\"}}]}}]}"
    )]);
    let second = sse_response(&["{\"choices\":[{\"delta\":{\"content\":\"Noted.\"}}]}"]);
    let endpoint = fake_openai_script(Duration::ZERO, vec![first, second]).await;
    let dir = runtime_dir("memory-tools");
    let handle = start_daemon(&dir, local_settings(&endpoint)).await;
    let mut client = connect(&dir).await;

    let mut changes = Vec::new();
    let mut tool_results = Vec::new();
    client
        .call_with_events(
            "chat.send",
            json!({"message": "remember I like tabs", "model": "local/test-model"}),
            |event| match event.method.as_str() {
                "turn.memory_changed" => changes.push(event.params.clone()),
                "turn.tool_result" => tool_results.push(event.params.clone()),
                _ => {}
            },
        )
        .await
        .expect("chat.send with a memory tool");

    assert_eq!(tool_results.len(), 1, "{tool_results:?}");
    assert_eq!(
        tool_results[0]["is_error"],
        json!(false),
        "{tool_results:?}"
    );
    assert_eq!(changes.len(), 1, "{changes:?}");
    let change = &changes[0];
    assert_eq!(change["action"], json!("saved"));
    assert_eq!(change["summary"], json!("Prefers tabs"));
    let id = change["id"].as_str().expect("id").to_owned();
    let token = change["undo"].as_str().expect("undo token").to_owned();

    let listed = client
        .call("memory.list", json!({}))
        .await
        .expect("list memories");
    let memories = listed["memories"].as_array().expect("memories");
    assert_eq!(memories.len(), 1, "{listed}");
    assert_eq!(memories[0]["id"], json!(id));
    assert_eq!(memories[0]["source"], json!("agent"));
    assert_eq!(memories[0]["kind"], json!("preference"));

    // A garbage token is a parameter error and changes nothing.
    let bad = client
        .call("memory.undo", json!({"token": "not a token"}))
        .await
        .expect_err("bad token");
    assert!(format!("{bad:?}").contains("32602"), "{bad:?}");

    let undone = client
        .call("memory.undo", json!({"token": token}))
        .await
        .expect("undo");
    assert_eq!(undone["undone"], json!(true));
    let listed = client
        .call("memory.list", json!({}))
        .await
        .expect("list memories");
    assert!(listed["memories"].as_array().expect("memories").is_empty());

    stop(&mut client, handle).await;
    let _ = std::fs::remove_dir_all(dir);
}

fn text_response(text: &str) -> String {
    sse_response(&[&format!(
        "{{\"choices\":[{{\"delta\":{{\"content\":\"{text}\"}}}}],\
         \"usage\":{{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}}}"
    )])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_compact_summarizes_older_messages_and_keeps_the_transcript() {
    let endpoint = fake_openai_script(
        Duration::ZERO,
        vec![
            text_response("first answer"),
            text_response("second answer"),
            text_response("## User goals\\nDaemon summary"),
        ],
    )
    .await;
    let dir = runtime_dir("compact");
    let handle = start_daemon(&dir, local_settings(&endpoint)).await;
    let mut client = connect(&dir).await;

    let first = client
        .call(
            "chat.send",
            json!({"message": "first question", "model": "local/test-model"}),
        )
        .await
        .expect("first turn");
    let conversation_id = first["conversation_id"].as_str().expect("id").to_owned();

    // One turn only: nothing is older than the most recent messages.
    let nothing = client
        .call("chat.compact", json!({"conversation_id": conversation_id}))
        .await
        .expect("compact one turn");
    assert_eq!(nothing["compacted"], json!(false));

    client
        .call(
            "chat.send",
            json!({"conversation_id": conversation_id, "message": "second question"}),
        )
        .await
        .expect("second turn");

    let mut events = Vec::new();
    let result = client
        .call_with_events(
            "chat.compact",
            json!({"conversation_id": conversation_id}),
            |event| events.push(event.method.clone()),
        )
        .await
        .expect("compact");
    assert_eq!(result["compacted"], json!(true), "{result}");
    assert_eq!(result["compaction"]["summarized_messages"], json!(2));
    assert!(
        result["compaction"]["summary"]
            .as_str()
            .is_some_and(|s| s.contains("Daemon summary")),
        "{result}"
    );
    assert!(events.iter().any(|e| e == "turn.compacted"), "{events:?}");

    let stored = client
        .call(
            "conversations.get",
            json!({"conversation_id": conversation_id}),
        )
        .await
        .expect("stored");
    // Nothing deleted; the compaction is listed with its boundary.
    assert_eq!(stored["messages"].as_array().map(Vec::len), Some(4));
    let compactions = stored["compactions"].as_array().expect("compactions");
    assert_eq!(compactions.len(), 1);
    assert_eq!(
        compactions[0]["covers_through_message_id"],
        stored["messages"][1]["id"]
    );

    let missing = client
        .call("chat.compact", json!({"conversation_id": "nope"}))
        .await;
    assert!(missing.is_err());

    stop(&mut client, handle).await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compaction_trigger_setting_round_trips_through_settings_update() {
    let dir = runtime_dir("trigger");
    let handle = start_daemon(&dir, AppSettings::default()).await;
    let mut client = connect(&dir).await;
    let initial = client.call("settings.get", json!({})).await.expect("get");
    assert_eq!(
        initial["settings"]["compaction_trigger_tokens"],
        json!(200_000)
    );
    let off = client
        .call(
            "settings.update",
            json!({"patch": {"compaction_trigger_tokens": null}}),
        )
        .await
        .expect("off");
    assert_eq!(off["settings"]["compaction_trigger_tokens"], Value::Null);
    let clamped = client
        .call(
            "settings.update",
            json!({"patch": {"compaction_trigger_tokens": 10}}),
        )
        .await
        .expect("clamped");
    assert_eq!(
        clamped["settings"]["compaction_trigger_tokens"],
        json!(8_000)
    );
    stop(&mut client, handle).await;
    let _ = std::fs::remove_dir_all(dir);
}
