//! Bridges Tokio-based provider streams into the GPUI event loop.
//!
//! The provider client is async and requires Tokio. GPUI runs its own executor
//! on the UI thread, so Relay keeps a Tokio runtime for network work and hands
//! events back over a `smol` channel. That channel is executor-agnostic and is
//! what the GPUI task awaits.

use relay_core::{
    AgentMode, ModelSelection, Provider, RequestMessage, Role, ToolApproval, ToolCall, find_model,
    should_auto_approve,
};
use relay_providers::{ChatRequest, ProviderClient, StreamEvent};
use smol::channel::{Receiver, unbounded};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::runtime::Handle;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

/// Approval request sent to the UI for a tool call.
pub struct ApprovalRequest {
    pub call: ToolCall,
    pub respond: oneshot::Sender<bool>,
}

/// A provider request that has been handed to the network runtime.
pub struct StartedStream {
    pub events: Receiver<StreamEvent>,
    pub error: Receiver<String>,
    pub approvals: Receiver<ApprovalRequest>,
    pub cancel: CancellationToken,
}

/// Context needed to execute delegation/subagent tool calls.
#[derive(Clone, Debug)]
pub struct DelegateContext {
    pub ollama_base_url: String,
    pub ollama_model: String,
    pub local_base_url: String,
    pub local_model: String,
}

impl DelegateContext {
    pub fn from_settings(settings: &relay_core::AppSettings) -> Self {
        Self {
            ollama_base_url: settings.ollama_base_url.clone(),
            ollama_model: settings.ollama_model.clone(),
            local_base_url: settings.local_base_url.clone(),
            local_model: settings.local_model.clone(),
        }
    }
}

/// Maximum bytes of any single tool result handed back to the model.
pub const MAX_TOOL_OUTPUT_BYTES: usize = 64 * 1024;
/// Default `run_command` timeout.
pub const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(120);
const MIN_COMMAND_TIMEOUT_SECS: u64 = 1;
const MAX_COMMAND_TIMEOUT_SECS: u64 = 600;
/// Bytes retained per stdout/stderr stream (split evenly head/tail).
const COMMAND_STREAM_CAP: usize = 48 * 1024;

/// Truncate `s` to roughly `max_bytes`, keeping the head and tail and
/// inserting a note about the omitted bytes. Char-boundary safe.
pub fn truncate_output(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let half = max_bytes / 2;
    let mut head_end = half.min(s.len());
    while !s.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = s.len().saturating_sub(half).max(head_end);
    while !s.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    format!(
        "{}\n\n[... truncated {} bytes ...]\n\n{}",
        &s[..head_end],
        tail_start - head_end,
        &s[tail_start..]
    )
}

/// Read lines `offset..offset+limit` (1-based) streaming, with a total-lines header.
fn read_file_range(path: &str, offset: u64, limit: Option<u64>) -> std::io::Result<String> {
    use std::io::BufRead;
    let mut reader = std::io::BufReader::new(std::fs::File::open(path)?);
    let end = limit.map(|l| offset.saturating_add(l)); // exclusive
    let mut out = String::new();
    let mut buf = Vec::new();
    let mut total = 0u64;
    let mut collected = 0u64;
    loop {
        buf.clear();
        if reader.read_until(b'\n', &mut buf)? == 0 {
            break;
        }
        total += 1;
        if total >= offset && end.is_none_or(|e| total < e) {
            // Stop retaining once clearly past the output budget; keep counting lines.
            if out.len() <= MAX_TOOL_OUTPUT_BYTES * 2 {
                out.push_str(&String::from_utf8_lossy(&buf));
            }
            collected += 1;
        }
    }
    let header = if collected == 0 {
        format!("[no lines in range; file has {total} lines]\n")
    } else {
        format!("[lines {}-{} of {total}]\n", offset, offset + collected - 1)
    };
    Ok(header + &out)
}

/// Head+tail byte capture that never holds more than `cap` bytes.
struct Capture {
    head: Vec<u8>,
    tail: Vec<u8>,
    total: usize,
    cap: usize,
}

impl Capture {
    fn new(cap: usize) -> Self {
        Self {
            head: Vec::new(),
            tail: Vec::new(),
            total: 0,
            cap,
        }
    }

    fn push(&mut self, mut data: &[u8]) {
        self.total += data.len();
        let head_cap = self.cap / 2;
        if self.head.len() < head_cap {
            let n = (head_cap - self.head.len()).min(data.len());
            self.head.extend_from_slice(&data[..n]);
            data = &data[n..];
        }
        if data.is_empty() {
            return;
        }
        let tail_cap = self.cap - head_cap;
        self.tail.extend_from_slice(data);
        if self.tail.len() > tail_cap * 2 {
            let cut = self.tail.len() - tail_cap;
            self.tail.drain(..cut);
        }
    }

    fn render(&self) -> String {
        let tail_cap = self.cap - self.cap / 2;
        let tail = if self.tail.len() > tail_cap {
            &self.tail[self.tail.len() - tail_cap..]
        } else {
            &self.tail[..]
        };
        let omitted = self.total - self.head.len() - tail.len();
        if omitted == 0 {
            let mut all = self.head.clone();
            all.extend_from_slice(tail);
            return String::from_utf8_lossy(&all).into_owned();
        }
        format!(
            "{}\n\n[... truncated {omitted} bytes ...]\n\n{}",
            String::from_utf8_lossy(&self.head),
            String::from_utf8_lossy(tail)
        )
    }
}

async fn pump<R: AsyncRead + Unpin>(mut r: R, cap: Arc<Mutex<Capture>>) {
    let mut buf = [0u8; 8192];
    loop {
        match r.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => cap
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(&buf[..n]),
        }
    }
}

/// Run a shell command with timeout, cancellation and bounded output capture.
async fn run_shell_command(cmd: &str, timeout: Duration, cancel: &CancellationToken) -> String {
    let mut command =
        tokio::process::Command::from(relay_core::shell_command(&relay_core::default_shell(), cmd));
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => return format!("error: {e}"),
    };
    let out_cap = Arc::new(Mutex::new(Capture::new(COMMAND_STREAM_CAP)));
    let err_cap = Arc::new(Mutex::new(Capture::new(COMMAND_STREAM_CAP)));
    let mut readers = Vec::new();
    if let Some(o) = child.stdout.take() {
        readers.push(tokio::spawn(pump(o, out_cap.clone())));
    }
    if let Some(e) = child.stderr.take() {
        readers.push(tokio::spawn(pump(e, err_cap.clone())));
    }

    enum End {
        Done(std::io::Result<std::process::ExitStatus>),
        Timeout,
        Cancelled,
    }
    let end = tokio::select! {
        r = child.wait() => End::Done(r),
        _ = tokio::time::sleep(timeout) => End::Timeout,
        _ = cancel.cancelled() => End::Cancelled,
    };
    if !matches!(end, End::Done(_)) {
        let _ = child.kill().await;
    }
    // Let readers drain; bounded in case a grandchild keeps the pipe open.
    let drain = async {
        for r in &mut readers {
            let _ = r.await;
        }
    };
    if tokio::time::timeout(Duration::from_millis(500), drain)
        .await
        .is_err()
    {
        for r in &readers {
            r.abort();
        }
    }
    let stdout = out_cap.lock().unwrap_or_else(|e| e.into_inner()).render();
    let stderr = err_cap.lock().unwrap_or_else(|e| e.into_inner()).render();
    let body = format!("stdout:\n{stdout}\nstderr:\n{stderr}");
    match end {
        End::Done(Ok(status)) => format!("exit={status}\n{body}"),
        End::Done(Err(e)) => format!("error: {e}"),
        End::Timeout => format!(
            "error: command timed out after {}s (killed)\npartial output:\n{body}",
            timeout.as_secs()
        ),
        End::Cancelled => format!("error: command cancelled\npartial output:\n{body}"),
    }
}

async fn run_local_tool(call: &ToolCall, mode: AgentMode, cancel: &CancellationToken) -> String {
    // Strict Plan mode: read-only for local fs/commands.
    if mode == AgentMode::Plan
        && !matches!(
            call.name.as_str(),
            "read_file" | "list_dir" | "web_search" | "fetch_url"
        )
    {
        return "error: tool not allowed in Plan mode".to_owned();
    }
    match call.name.as_str() {
        "read_file" => {
            let path = call
                .arguments
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if path.is_empty() {
                return "error: missing path".to_owned();
            }
            let offset = call.arguments.get("offset").and_then(|v| v.as_u64());
            let limit = call.arguments.get("limit").and_then(|v| v.as_u64());
            if offset.is_none() && limit.is_none() {
                return std::fs::read_to_string(path).unwrap_or_else(|e| format!("error: {e}"));
            }
            read_file_range(path, offset.unwrap_or(1).max(1), limit)
                .unwrap_or_else(|e| format!("error: {e}"))
        }
        "list_dir" => {
            let path = call
                .arguments
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or(".")
                .trim();
            let path = if path.is_empty() { "." } else { path };
            match std::fs::read_dir(path) {
                Ok(rd) => rd
                    .filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .collect::<Vec<_>>()
                    .join("\n"),
                Err(e) => format!("error: {e}"),
            }
        }
        "run_command" => {
            if mode == AgentMode::Plan {
                return "error: run_command not allowed in Plan mode".to_owned();
            }
            let cmd = call
                .arguments
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if cmd.is_empty() {
                return "error: missing command".to_owned();
            }
            let timeout = call
                .arguments
                .get("timeout_secs")
                .and_then(|v| v.as_u64())
                .map(|n| n.clamp(MIN_COMMAND_TIMEOUT_SECS, MAX_COMMAND_TIMEOUT_SECS))
                .map(Duration::from_secs)
                .unwrap_or(DEFAULT_COMMAND_TIMEOUT);
            run_shell_command(cmd, timeout, cancel).await
        }
        "write_file" => {
            if mode == AgentMode::Plan {
                return "error: write_file not allowed in Plan mode".to_owned();
            }
            let path = call
                .arguments
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if path.is_empty() {
                return "error: missing path".to_owned();
            }
            let content = call
                .arguments
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            match std::fs::write(path, content) {
                Ok(_) => "written".to_owned(),
                Err(e) => format!("error: {e}"),
            }
        }
        "web_search" => {
            let query = call
                .arguments
                .get("query")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if query.is_empty() {
                return "error: missing query".to_owned();
            }
            let max = call
                .arguments
                .get("max_results")
                .and_then(|v| v.as_u64())
                .unwrap_or(5) as usize;
            crate::search::web_search(query, max).await
        }
        "fetch_url" => {
            let url = call
                .arguments
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if url.is_empty() {
                return "error: missing url".to_owned();
            }
            crate::search::fetch_url(url).await
        }
        _ => format!("unknown tool: {}", call.name),
    }
}

fn resolve_delegate_model(target: &str, ctx: &DelegateContext) -> Result<ModelSelection, String> {
    let t = target.trim();
    if t.is_empty() {
        return Err("error: missing delegate model".to_owned());
    }
    // direct cloud slug
    if let Some(spec) = find_model(t) {
        return Ok(ModelSelection::from_spec(spec));
    }
    // direct local slugs
    if let Some(sel) = ModelSelection::local_from_slug(t) {
        return Ok(sel);
    }
    // aliases
    let lower = t.to_ascii_lowercase();
    if lower == "ollama" {
        let m = ctx.ollama_model.trim();
        if m.is_empty() {
            return Err(
                "error: no default Ollama model configured (set it in Settings → Models & Keys)"
                    .to_owned(),
            );
        }
        return Ok(ModelSelection::ollama(m));
    }
    if lower == "local" || lower == "openai-compatible" || lower == "openai_compatible" {
        let m = ctx.local_model.trim();
        if m.is_empty() {
            return Err("error: no default local/OpenAI-compatible model configured (set it in Settings → Models & Keys)".to_owned());
        }
        return Ok(ModelSelection::openai_compatible(m));
    }
    // provider/name heuristics
    if lower.starts_with("ollama:") || lower.starts_with("ollama ") {
        let m = t
            .split_once(|c: char| c == ':' || c.is_whitespace())
            .map(|x| x.1)
            .unwrap_or("")
            .trim();
        if m.is_empty() {
            return Err("error: missing Ollama model name".to_owned());
        }
        return Ok(ModelSelection::ollama(m));
    }
    if lower.starts_with("local:") || lower.starts_with("local ") {
        let m = t
            .split_once(|c: char| c == ':' || c.is_whitespace())
            .map(|x| x.1)
            .unwrap_or("")
            .trim();
        if m.is_empty() {
            return Err("error: missing local model name".to_owned());
        }
        return Ok(ModelSelection::openai_compatible(m));
    }
    // try fuzzy by display name or api id among cloud models
    for spec in relay_core::models() {
        if spec.name.eq_ignore_ascii_case(t) || spec.api_id.eq_ignore_ascii_case(t) {
            return Ok(ModelSelection::from_spec(spec));
        }
    }
    // fallback: treat as local openai-compatible model id
    Ok(ModelSelection::openai_compatible(t))
}

async fn run_delegate(
    client: &ProviderClient,
    call: &ToolCall,
    ctx: &DelegateContext,
    cancel: &CancellationToken,
) -> String {
    let model_name = call
        .arguments
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_owned();
    let prompt = call
        .arguments
        .get("prompt")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_owned();
    if prompt.is_empty() {
        return "error: missing delegate prompt".to_owned();
    }
    let model = match resolve_delegate_model(&model_name, ctx) {
        Ok(m) => m,
        Err(e) => return e,
    };
    if model.provider.requires_api_key() && crate::keys::resolve(model.provider).is_none() {
        return format!(
            "error: no API key configured for {} (required for model '{}')",
            model.provider.label(),
            model.api_id
        );
    }

    let mut req = ChatRequest::new(model.clone(), vec![RequestMessage {
        role: Role::User,
        text: prompt,
        images: Vec::new(),
        tool_calls: Vec::new(),
        tool_call_id: None,
    }])
    .with_reasoning(model.default_effort)
    .with_system_prompt(Some(
        "You are a delegated subagent. Complete the requested subtask accurately and concisely. Return your result directly."
            .to_owned(),
    ));
    if model.provider.is_local() {
        let endpoint = match model.provider {
            Provider::Ollama => ctx.ollama_base_url.clone(),
            _ => ctx.local_base_url.clone(),
        };
        req = req.with_endpoint(endpoint);
    }
    if let Some(key) = crate::keys::resolve(model.provider) {
        req = req.with_api_key(key);
    }

    let (tx, rx) = unbounded::<StreamEvent>();
    let client2 = client.clone();
    let tok = cancel.clone();
    let jh = tokio::spawn(async move { client2.stream(&mut req.clone(), &tx, &tok).await });
    let mut out = String::new();
    while let Ok(ev) = rx.recv().await {
        if let StreamEvent::Text(t) = ev {
            out.push_str(&t);
        }
    }
    match jh
        .await
        .unwrap_or(Err(relay_providers::ProviderError::Cancelled))
    {
        Ok(_) => {
            let trimmed = out.trim().to_owned();
            if trimmed.is_empty() {
                "(delegated model returned an empty response)".to_owned()
            } else {
                format!(
                    "Delegated to {} ({}):\n\n{}",
                    model.name, model.slug, trimmed
                )
            }
        }
        Err(e) => format!("error: delegation to {} failed: {e}", model.slug),
    }
}

async fn run_tool(
    client: &ProviderClient,
    call: &ToolCall,
    mode: AgentMode,
    delegate_ctx: &DelegateContext,
    cancel: &CancellationToken,
) -> String {
    truncate_output(
        &run_tool_inner(client, call, mode, delegate_ctx, cancel).await,
        MAX_TOOL_OUTPUT_BYTES,
    )
}

async fn run_tool_inner(
    client: &ProviderClient,
    call: &ToolCall,
    mode: AgentMode,
    delegate_ctx: &DelegateContext,
    cancel: &CancellationToken,
) -> String {
    if call.name.starts_with("mcp__") {
        if let Some(out) = crate::mcp::global_call(&call.name, call.arguments.clone()) {
            return out;
        }
        return "error: MCP registry unavailable".to_owned();
    }
    if call.name == "delegate" {
        if mode == AgentMode::Plan {
            // allowed in plan per tool spec; treat as read-only external query
        }
        return run_delegate(client, call, delegate_ctx, cancel).await;
    }
    run_local_tool(call, mode, cancel).await
}

pub fn start(
    handle: &Handle,
    request: ChatRequest,
    mode: AgentMode,
    approval: ToolApproval,
    delegate_ctx: DelegateContext,
) -> Result<StartedStream, String> {
    tracing::debug!(
        mode = ?mode,
        tools = request.tools.len(),
        "starting agent stream"
    );
    let client = ProviderClient::new().map_err(|e| e.to_string())?;
    let (events_tx, events_rx) = unbounded::<StreamEvent>();
    let (error_tx, error_rx) = unbounded::<String>();
    let (approval_tx, approval_rx) = unbounded::<ApprovalRequest>();
    let cancel = CancellationToken::new();
    let token = cancel.clone();

    handle.spawn(async move {
        let mut request = request;
        let max_iters = 8;
        for _ in 0..max_iters {
            let (prov_tx, prov_rx) = unbounded::<StreamEvent>();
            let client2 = client.clone();
            let req = request.clone();
            let tok = token.clone();
            let jh =
                tokio::spawn(async move { client2.stream(&mut req.clone(), &prov_tx, &tok).await });

            let mut tool_calls: Vec<ToolCall> = Vec::new();
            let mut pending_tool_events: Vec<ToolCall> = Vec::new();
            let mut assistant_text = String::new();
            while let Ok(ev) = prov_rx.recv().await {
                match &ev {
                    StreamEvent::ToolCall(c) => {
                        pending_tool_events.push(c.clone());
                    }
                    StreamEvent::Text(t) => {
                        assistant_text.push_str(t);
                        let _ = events_tx.send(ev).await;
                    }
                    _ => {
                        let _ = events_tx.send(ev).await;
                    }
                }
            }
            // Filter and dedupe tool calls.
            let mut seen = std::collections::HashSet::new();
            for c in pending_tool_events {
                if c.name.trim().is_empty() {
                    continue;
                }
                let key = if c.id.is_empty() {
                    format!("{}:{:?}", c.name, c.arguments)
                } else {
                    c.id.clone()
                };
                if seen.insert(key) {
                    tool_calls.push(c);
                }
            }
            // Enforce mode: drop disallowed tools in Plan.
            if mode == AgentMode::Plan {
                tool_calls.retain(|c| {
                    matches!(
                        c.name.as_str(),
                        "read_file" | "list_dir" | "delegate" | "web_search" | "fetch_url"
                    ) || c.name.starts_with("mcp__")
                });
            }
            for c in &tool_calls {
                tracing::debug!(tool = %c.name, "agent requested a tool");
                let _ = events_tx.send(StreamEvent::ToolCall(c.clone())).await;
            }
            let stream_result = jh
                .await
                .unwrap_or(Err(relay_providers::ProviderError::Cancelled));
            match stream_result {
                Ok(Some(id)) => {
                    request.previous_interaction_id = Some(id);
                }
                Ok(None) => {}
                Err(e) => {
                    let _ = events_tx.close();
                    let _ = error_tx.send(e.to_string()).await;
                    return;
                }
            }
            if tool_calls.is_empty() {
                break;
            }
            // Append assistant turn with tool calls.
            request.messages.push(RequestMessage {
                role: Role::Assistant,
                text: assistant_text.clone(),
                images: Vec::new(),
                tool_calls: tool_calls.clone(),
                tool_call_id: None,
            });
            // Execute tools (with approval in Build mode).
            for call in &tool_calls {
                let mut allowed = should_auto_approve(mode, approval, &call.name, &call.arguments);
                if !allowed {
                    let (tx, rx) = oneshot::channel();
                    let _ = approval_tx
                        .send(ApprovalRequest {
                            call: call.clone(),
                            respond: tx,
                        })
                        .await;
                    // If UI doesn't respond, default deny.
                    allowed = rx.await.unwrap_or(false);
                }
                let output = if allowed {
                    let o = run_tool(&client, call, mode, &delegate_ctx, &token).await;
                    tracing::debug!(
                        tool = %call.name,
                        preview = %o.chars().take(120).collect::<String>(),
                        "agent tool finished"
                    );
                    o
                } else {
                    "error: denied by user".to_owned()
                };
                let _ = events_tx
                    .send(StreamEvent::ToolResult {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        output: output.clone(),
                    })
                    .await;
                request.messages.push(RequestMessage {
                    role: Role::Tool,
                    text: output,
                    images: Vec::new(),
                    tool_calls: Vec::new(),
                    tool_call_id: Some(call.id.clone()),
                });
            }
        }
        drop(events_tx);
    });

    Ok(StartedStream {
        events: events_rx,
        error: error_rx,
        approvals: approval_rx,
        cancel,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn call(name: &str, args: serde_json::Value) -> ToolCall {
        ToolCall {
            id: "1".into(),
            name: name.into(),
            arguments: args,
        }
    }

    #[test]
    fn truncate_short_passthrough() {
        assert_eq!(truncate_output("hello", 100), "hello");
    }

    #[test]
    fn truncate_keeps_head_and_tail() {
        let s = format!("{}{}{}", "a".repeat(100), "m".repeat(1000), "z".repeat(100));
        let t = truncate_output(&s, 200);
        assert!(t.starts_with(&"a".repeat(100)));
        assert!(t.ends_with(&"z".repeat(100)));
        assert!(t.contains("[... truncated 1000 bytes ...]"));
        assert!(t.len() < 300);
    }

    #[test]
    fn truncate_multibyte_boundary() {
        let s = "é".repeat(500); // 1000 bytes, 2 bytes per char
        for max in [1, 3, 11, 101, 200] {
            let t = truncate_output(&s, max);
            assert!(t.contains("truncated"));
        }
        let s = "日本語".repeat(100);
        let _ = truncate_output(&s, 50);
    }

    #[tokio::test]
    async fn read_file_ranges() {
        let dir = std::env::temp_dir().join(format!("relay-rf-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("f.txt");
        std::fs::write(&p, "l1\nl2\nl3\nl4\nl5\n").unwrap();
        let path = p.to_str().unwrap();
        let tok = CancellationToken::new();
        let full = run_local_tool(
            &call("read_file", serde_json::json!({"path": path})),
            AgentMode::Plan,
            &tok,
        )
        .await;
        assert_eq!(full, "l1\nl2\nl3\nl4\nl5\n");
        let r = run_local_tool(
            &call(
                "read_file",
                serde_json::json!({"path": path, "offset": 2, "limit": 2}),
            ),
            AgentMode::Plan,
            &tok,
        )
        .await;
        assert_eq!(r, "[lines 2-3 of 5]\nl2\nl3\n");
        let r = run_local_tool(
            &call("read_file", serde_json::json!({"path": path, "offset": 4})),
            AgentMode::Plan,
            &tok,
        )
        .await;
        assert_eq!(r, "[lines 4-5 of 5]\nl4\nl5\n");
        let r = run_local_tool(
            &call("read_file", serde_json::json!({"path": path, "offset": 99})),
            AgentMode::Plan,
            &tok,
        )
        .await;
        assert!(r.contains("no lines in range") && r.contains("5 lines"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_mode_blocks_run_command() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let r = rt.block_on(run_local_tool(
            &call("run_command", serde_json::json!({"command": "echo hi"})),
            AgentMode::Plan,
            &CancellationToken::new(),
        ));
        assert!(r.starts_with("error:"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_command_ok() {
        let r = run_shell_command(
            "echo hi",
            Duration::from_secs(10),
            &CancellationToken::new(),
        )
        .await;
        assert!(r.contains("stdout:\nhi"), "{r}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_command_times_out() {
        let start = std::time::Instant::now();
        let r = run_local_tool(
            &call(
                "run_command",
                serde_json::json!({"command": "echo before; sleep 5", "timeout_secs": 1}),
            ),
            AgentMode::Build,
            &CancellationToken::new(),
        )
        .await;
        assert!(r.contains("timed out after 1s"), "{r}");
        assert!(r.contains("before"), "{r}");
        assert!(start.elapsed() < Duration::from_secs(4));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_command_cancelled() {
        let tok = CancellationToken::new();
        let t2 = tok.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            t2.cancel();
        });
        let start = std::time::Instant::now();
        let r = run_shell_command("sleep 5", Duration::from_secs(60), &tok).await;
        assert!(r.contains("command cancelled"), "{r}");
        assert!(start.elapsed() < Duration::from_secs(4));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_command_output_capped() {
        let r = run_shell_command(
            "head -c 5000000 /dev/zero | tr '\\0' 'x'",
            Duration::from_secs(30),
            &CancellationToken::new(),
        )
        .await;
        assert!(r.contains("truncated"), "{}", &r[..200.min(r.len())]);
        assert!(r.len() < COMMAND_STREAM_CAP * 2 + 1024);
        assert!(truncate_output(&r, MAX_TOOL_OUTPUT_BYTES).len() < MAX_TOOL_OUTPUT_BYTES + 100);
    }
}
