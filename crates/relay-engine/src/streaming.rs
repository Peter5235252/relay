//! Bridges Tokio-based provider streams into the GPUI event loop.
//!
//! The provider client is async and requires Tokio. GPUI runs its own executor
//! on the UI thread, so Relay keeps a Tokio runtime for network work and hands
//! events back over a `smol` channel. That channel is executor-agnostic and is
//! what the GPUI task awaits.

use relay_core::{
    AgentMode, ModelSelection, Provider, RequestMessage, Role, ToolApproval, ToolCall, Workspace,
    find_model, is_memory_tool, memory_tool_specs, should_auto_approve,
};
use relay_providers::{ChatRequest, ProviderClient, StreamEvent};
use smol::channel::{Receiver, unbounded};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::runtime::Handle;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

/// Approval request sent to the UI for a tool call.
pub struct ApprovalRequest {
    pub call: ToolCall,
    /// Unified diff (or error message) for `edit_file` / `write_file`, so the
    /// user sees what will change before approving.
    pub preview: Option<String>,
    /// Who is asking when it is not the top-level agent, e.g.
    /// `Sub-agent · <model name>` for a `delegate` sub-agent. `None` for the
    /// agent the user is talking to.
    pub agent: Option<String>,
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
async fn run_shell_command(
    cmd: &str,
    timeout: Duration,
    cancel: &CancellationToken,
    workspace: Option<&Workspace>,
) -> String {
    let mut command =
        tokio::process::Command::from(relay_core::shell_command(&relay_core::default_shell(), cmd));
    if let Some(ws) = workspace {
        command.current_dir(ws.root());
    }
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    crate::proc_tree::configure(&mut command);
    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => return format!("error: {e}"),
    };
    // Kills the whole process tree if this future is dropped mid-run.
    let mut tree = crate::proc_tree::TreeGuard::new(&child);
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
    if matches!(end, End::Done(_)) {
        tree.disarm();
    } else {
        // Timeout or cancel: terminate the shell and all of its descendants.
        tree.terminate(&mut child).await;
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

async fn run_local_tool(
    call: &ToolCall,
    mode: AgentMode,
    cancel: &CancellationToken,
    workspace: Option<&Workspace>,
) -> String {
    // Strict Plan mode: read-only for local fs/commands.
    if mode == AgentMode::Plan
        && !matches!(
            call.name.as_str(),
            "read_file" | "list_dir" | "grep" | "glob" | "web_search" | "fetch_url"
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
            let resolved = crate::fs_tools::resolve_in(workspace, path);
            let path = resolved.to_string_lossy();
            let path = path.as_ref();
            if let Err(e) = crate::fs_tools::check_symlink_escape(path) {
                return e;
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
            let resolved = crate::fs_tools::resolve_in(workspace, path);
            let path = resolved.to_string_lossy();
            let path = path.as_ref();
            if let Err(e) = crate::fs_tools::check_symlink_escape(path) {
                return e;
            }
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
            run_shell_command(cmd, timeout, cancel, workspace).await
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
            let target = crate::fs_tools::resolve_in(workspace, path);
            if let Err(e) = crate::fs_tools::check_symlink_escape(&target.to_string_lossy()) {
                return e;
            }
            match std::fs::write(&target, content) {
                Ok(_) => "written".to_owned(),
                Err(e) => format!("error: {e}"),
            }
        }
        "edit_file" => {
            if mode == AgentMode::Plan {
                return "error: edit_file not allowed in Plan mode".to_owned();
            }
            crate::fs_tools::run_edit_file_in(&call.arguments, workspace)
        }
        "grep" | "glob" => {
            let args = call.arguments.clone();
            let is_grep = call.name == "grep";
            let token = cancel.clone();
            let ws = workspace.cloned();
            tokio::task::spawn_blocking(move || {
                if is_grep {
                    crate::fs_tools::run_grep_in(&args, &token, ws.as_ref())
                } else {
                    crate::fs_tools::run_glob_in(&args, &token, ws.as_ref())
                }
            })
            .await
            .unwrap_or_else(|e| format!("error: search failed: {e}"))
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

/// Most tool calls listed in a sub-agent's activity log.
const MAX_DELEGATE_LOG_LINES: usize = 30;
/// Longest one-line summary of a sub-agent tool call.
const MAX_CALL_SUMMARY_CHARS: usize = 100;

/// A boxed `Send` future; also what breaks the async recursion
/// `run_agent_loop` -> `run_tool` -> `run_delegate` -> `run_agent_loop`.
type BoxedString<'a> = Pin<Box<dyn Future<Output = String> + Send + 'a>>;

/// One-line summary of a tool call for the activity log, e.g. `read_file src/x.rs`.
fn summarize_call(call: &ToolCall) -> String {
    let arg = |key: &str| call.arguments.get(key).and_then(|v| v.as_str());
    let key = match call.name.as_str() {
        "run_command" => "command",
        "grep" | "glob" => "pattern",
        "web_search" | "memory_search" => "query",
        "memory_save" => "content",
        "memory_update" | "memory_forget" => "id",
        "fetch_url" => "url",
        "read_file" | "list_dir" | "write_file" | "edit_file" => "path",
        _ => "",
    };
    let detail = match arg(key) {
        Some(value) => value.to_owned(),
        None => match &call.arguments {
            serde_json::Value::Null => String::new(),
            serde_json::Value::Object(map) if map.is_empty() => String::new(),
            other => other.to_string(),
        },
    };
    let detail = detail.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut line = call.name.clone();
    if !detail.is_empty() {
        line.push(' ');
        if detail.chars().count() > MAX_CALL_SUMMARY_CHARS {
            line.extend(detail.chars().take(MAX_CALL_SUMMARY_CHARS));
            line.push_str("...");
        } else {
            line.push_str(&detail);
        }
    }
    line
}

/// What a sub-agent did, folded from its event stream.
#[derive(Default)]
struct SubAgentReport {
    /// Announced calls by id, until their result arrives.
    announced: Vec<(String, String)>,
    /// One log line per finished call.
    log: Vec<String>,
    /// Text of the last model turn that did not end in tool calls.
    text: String,
    /// Notices from the loop (iteration limit).
    notes: Vec<String>,
}

impl SubAgentReport {
    fn push(&mut self, event: StreamEvent) {
        match event {
            StreamEvent::Text(t) => self.text.push_str(&t),
            StreamEvent::ToolCall(c) => {
                // Text before a tool call was narration, not the report.
                self.text.clear();
                self.announced.push((c.id.clone(), summarize_call(&c)));
            }
            StreamEvent::ToolResult { id, name, output } => {
                let summary = self
                    .announced
                    .iter()
                    .position(|(call_id, _)| *call_id == id)
                    .map(|i| self.announced.remove(i).1)
                    .unwrap_or(name);
                let status = if output == DENIED_OUTPUT {
                    " (denied)".to_owned()
                } else if output == PLAN_UNAVAILABLE_OUTPUT {
                    " (not available in Plan mode)".to_owned()
                } else if output == CANCELLED_OUTPUT {
                    " (cancelled)".to_owned()
                } else if let Some(error) = output.strip_prefix("error:") {
                    let first = error.trim().lines().next().unwrap_or("");
                    let first: String = first.chars().take(80).collect();
                    format!(" (error: {first})")
                } else {
                    String::new()
                };
                self.log.push(format!("{summary}{status}"));
            }
            StreamEvent::Notice(n) => {
                if n.contains("max_agent_iterations") {
                    self.notes.push(
                        "stopped at the iteration limit; the report may be incomplete".to_owned(),
                    );
                }
            }
            StreamEvent::Thinking(_)
            | StreamEvent::Usage(_)
            | StreamEvent::MemoryChanged { .. }
            | StreamEvent::Compacted { .. }
            | StreamEvent::Done { .. } => {}
        }
    }

    fn render(&self, model: &ModelSelection) -> String {
        let calls = self.log.len();
        let mut lines: Vec<String> = self
            .log
            .iter()
            .take(MAX_DELEGATE_LOG_LINES)
            .map(|l| format!("- {l}"))
            .collect();
        if calls > MAX_DELEGATE_LOG_LINES {
            lines.push(format!("- ...and {} more", calls - MAX_DELEGATE_LOG_LINES));
        }
        lines.extend(self.notes.iter().map(|n| format!("- ({n})")));
        let ran = match calls {
            0 => "it ran no tool calls".to_owned(),
            1 => "it ran 1 tool call".to_owned(),
            n => format!("it ran {n} tool calls"),
        };
        let mut out = format!(
            "Delegated to {} ({}); {ran}{}\n",
            model.name,
            model.slug,
            if lines.is_empty() { "." } else { ":" }
        );
        for line in &lines {
            out.push_str(line);
            out.push('\n');
        }
        out.push_str("Result:\n");
        let text = self.text.trim();
        if text.is_empty() {
            out.push_str("(the sub-agent returned an empty report)");
        } else {
            out.push_str(text);
        }
        out
    }
}

/// Tool output for a call the Plan mode does not offer (sub-agents only).
const PLAN_UNAVAILABLE_OUTPUT: &str = "error: not available in Plan mode";

/// Whether Plan (read-only) mode runs this tool.
fn plan_allows(name: &str) -> bool {
    matches!(
        name,
        "read_file" | "list_dir" | "grep" | "glob" | "delegate" | "web_search" | "fetch_url"
    ) || name.starts_with("mcp__")
        // Memory lives in Relay's own database, not the user's files.
        || is_memory_tool(name)
}

/// Tool output for a call the user denied.
const DENIED_OUTPUT: &str = "error: denied by user";
/// Tool output for a call cut short by cancellation.
const CANCELLED_OUTPUT: &str = "error: cancelled";

/// Run a `delegate` call: a sub-agent on another model with its own agent
/// loop. It gets the parent's mode, approval policy, workspace, cancellation
/// token and iteration limit, and the parent's tools except `delegate` (no
/// nesting). Its approvals go to the user through `approval_tx`, labeled with
/// the sub-agent; its events are folded into an activity log instead of the
/// parent's transcript.
fn run_delegate<'a, P: TurnProvider>(
    provider: &'a P,
    call: &'a ToolCall,
    parent: &'a AgentOptions,
    approval_tx: &'a smol::channel::Sender<ApprovalRequest>,
    cancel: &'a CancellationToken,
) -> BoxedString<'a> {
    Box::pin(async move {
        let ctx = &parent.delegate_ctx;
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
        if model.provider.requires_api_key() && provider.api_key(model.provider).is_none() {
            return format!(
                "error: no API key configured for {} (required for model '{}')",
                model.provider.label(),
                model.api_id
            );
        }

        let tools = crate::agent::subagent_tools(parent.mode);
        let system = crate::agent::delegate_system_prompt(
            &model,
            parent.mode,
            parent.approval,
            parent.workspace.as_ref(),
            &tools,
            parent
                .workspace
                .as_ref()
                .and_then(|ws| crate::project::load_project_instructions(ws.root()))
                .map(|loaded| loaded.text),
            crate::agent::HostInfo::detect(),
        );
        let mut req = ChatRequest::new(
            model.clone(),
            vec![RequestMessage {
                role: Role::User,
                text: prompt,
                images: Vec::new(),
                tool_calls: Vec::new(),
                tool_call_id: None,
            }],
        )
        .with_reasoning(model.default_effort)
        .with_tools(tools)
        .with_system_prompt(Some(system));
        if model.provider.is_local() {
            let endpoint = match model.provider {
                Provider::Ollama => ctx.ollama_base_url.clone(),
                _ => ctx.local_base_url.clone(),
            };
            req = req.with_endpoint(endpoint);
        }
        if let Some(key) = provider.api_key(model.provider) {
            req = req.with_api_key(key);
        }

        let (events_tx, events_rx) = unbounded::<StreamEvent>();
        let (error_tx, error_rx) = unbounded::<String>();
        // A sub-agent compacts in memory with the parent's trigger; the
        // parent's stored-message bookkeeping does not apply to it.
        let mut sub_options = parent.clone();
        sub_options.compaction = parent.compaction.trigger_only();
        run_agent_loop(
            provider.clone(),
            req,
            sub_options,
            events_tx,
            error_tx,
            approval_tx.clone(),
            cancel.clone(),
            Some(format!("Sub-agent \u{b7} {}", model.name)),
        )
        .await;
        if cancel.is_cancelled() {
            return CANCELLED_OUTPUT.to_owned();
        }
        let mut report = SubAgentReport::default();
        while let Ok(ev) = events_rx.try_recv() {
            report.push(ev);
        }
        match error_rx.try_recv() {
            Ok(e) => format!(
                "error: delegation to {} failed: {e}\n{}",
                model.slug,
                report.render(&model)
            ),
            Err(_) => report.render(&model),
        }
    })
}

async fn run_tool<P: TurnProvider>(
    provider: &P,
    call: &ToolCall,
    options: &AgentOptions,
    approval_tx: &smol::channel::Sender<ApprovalRequest>,
    events: &smol::channel::Sender<StreamEvent>,
    cancel: &CancellationToken,
) -> String {
    truncate_output(
        &run_tool_inner(provider, call, options, approval_tx, events, cancel).await,
        MAX_TOOL_OUTPUT_BYTES,
    )
}

async fn run_tool_inner<P: TurnProvider>(
    provider: &P,
    call: &ToolCall,
    options: &AgentOptions,
    approval_tx: &smol::channel::Sender<ApprovalRequest>,
    events: &smol::channel::Sender<StreamEvent>,
    cancel: &CancellationToken,
) -> String {
    if is_memory_tool(&call.name) {
        return run_memory_call(call, options, events).await;
    }
    if call.name.starts_with("mcp__") {
        if let Some(out) = crate::mcp::global_call(&call.name, call.arguments.clone()) {
            return out;
        }
        return "error: MCP registry unavailable".to_owned();
    }
    if call.name == "delegate" {
        return run_delegate(provider, call, options, approval_tx, cancel).await;
    }
    run_local_tool(call, options.mode, cancel, options.workspace.as_ref()).await
}

/// Run a memory tool call and report any change on `events`.
async fn run_memory_call(
    call: &ToolCall,
    options: &AgentOptions,
    events: &smol::channel::Sender<StreamEvent>,
) -> String {
    let Some(store) = &options.memory else {
        return "error: memory is not available in this session".to_owned();
    };
    match crate::memory::run_memory_tool(
        store,
        options.workspace.as_ref(),
        &call.name,
        &call.arguments,
    ) {
        Ok(done) => {
            if let Some(change) = done.change {
                let _ = events
                    .send(StreamEvent::MemoryChanged {
                        action: change.action,
                        id: change.id,
                        summary: change.summary,
                        undo: change.undo,
                    })
                    .await;
            }
            done.output
        }
        Err(message) => format!("error: {message}"),
    }
}

/// Everything the agent loop needs besides the request itself.
#[derive(Clone, Debug)]
pub struct AgentOptions {
    pub mode: AgentMode,
    pub approval: ToolApproval,
    pub delegate_ctx: DelegateContext,
    /// Maximum model turns per request. Clamped to the settings range.
    pub max_iterations: u32,
    /// Workspace root: relative tool paths resolve against it, commands run
    /// in it, and paths outside it are never auto-approved (except under
    /// `ToolApproval::All`). `None` keeps the process working directory.
    pub workspace: Option<Workspace>,
    /// The memory store. When set, the memory tools are offered and run
    /// against it (global memories plus those of `workspace`); `None` offers
    /// no memory tools.
    pub memory: Option<relay_store::Store>,
    /// Context compaction: the user's trigger and where to record summaries.
    /// Every agent (including sub-agents) compacts before a model call that
    /// would exceed the trigger or the model's hard ceiling.
    pub compaction: crate::compaction::CompactionOptions,
}

impl AgentOptions {
    pub fn from_settings(settings: &relay_core::AppSettings) -> Self {
        Self {
            mode: settings.agent_mode,
            approval: settings.tool_approval,
            delegate_ctx: DelegateContext::from_settings(settings),
            max_iterations: settings.max_agent_iterations,
            workspace: None,
            memory: None,
            compaction: crate::compaction::CompactionOptions::from_settings(settings),
        }
    }

    /// Set the compaction trigger and the request's history bookkeeping.
    pub fn with_compaction(mut self, compaction: crate::compaction::CompactionOptions) -> Self {
        self.compaction = compaction;
        self
    }

    /// Let the agent save, update and forget memories in `store`.
    pub fn with_memory(mut self, store: Option<relay_store::Store>) -> Self {
        self.memory = store;
        self
    }

    /// Use `workspace` as the root for tool paths and commands.
    pub fn with_workspace(mut self, workspace: Option<Workspace>) -> Self {
        self.workspace = workspace;
        self
    }
}

/// A boxed future returned by [`TurnProvider::stream_turn`].
pub type TurnFuture<'a> = Pin<
    Box<dyn Future<Output = Result<Option<String>, relay_providers::ProviderError>> + Send + 'a>,
>;

/// Streams one model turn. This is the seam between the agent loop and the
/// network: [`ProviderClient`] is the real implementation, tests script one.
pub trait TurnProvider: Clone + Send + Sync + 'static {
    fn stream_turn<'a>(
        &'a self,
        request: &'a mut ChatRequest,
        events: &'a smol::channel::Sender<StreamEvent>,
        cancel: &'a CancellationToken,
    ) -> TurnFuture<'a>;

    /// The API key for `provider`, used when a `delegate` sub-agent starts on
    /// another model. Defaults to the keyring/environment lookup.
    fn api_key(&self, provider: Provider) -> Option<String> {
        crate::keys::resolve(provider)
    }
}

impl TurnProvider for ProviderClient {
    fn stream_turn<'a>(
        &'a self,
        request: &'a mut ChatRequest,
        events: &'a smol::channel::Sender<StreamEvent>,
        cancel: &'a CancellationToken,
    ) -> TurnFuture<'a> {
        Box::pin(self.stream(request, events, cancel))
    }
}

pub fn start(
    handle: &Handle,
    request: ChatRequest,
    options: AgentOptions,
) -> Result<StartedStream, String> {
    let client = ProviderClient::new().map_err(|e| e.to_string())?;
    Ok(spawn_agent(handle, client, request, options))
}

/// Spawn the agent loop on `handle`. `provider` streams model turns, for the
/// agent and for any `delegate` sub-agent.
fn spawn_agent<P: TurnProvider>(
    handle: &Handle,
    provider: P,
    request: ChatRequest,
    options: AgentOptions,
) -> StartedStream {
    tracing::debug!(
        mode = ?options.mode,
        tools = request.tools.len(),
        max_iterations = options.max_iterations,
        "starting agent stream"
    );
    let (events_tx, events_rx) = unbounded::<StreamEvent>();
    let (error_tx, error_rx) = unbounded::<String>();
    let (approval_tx, approval_rx) = unbounded::<ApprovalRequest>();
    let cancel = CancellationToken::new();
    let token = cancel.clone();

    handle.spawn(async move {
        run_agent_loop(
            provider,
            request,
            options,
            events_tx,
            error_tx,
            approval_tx,
            token,
            None,
        )
        .await;
    });

    StartedStream {
        events: events_rx,
        error: error_rx,
        approvals: approval_rx,
        cancel,
    }
}

/// The agent loop. `sub_agent` is `None` for the agent the user talks to and
/// the approval label (`Sub-agent · <model>`) for a `delegate` sub-agent,
/// which may not delegate again.
#[allow(clippy::too_many_arguments)]
async fn run_agent_loop<P: TurnProvider>(
    provider: P,
    mut request: ChatRequest,
    options: AgentOptions,
    events_tx: smol::channel::Sender<StreamEvent>,
    error_tx: smol::channel::Sender<String>,
    approval_tx: smol::channel::Sender<ApprovalRequest>,
    token: CancellationToken,
    sub_agent: Option<String>,
) {
    let mode = options.mode;
    let approval = options.approval;
    let workspace = options.workspace.clone();
    let max_iters = options.max_iterations.clamp(
        relay_core::MIN_AGENT_ITERATIONS,
        relay_core::MAX_AGENT_ITERATIONS,
    );
    // Memory tools are offered only to the agent the user talks to, and only
    // when there is a store to run them against.
    if options.memory.is_some() && sub_agent.is_none() {
        for spec in memory_tool_specs() {
            if !request.tools.iter().any(|tool| tool.name == spec.name) {
                request.tools.push(spec);
            }
        }
    }
    let mut compaction_state =
        crate::compaction::CompactionState::from_options(&options.compaction);
    for iteration in 1..=max_iters {
        if token.is_cancelled() {
            return;
        }
        // Compact before the call if the prompt has grown past the trigger
        // (or would pass the model's hard ceiling).
        if let Err(failure) = crate::compaction::ensure_room(
            &provider,
            &mut request,
            &mut compaction_state,
            &options.compaction,
            &events_tx,
            &token,
        )
        .await
        {
            if let crate::compaction::Failure::Error(message) = failure
                && !token.is_cancelled()
            {
                let _ = events_tx.close();
                let _ = error_tx.send(message).await;
            }
            return;
        }
        let (prov_tx, prov_rx) = unbounded::<StreamEvent>();
        let provider2 = provider.clone();
        let req = request.clone();
        let tok = token.clone();
        let jh = tokio::spawn(async move {
            let mut req = req;
            provider2.stream_turn(&mut req, &prov_tx, &tok).await
        });

        let mut tool_calls: Vec<ToolCall> = Vec::new();
        let mut pending_tool_events: Vec<ToolCall> = Vec::new();
        let mut assistant_text = String::new();
        let mut call_usage = relay_core::Usage::default();
        while let Ok(ev) = prov_rx.recv().await {
            match &ev {
                StreamEvent::Usage(usage) => {
                    call_usage.merge_max(*usage);
                    let _ = events_tx.send(ev).await;
                }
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
        // Enforce mode: drop disallowed tools in Plan. A sub-agent's calls are
        // kept and rejected at execution instead, so its log shows them.
        if mode == AgentMode::Plan && sub_agent.is_none() {
            tool_calls.retain(|c| plan_allows(&c.name));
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
        if tool_calls.is_empty() || token.is_cancelled() {
            return;
        }
        // Iteration limit. On the last allowed turn the model asked for tools
        // whose results it would never get to see (there is no next turn).
        // Running them would only have side effects nobody reads and leave an
        // assistant tool-use turn without results in the transcript, so they
        // are neither announced nor executed; the user gets a notice instead.
        if iteration == max_iters {
            tracing::debug!(max_iters, "agent iteration limit reached");
            let _ = events_tx
                .send(StreamEvent::Notice(format!(
                    "Agent stopped after {max_iters} model turns (the `max_agent_iterations` \
                     limit); it still wanted to call tools ({}), which were not run. Raise \
                     the limit with `relay config set max_agent_iterations 50` (1-200).",
                    tool_calls
                        .iter()
                        .map(|c| c.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )))
                .await;
            return;
        }
        for c in &tool_calls {
            tracing::debug!(tool = %c.name, "agent requested a tool");
            let _ = events_tx.send(StreamEvent::ToolCall(c.clone())).await;
        }
        // Append assistant turn with tool calls.
        request.messages.push(RequestMessage {
            role: Role::Assistant,
            text: assistant_text.clone(),
            images: Vec::new(),
            tool_calls: tool_calls.clone(),
            tool_call_id: None,
        });
        // What the provider just measured covers the prompt it was sent plus
        // this reply, which is everything in the request so far.
        if call_usage.input_tokens > 0 {
            compaction_state.measured = Some(relay_core::Measured {
                tokens: u64::from(call_usage.input_tokens) + u64::from(call_usage.output_tokens),
                covers: request.messages.len(),
            });
        }
        // Execute tools (with approval in Build mode).
        let mut cancelled = false;
        for call in &tool_calls {
            let output = if cancelled || token.is_cancelled() {
                cancelled = true;
                CANCELLED_OUTPUT.to_owned()
            } else if mode == AgentMode::Plan && !plan_allows(&call.name) {
                PLAN_UNAVAILABLE_OUTPUT.to_owned()
            } else if sub_agent.is_some() && is_memory_tool(&call.name) {
                "error: sub-agents cannot use memory tools".to_owned()
            } else if sub_agent.is_some() && call.name == "delegate" {
                // Depth 1: the tool is not offered to sub-agents either.
                "error: sub-agents cannot delegate; do the work with your own tools".to_owned()
            } else {
                let mut allowed = should_auto_approve(
                    mode,
                    approval,
                    &call.name,
                    &call.arguments,
                    workspace.as_ref(),
                );
                if !allowed {
                    let (tx, rx) = oneshot::channel();
                    let preview = crate::fs_tools::approval_preview(call, workspace.as_ref());
                    let _ = approval_tx
                        .send(ApprovalRequest {
                            call: call.clone(),
                            preview,
                            agent: sub_agent.clone(),
                            respond: tx,
                        })
                        .await;
                    // If UI doesn't respond, default deny; cancellation wins
                    // over a pending prompt.
                    tokio::select! {
                        answer = rx => allowed = answer.unwrap_or(false),
                        () = token.cancelled() => {
                            cancelled = true;
                            allowed = false;
                        }
                    }
                }
                if cancelled {
                    CANCELLED_OUTPUT.to_owned()
                } else if allowed {
                    let o =
                        run_tool(&provider, call, &options, &approval_tx, &events_tx, &token).await;
                    tracing::debug!(
                        tool = %call.name,
                        preview = %o.chars().take(120).collect::<String>(),
                        "agent tool finished"
                    );
                    o
                } else {
                    DENIED_OUTPUT.to_owned()
                }
            };
            // Every announced tool call gets a result (even when cancelled)
            // so the persisted transcript never holds an orphan tool-use.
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
        if cancelled {
            return;
        }
    }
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
            None,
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
            None,
        )
        .await;
        assert_eq!(r, "[lines 2-3 of 5]\nl2\nl3\n");
        let r = run_local_tool(
            &call("read_file", serde_json::json!({"path": path, "offset": 4})),
            AgentMode::Plan,
            &tok,
            None,
        )
        .await;
        assert_eq!(r, "[lines 4-5 of 5]\nl4\nl5\n");
        let r = run_local_tool(
            &call("read_file", serde_json::json!({"path": path, "offset": 99})),
            AgentMode::Plan,
            &tok,
            None,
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
            None,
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
            None,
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
            None,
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
        let r = run_shell_command("sleep 5", Duration::from_secs(60), &tok, None).await;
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
            None,
        )
        .await;
        assert!(r.contains("truncated"), "{}", &r[..200.min(r.len())]);
        assert!(r.len() < COMMAND_STREAM_CAP * 2 + 1024);
        assert!(truncate_output(&r, MAX_TOOL_OUTPUT_BYTES).len() < MAX_TOOL_OUTPUT_BYTES + 100);
    }

    #[cfg(unix)]
    fn pid_alive(pid: i32) -> bool {
        let Some(p) = rustix::process::Pid::from_raw(pid) else {
            return false;
        };
        if rustix::process::test_kill_process(p).is_err() {
            return false;
        }
        // A zombie awaiting a non-reaping init still answers kill(pid, 0).
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => {
                stat.rsplit(')')
                    .next()
                    .and_then(|r| r.split_whitespace().next())
                    != Some("Z")
            }
            Err(_) => true,
        }
    }

    #[cfg(unix)]
    async fn read_pid(path: &std::path::Path) -> i32 {
        for _ in 0..100 {
            if let Some(pid) = std::fs::read_to_string(path)
                .ok()
                .and_then(|s| s.trim().parse().ok())
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("pid file never written");
    }

    #[cfg(unix)]
    async fn assert_dead(pid: i32) {
        for _ in 0..40 {
            if !pid_alive(pid) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("process {pid} still alive");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_command_timeout_kills_grandchildren() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let cmd = format!("sh -c 'sleep 30 & echo $! > {}; wait'", pidfile.display());
        let start = std::time::Instant::now();
        let r = run_shell_command(
            &cmd,
            Duration::from_secs(1),
            &CancellationToken::new(),
            None,
        )
        .await;
        assert!(r.contains("timed out after 1s (killed)"), "{r}");
        assert!(
            start.elapsed() < Duration::from_secs(6),
            "{:?}",
            start.elapsed()
        );
        assert_dead(read_pid(&pidfile).await).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_command_cancel_kills_grandchildren() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let cmd = format!(
            "echo started; sh -c 'sleep 30 & echo $! > {}; wait'",
            pidfile.display()
        );
        let tok = CancellationToken::new();
        let t2 = tok.clone();
        let pf = pidfile.clone();
        tokio::spawn(async move {
            read_pid(&pf).await;
            t2.cancel();
        });
        let start = std::time::Instant::now();
        let r = run_shell_command(&cmd, Duration::from_secs(60), &tok, None).await;
        assert!(r.contains("command cancelled"), "{r}");
        assert!(r.contains("started"), "{r}");
        assert!(start.elapsed() < Duration::from_secs(6));
        assert_dead(read_pid(&pidfile).await).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_command_sigterm_ignorer_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        // Both the shell and its child ignore SIGTERM.
        let cmd = format!(
            "trap '' TERM; sh -c 'trap \"\" TERM; echo $$ > {}; while :; do sleep 1; done' & wait",
            pidfile.display()
        );
        let start = std::time::Instant::now();
        let r = run_shell_command(
            &cmd,
            Duration::from_secs(1),
            &CancellationToken::new(),
            None,
        )
        .await;
        assert!(r.contains("timed out after 1s (killed)"), "{r}");
        assert!(
            start.elapsed() < Duration::from_secs(6),
            "{:?}",
            start.elapsed()
        );
        assert_dead(read_pid(&pidfile).await).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_command_drop_kills_grandchildren() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let cmd = format!("sh -c 'sleep 30 & echo $! > {}; wait'", pidfile.display());
        let tok = CancellationToken::new();
        let fut = run_shell_command(&cmd, Duration::from_secs(60), &tok, None);
        let _ = tokio::time::timeout(Duration::from_millis(500), fut).await;
        assert_dead(read_pid(&pidfile).await).await;
    }

    // ---- agent loop tests with a scripted provider ----

    use std::collections::VecDeque;

    #[derive(Clone, Default)]
    struct Scripted {
        script: Arc<Mutex<VecDeque<Vec<StreamEvent>>>>,
        /// Used once the script runs out; text "done" when unset.
        fallback: Option<Vec<StreamEvent>>,
        requests: Arc<Mutex<Vec<ChatRequest>>>,
        /// Fail every summarization request (tool-free, summarizer prompt).
        fail_summaries: bool,
    }

    impl Scripted {
        fn new(turns: Vec<Vec<StreamEvent>>) -> Self {
            Self {
                script: Arc::new(Mutex::new(turns.into())),
                ..Self::default()
            }
        }

        fn always(events: Vec<StreamEvent>) -> Self {
            Self {
                fallback: Some(events),
                ..Self::default()
            }
        }

        fn requests(&self) -> Vec<ChatRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl TurnProvider for Scripted {
        /// Never read the real keyring in tests.
        fn api_key(&self, _provider: Provider) -> Option<String> {
            None
        }

        fn stream_turn<'a>(
            &'a self,
            request: &'a mut ChatRequest,
            events: &'a smol::channel::Sender<StreamEvent>,
            cancel: &'a CancellationToken,
        ) -> TurnFuture<'a> {
            Box::pin(async move {
                self.requests.lock().unwrap().push(request.clone());
                if cancel.is_cancelled() {
                    return Err(relay_providers::ProviderError::Cancelled);
                }
                if self.fail_summaries
                    && request.system_prompt() == Some(crate::compaction::SUMMARIZER_SYSTEM)
                {
                    return Err(relay_providers::ProviderError::Client(
                        "summary failed".into(),
                    ));
                }
                let turn = self.script.lock().unwrap().pop_front();
                let turn = turn
                    .or_else(|| self.fallback.clone())
                    .unwrap_or_else(|| vec![StreamEvent::Text("done".into())]);
                for ev in turn {
                    let _ = events.send(ev).await;
                }
                let _ = events.send(StreamEvent::Done { stop_reason: None }).await;
                Ok(None)
            })
        }
    }

    fn tool_turn(id: &str, name: &str, args: serde_json::Value) -> Vec<StreamEvent> {
        vec![StreamEvent::ToolCall(call_with_id(id, name, args))]
    }

    fn call_with_id(id: &str, name: &str, args: serde_json::Value) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: args,
        }
    }

    fn opts(mode: AgentMode, approval: ToolApproval, max: u32) -> AgentOptions {
        AgentOptions {
            mode,
            approval,
            delegate_ctx: DelegateContext {
                ollama_base_url: String::new(),
                ollama_model: String::new(),
                local_base_url: String::new(),
                local_model: String::new(),
            },
            max_iterations: max,
            workspace: None,
            memory: None,
            compaction: crate::compaction::CompactionOptions::default(),
        }
    }

    fn base_request() -> ChatRequest {
        let spec = find_model(relay_core::DEFAULT_MODEL_SLUG).unwrap();
        ChatRequest::new(
            ModelSelection::from_spec(spec),
            vec![RequestMessage {
                role: Role::User,
                text: "go".into(),
                images: Vec::new(),
                tool_calls: Vec::new(),
                tool_call_id: None,
            }],
        )
    }

    fn launch(provider: &Scripted, options: AgentOptions) -> StartedStream {
        spawn_agent(
            &Handle::current(),
            provider.clone(),
            base_request(),
            options,
        )
    }

    /// Plays the UI: collects events until the stream ends, handing each
    /// approval request to `on_approval`. Returns events and provider errors.
    async fn drive(
        started: StartedStream,
        mut on_approval: impl FnMut(ApprovalRequest, &CancellationToken),
    ) -> (Vec<StreamEvent>, Vec<String>) {
        let StartedStream {
            events,
            error,
            approvals,
            cancel,
        } = started;
        let mut out = Vec::new();
        let mut approvals_open = true;
        let run = async {
            loop {
                tokio::select! {
                    ev = events.recv() => match ev {
                        Ok(ev) => out.push(ev),
                        Err(_) => break,
                    },
                    req = approvals.recv(), if approvals_open => match req {
                        Ok(req) => on_approval(req, &cancel),
                        Err(_) => approvals_open = false,
                    },
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .unwrap();
        let mut errors = Vec::new();
        while let Ok(e) = error.try_recv() {
            errors.push(e);
        }
        (out, errors)
    }

    fn temp_file(name: &str, content: &str) -> (std::path::PathBuf, String) {
        let dir = std::env::temp_dir().join(format!("relay-agent-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("f.txt");
        std::fs::write(&p, content).unwrap();
        let path = p.to_str().unwrap().to_owned();
        (dir, path)
    }

    fn results(events: &[StreamEvent]) -> Vec<(String, String)> {
        events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ToolResult { name, output, .. } => {
                    Some((name.clone(), output.clone()))
                }
                _ => None,
            })
            .collect()
    }

    fn notices(events: &[StreamEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::Notice(n) => Some(n.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn agent_approved_tool_runs_and_model_sees_result() {
        let (dir, path) = temp_file("approve", "secret-content");
        let provider = Scripted::new(vec![
            tool_turn("c1", "read_file", serde_json::json!({"path": path})),
            vec![StreamEvent::Text("all good".into())],
        ]);
        let started = launch(&provider, opts(AgentMode::Build, ToolApproval::None, 8));
        let mut asked = 0;
        let (events, errors) = drive(started, |req, _| {
            asked += 1;
            assert_eq!(req.call.name, "read_file");
            let _ = req.respond.send(true);
        })
        .await;
        assert_eq!(asked, 1);
        assert!(errors.is_empty());
        assert_eq!(
            results(&events),
            vec![("read_file".to_owned(), "secret-content".to_owned())]
        );
        assert!(events.contains(&StreamEvent::Text("all good".into())));
        assert!(notices(&events).is_empty());
        let reqs = provider.requests();
        assert_eq!(reqs.len(), 2);
        let last = reqs[1].messages.last().unwrap();
        assert_eq!(last.role, Role::Tool);
        assert_eq!(last.text, "secret-content");
        assert_eq!(last.tool_call_id.as_deref(), Some("c1"));
        let assistant = &reqs[1].messages[reqs[1].messages.len() - 2];
        assert_eq!(assistant.role, Role::Assistant);
        assert_eq!(assistant.tool_calls.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn agent_edit_file_approval_carries_diff_preview() {
        let (dir, path) = temp_file("editprev", "alpha\nbeta\ngamma\n");
        let provider = Scripted::new(vec![
            tool_turn(
                "c1",
                "edit_file",
                serde_json::json!({"path": path, "old_string": "beta", "new_string": "BETA"}),
            ),
            vec![StreamEvent::Text("done".into())],
        ]);
        let started = launch(
            &provider,
            opts(AgentMode::Build, ToolApproval::NonDestructive, 8),
        );
        let mut previews = Vec::new();
        let (events, _) = drive(started, |req, _| {
            previews.push(req.preview.clone());
            let _ = req.respond.send(true);
        })
        .await;
        assert_eq!(previews.len(), 1);
        let p = previews[0].as_deref().unwrap();
        assert!(p.contains("-beta") && p.contains("+BETA"), "{p}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "alpha\nBETA\ngamma\n"
        );
        assert!(results(&events)[0].1.contains("1 replacement"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn agent_edit_file_denied_leaves_file_and_plan_filters_it() {
        let (dir, path) = temp_file("editdeny", "one\n");
        let args = serde_json::json!({"path": path, "old_string": "one", "new_string": "two"});
        let provider = Scripted::new(vec![
            tool_turn("c1", "edit_file", args.clone()),
            vec![StreamEvent::Text("ok".into())],
        ]);
        let started = launch(&provider, opts(AgentMode::Build, ToolApproval::None, 8));
        let (_, _) = drive(started, |req, _| {
            let _ = req.respond.send(false);
        })
        .await;
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\n");
        // Plan mode drops the call entirely.
        let provider = Scripted::new(vec![tool_turn("c1", "edit_file", args)]);
        let started = launch(&provider, opts(AgentMode::Plan, ToolApproval::None, 8));
        let (events, _) = drive(started, |req, _| {
            let _ = req.respond.send(true);
        })
        .await;
        assert!(results(&events).is_empty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_file_and_list_dir_refuse_symlinks_to_protected_paths() {
        let d = tempfile::Builder::new()
            .prefix("relay-sl")
            .tempdir()
            .unwrap();
        let ssh = d.path().join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::write(ssh.join("id_rsa"), "KEY").unwrap();
        let link_dir = d.path().join("innocent");
        let link_file = d.path().join("x");
        std::os::unix::fs::symlink(&ssh, &link_dir).unwrap();
        std::os::unix::fs::symlink(ssh.join("id_rsa"), &link_file).unwrap();
        let tok = CancellationToken::new();
        async fn run(name: &str, p: &std::path::Path, tok: &CancellationToken) -> String {
            let c = call(name, serde_json::json!({"path": p.to_str().unwrap()}));
            run_local_tool(&c, AgentMode::Plan, tok, None).await
        }
        let r = run("read_file", &link_file, &tok).await;
        assert!(r.contains("resolves to a protected location"), "{r}");
        let r = run("list_dir", &link_dir, &tok).await;
        assert!(r.contains("resolves to a protected location"), "{r}");
        // Real paths still work (they would have needed explicit approval).
        assert_eq!(run("read_file", &ssh.join("id_rsa"), &tok).await, "KEY");
        assert_eq!(run("list_dir", &ssh, &tok).await, "id_rsa");
    }

    #[tokio::test]
    async fn plan_mode_runs_search_tools_but_rejects_edit_file() {
        let (dir, path) = temp_file("plansearch", "needle\n");
        let tok = CancellationToken::new();
        let dirs = dir.to_str().unwrap();
        let r = run_local_tool(
            &call(
                "grep",
                serde_json::json!({"pattern": "needle", "path": dirs}),
            ),
            AgentMode::Plan,
            &tok,
            None,
        )
        .await;
        assert!(r.contains("f.txt:1: needle"), "{r}");
        let r = run_local_tool(
            &call(
                "glob",
                serde_json::json!({"pattern": "*.txt", "path": dirs}),
            ),
            AgentMode::Plan,
            &tok,
            None,
        )
        .await;
        assert_eq!(r, "f.txt");
        let r = run_local_tool(
            &call(
                "edit_file",
                serde_json::json!({"path": path, "old_string": "needle", "new_string": "x"}),
            ),
            AgentMode::Plan,
            &tok,
            None,
        )
        .await;
        assert!(r.starts_with("error:") && r.contains("Plan mode"), "{r}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "needle\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn agent_denied_tool_reports_error_and_continues() {
        let (dir, path) = temp_file("deny", "secret-content");
        let provider = Scripted::new(vec![
            tool_turn("c1", "read_file", serde_json::json!({"path": path})),
            vec![StreamEvent::Text("ok".into())],
        ]);
        let started = launch(&provider, opts(AgentMode::Build, ToolApproval::None, 8));
        let (events, errors) = drive(started, |req, _| {
            let _ = req.respond.send(false);
        })
        .await;
        assert!(errors.is_empty());
        assert_eq!(
            results(&events),
            vec![("read_file".to_owned(), "error: denied by user".to_owned())]
        );
        let reqs = provider.requests();
        assert_eq!(reqs.len(), 2);
        assert_eq!(
            reqs[1].messages.last().unwrap().text,
            "error: denied by user"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn agent_cancel_during_pending_approval_exits_without_running_tool() {
        let (dir, path) = temp_file("cancel", "secret-content");
        let provider = Scripted::new(vec![
            vec![
                StreamEvent::ToolCall(call_with_id(
                    "c1",
                    "read_file",
                    serde_json::json!({"path": path}),
                )),
                StreamEvent::ToolCall(call_with_id(
                    "c2",
                    "read_file",
                    serde_json::json!({"path": path}),
                )),
            ],
            vec![StreamEvent::Text("never".into())],
        ]);
        let started = launch(&provider, opts(AgentMode::Build, ToolApproval::None, 8));
        let mut held = Vec::new();
        let mut asked = 0;
        let (events, errors) = drive(started, |req, cancel| {
            asked += 1;
            // Keep the responder alive and unanswered, then cancel.
            held.push(req.respond);
            cancel.cancel();
        })
        .await;
        assert_eq!(asked, 1, "no further approvals after cancel");
        assert!(errors.is_empty());
        assert_eq!(provider.requests().len(), 1, "no further provider turns");
        let res = results(&events);
        assert_eq!(res.len(), 2);
        assert!(res.iter().all(|(_, out)| out == "error: cancelled"));
        assert!(!events.iter().any(|e| matches!(
            e,
            StreamEvent::ToolResult { output, .. } if output.contains("secret-content")
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn agent_stops_before_provider_call_when_already_cancelled() {
        let provider = Scripted::new(vec![vec![StreamEvent::Text("never".into())]]);
        let started = launch(&provider, opts(AgentMode::Plan, ToolApproval::None, 8));
        started.cancel.cancel();
        let (events, errors) = drive(started, |_, _| {}).await;
        assert!(events.is_empty());
        assert!(errors.is_empty());
        assert!(provider.requests().is_empty());
    }

    #[tokio::test]
    async fn agent_iteration_limit_emits_notice_and_skips_last_tools() {
        let (dir, path) = temp_file("limit", "x");
        let provider = Scripted::always(tool_turn(
            "c",
            "read_file",
            serde_json::json!({"path": path}),
        ));
        let started = launch(&provider, opts(AgentMode::Plan, ToolApproval::None, 3));
        let (events, errors) = drive(started, |_, _| panic!("plan read_file auto-approves")).await;
        assert!(errors.is_empty());
        assert_eq!(provider.requests().len(), 3);
        // Tools of the final turn are neither announced nor executed.
        assert_eq!(results(&events).len(), 2);
        let calls = events
            .iter()
            .filter(|e| matches!(e, StreamEvent::ToolCall(_)))
            .count();
        assert_eq!(calls, 2);
        let n = notices(&events);
        assert_eq!(n.len(), 1);
        assert!(n[0].contains("3 model turns") && n[0].contains("max_agent_iterations"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn agent_iteration_limit_is_clamped_to_at_least_one() {
        let provider =
            Scripted::always(tool_turn("c", "list_dir", serde_json::json!({"path": "."})));
        let started = launch(&provider, opts(AgentMode::Plan, ToolApproval::None, 0));
        let (events, _) = drive(started, |_, _| panic!("no approvals")).await;
        assert_eq!(provider.requests().len(), 1);
        assert!(results(&events).is_empty());
        assert_eq!(notices(&events).len(), 1);
    }

    #[tokio::test]
    async fn agent_no_notice_when_model_finishes_on_last_iteration() {
        let (dir, path) = temp_file("exact", "x");
        let provider = Scripted::new(vec![
            tool_turn("c1", "read_file", serde_json::json!({"path": path})),
            vec![StreamEvent::Text("fin".into())],
        ]);
        let started = launch(&provider, opts(AgentMode::Plan, ToolApproval::None, 2));
        let (events, _) = drive(started, |_, _| panic!("no approvals")).await;
        assert_eq!(provider.requests().len(), 2);
        assert!(notices(&events).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn agent_auto_approves_and_plan_mode_drops_disallowed_tools() {
        let (dir, path) = temp_file("auto", "plan-ok");
        // Plan mode: run_command is dropped, read_file auto-approved.
        let provider = Scripted::new(vec![
            vec![
                StreamEvent::ToolCall(call_with_id(
                    "a",
                    "run_command",
                    serde_json::json!({"command": "echo hi"}),
                )),
                StreamEvent::ToolCall(call_with_id(
                    "b",
                    "read_file",
                    serde_json::json!({"path": path}),
                )),
                // Duplicate id is deduped.
                StreamEvent::ToolCall(call_with_id(
                    "b",
                    "read_file",
                    serde_json::json!({"path": path}),
                )),
            ],
            vec![StreamEvent::Text("ok".into())],
        ]);
        let started = launch(&provider, opts(AgentMode::Plan, ToolApproval::None, 8));
        let (events, _) = drive(started, |_, _| panic!("no approvals")).await;
        assert_eq!(
            results(&events),
            vec![("read_file".to_owned(), "plan-ok".to_owned())]
        );
        let calls: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ToolCall(c) => Some(c.name.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(calls, vec!["read_file".to_owned()]);

        // Build + NonDestructive auto-approves read_file too.
        let provider = Scripted::new(vec![
            tool_turn("c", "read_file", serde_json::json!({"path": path})),
            vec![StreamEvent::Text("ok".into())],
        ]);
        let started = launch(
            &provider,
            opts(AgentMode::Build, ToolApproval::NonDestructive, 8),
        );
        let (events, _) = drive(started, |_, _| panic!("no approvals")).await;
        assert_eq!(
            results(&events),
            vec![("read_file".to_owned(), "plan-ok".to_owned())]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn agent_provider_error_goes_to_error_channel() {
        #[derive(Clone)]
        struct Failing;
        impl TurnProvider for Failing {
            fn stream_turn<'a>(
                &'a self,
                _: &'a mut ChatRequest,
                _: &'a smol::channel::Sender<StreamEvent>,
                _: &'a CancellationToken,
            ) -> TurnFuture<'a> {
                Box::pin(async { Err(relay_providers::ProviderError::Client("boom".into())) })
            }
        }
        let started = spawn_agent(
            &Handle::current(),
            Failing,
            base_request(),
            opts(AgentMode::Plan, ToolApproval::None, 3),
        );
        let (events, errors) = drive(started, |_, _| {}).await;
        assert!(events.is_empty());
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("boom"));
    }

    #[tokio::test]
    async fn turn_accumulator_folds_a_scripted_agent_run() {
        use crate::turn::{TurnAccumulator, TurnOutcome};
        let (dir, path) = temp_file("accumulate", "file body");
        let provider = Scripted::new(vec![
            vec![
                StreamEvent::Thinking("hmm ".into()),
                StreamEvent::Thinking("ok".into()),
                StreamEvent::Text("Reading. ".into()),
                StreamEvent::Usage(relay_core::Usage::new(10, 2, 0, 0)),
                StreamEvent::ToolCall(call_with_id(
                    "c1",
                    "read_file",
                    serde_json::json!({"path": path}),
                )),
                StreamEvent::ToolCall(call_with_id(
                    "c2",
                    "run_command",
                    serde_json::json!({"command": "true"}),
                )),
            ],
            vec![
                StreamEvent::Text("Done.".into()),
                StreamEvent::Usage(relay_core::Usage::new(40, 9, 0, 0)),
            ],
        ]);
        let started = launch(&provider, opts(AgentMode::Build, ToolApproval::None, 8));
        let (events, errors) = drive(started, |req, _| {
            // Allow the read, deny the command.
            let _ = req.respond.send(req.call.name == "read_file");
        })
        .await;
        assert!(errors.is_empty());

        let model = base_request().model;
        let mut acc = TurnAccumulator::for_model(&model);
        for event in &events {
            acc.apply(event);
        }
        let turn = acc.finish(TurnOutcome::default());
        assert_eq!(turn.text, "Reading. \n\nDone.");
        assert_eq!(turn.thinking, "hmm ok");
        assert_eq!(turn.usage, Some(relay_core::Usage::new(40, 9, 0, 0)));
        assert!(turn.should_persist());
        let kinds: Vec<&str> = turn
            .message
            .blocks
            .iter()
            .map(|block| match block {
                relay_core::ContentBlock::Text { .. } => "text",
                relay_core::ContentBlock::Thinking { .. } => "thinking",
                relay_core::ContentBlock::ToolUse { .. } => "use",
                relay_core::ContentBlock::ToolResult { .. } => "result",
                _ => "other",
            })
            .collect();
        assert_eq!(
            kinds,
            ["thinking", "text", "use", "use", "result", "result", "text"]
        );
        let flags: Vec<bool> = turn
            .message
            .blocks
            .iter()
            .filter_map(|block| match block {
                relay_core::ContentBlock::ToolResult { is_error, .. } => Some(*is_error),
                _ => None,
            })
            .collect();
        assert_eq!(flags, [false, true]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // MARK: delegate sub-agents

    fn delegate_turn(prompt: &str) -> Vec<StreamEvent> {
        tool_turn(
            "d1",
            "delegate",
            serde_json::json!({"model": "ollama/helper", "prompt": prompt}),
        )
    }

    fn delegate_result(events: &[StreamEvent]) -> String {
        results(events)
            .into_iter()
            .find(|(name, _)| name == "delegate")
            .map(|(_, out)| out)
            .unwrap()
    }

    fn tool_names(request: &ChatRequest) -> Vec<String> {
        request.tools.iter().map(|t| t.name.clone()).collect()
    }

    fn ws_options(mode: AgentMode, approval: ToolApproval, ws: &Workspace) -> AgentOptions {
        opts(mode, approval, 8).with_workspace(Some(ws.clone()))
    }

    #[tokio::test]
    async fn delegate_sub_agent_runs_tools_and_returns_log_and_report() {
        let (dir, ws) = workspace_dir();
        std::fs::write(dir.path().join("notes.txt"), "the answer is 42").unwrap();
        let provider = Scripted::new(vec![
            delegate_turn("find the answer in notes.txt"),
            tool_turn("s1", "read_file", serde_json::json!({"path": "notes.txt"})),
            vec![StreamEvent::Text("The answer is 42.".into())],
            vec![StreamEvent::Text("relayed".into())],
        ]);
        // Plan mode: the delegate call and workspace reads need no approval.
        let started = launch(
            &provider,
            ws_options(AgentMode::Plan, ToolApproval::NonDestructive, &ws),
        );
        let (events, errors) = drive(started, |_, _| panic!("no approval expected")).await;
        assert!(errors.is_empty());
        let out = delegate_result(&events);
        assert!(
            out.starts_with("Delegated to helper (ollama/helper); it ran 1 tool call:\n- read_file notes.txt\nResult:\nThe answer is 42."),
            "{out}"
        );
        // Sub-agent events are not streamed into the parent transcript.
        assert_eq!(results(&events).len(), 1);
        assert!(!events.contains(&StreamEvent::Text("The answer is 42.".into())));
        let reqs = provider.requests();
        assert_eq!(reqs.len(), 4);
        assert_eq!(reqs[1].model.slug, "ollama/helper");
        let tool_msg = &reqs[2].messages.last().unwrap();
        assert_eq!(tool_msg.text, "the answer is 42");
        let last = reqs[3].messages.last().unwrap();
        assert_eq!(last.role, Role::Tool);
        assert!(last.text.contains("Result:\nThe answer is 42."));
    }

    #[tokio::test]
    async fn delegate_sub_agent_prompt_has_tools_and_cannot_delegate() {
        let (_dir, ws) = workspace_dir();
        let provider = Scripted::new(vec![
            delegate_turn("task"),
            vec![StreamEvent::Text("report".into())],
            vec![StreamEvent::Text("ok".into())],
        ]);
        let started = launch(
            &provider,
            ws_options(AgentMode::Plan, ToolApproval::NonDestructive, &ws),
        );
        let (_events, _) = drive(started, |_, _| {}).await;
        let reqs = provider.requests();
        assert!(tool_names(&reqs[0]).is_empty(), "base request has no tools");
        let sub = &reqs[1];
        let names = tool_names(sub);
        assert!(names.contains(&"read_file".to_owned()));
        assert!(!names.contains(&"delegate".to_owned()), "{names:?}");
        let prompt = sub.system_prompt().unwrap_or_default();
        assert!(prompt.contains("## Tools") && prompt.contains("`read_file`"));
        assert!(prompt.contains("sub-agent") && !prompt.contains("You have no tools."));
        assert!(prompt.contains(&ws.root().display().to_string()));
    }

    #[tokio::test]
    async fn delegate_call_from_a_sub_agent_is_refused() {
        let (_dir, ws) = workspace_dir();
        let provider = Scripted::new(vec![
            delegate_turn("task"),
            tool_turn(
                "s1",
                "delegate",
                serde_json::json!({"model": "ollama/other", "prompt": "nested"}),
            ),
            vec![StreamEvent::Text("could not nest".into())],
            vec![StreamEvent::Text("ok".into())],
        ]);
        let started = launch(
            &provider,
            ws_options(AgentMode::Plan, ToolApproval::NonDestructive, &ws),
        );
        let (events, errors) = drive(started, |_, _| panic!("no approval expected")).await;
        assert!(errors.is_empty());
        let out = delegate_result(&events);
        assert!(
            out.contains("- delegate ollama/other") || out.contains("- delegate {"),
            "{out}"
        );
        assert!(out.contains("(error: sub-agents cannot delegate"), "{out}");
        assert!(out.ends_with("Result:\ncould not nest"), "{out}");
        // Parent, sub-agent twice, parent again: no nested sub-agent started.
        assert_eq!(provider.requests().len(), 4);
    }

    #[tokio::test]
    async fn delegate_sub_agent_approval_is_labeled_and_denial_is_logged() {
        let (dir, ws) = workspace_dir();
        std::fs::write(dir.path().join("a.txt"), "alpha\n").unwrap();
        let provider = Scripted::new(vec![
            delegate_turn("edit a.txt"),
            tool_turn(
                "s1",
                "edit_file",
                serde_json::json!({"path": "a.txt", "old_string": "alpha", "new_string": "ALPHA"}),
            ),
            vec![StreamEvent::Text("The edit was declined.".into())],
            vec![StreamEvent::Text("ok".into())],
        ]);
        let started = launch(
            &provider,
            ws_options(AgentMode::Build, ToolApproval::NonDestructive, &ws),
        );
        let mut labels = Vec::new();
        let (events, errors) = drive(started, |req, _| {
            labels.push(req.agent.clone());
            if req.agent.is_some() {
                // Previews work exactly as for top-level calls.
                let preview = req.preview.as_deref().unwrap_or("");
                assert!(
                    preview.contains("-alpha") && preview.contains("+ALPHA"),
                    "{preview}"
                );
                let _ = req.respond.send(false);
            } else {
                assert_eq!(req.call.name, "delegate");
                let _ = req.respond.send(true);
            }
        })
        .await;
        assert!(errors.is_empty());
        assert_eq!(
            labels,
            vec![None, Some("Sub-agent \u{b7} helper".to_owned())]
        );
        let out = delegate_result(&events);
        assert!(out.contains("- edit_file a.txt (denied)"), "{out}");
        assert!(out.ends_with("Result:\nThe edit was declined."), "{out}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "alpha\n"
        );
        // The sub-agent saw the denial and kept going.
        let reqs = provider.requests();
        assert_eq!(reqs[2].messages.last().unwrap().text, DENIED_OUTPUT);
    }

    #[tokio::test]
    async fn delegate_sub_agent_in_plan_mode_has_no_write_tools_and_writes_are_dropped() {
        let (dir, ws) = workspace_dir();
        let provider = Scripted::new(vec![
            delegate_turn("write it"),
            vec![
                StreamEvent::Text("I cannot write files.".into()),
                StreamEvent::ToolCall(call_with_id(
                    "s1",
                    "write_file",
                    serde_json::json!({"path": "x.txt", "content": "nope"}),
                )),
            ],
            vec![StreamEvent::Text("Understood, reporting instead.".into())],
            vec![StreamEvent::Text("ok".into())],
        ]);
        let started = launch(
            &provider,
            ws_options(AgentMode::Plan, ToolApproval::All, &ws),
        );
        let (events, errors) = drive(started, |_, _| panic!("no approval expected")).await;
        assert!(errors.is_empty());
        let names = tool_names(&provider.requests()[1]);
        for write in ["write_file", "edit_file", "run_command", "delegate"] {
            assert!(!names.contains(&write.to_owned()), "{write} offered");
        }
        assert!(!dir.path().join("x.txt").exists());
        let out = delegate_result(&events);
        assert!(
            out.contains("- write_file x.txt (not available in Plan mode)"),
            "{out}"
        );
        assert!(
            out.ends_with("Result:\nUnderstood, reporting instead."),
            "{out}"
        );
    }

    #[tokio::test]
    async fn delegate_sub_agent_cancel_during_approval_ends_cleanly() {
        let (dir, ws) = workspace_dir();
        std::fs::write(dir.path().join("a.txt"), "alpha").unwrap();
        let provider = Scripted::new(vec![
            delegate_turn("read"),
            tool_turn("s1", "read_file", serde_json::json!({"path": "a.txt"})),
            vec![StreamEvent::Text("never".into())],
        ]);
        let started = launch(
            &provider,
            ws_options(AgentMode::Build, ToolApproval::None, &ws),
        );
        let mut held = Vec::new();
        let (events, errors) = drive(started, |req, cancel| {
            if req.agent.is_some() {
                held.push(req.respond);
                cancel.cancel();
            } else {
                let _ = req.respond.send(true);
            }
        })
        .await;
        assert!(errors.is_empty());
        assert_eq!(held.len(), 1);
        assert_eq!(delegate_result(&events), CANCELLED_OUTPUT);
        assert_eq!(provider.requests().len(), 2, "no further provider turns");
    }

    #[test]
    fn delegate_log_is_capped_and_notes_the_iteration_limit() {
        let mut report = SubAgentReport::default();
        for i in 0..35 {
            let c = call_with_id(
                &format!("c{i}"),
                "read_file",
                serde_json::json!({"path": format!("f{i}.rs")}),
            );
            report.push(StreamEvent::ToolCall(c));
            report.push(StreamEvent::ToolResult {
                id: format!("c{i}"),
                name: "read_file".into(),
                output: "x".into(),
            });
        }
        report.push(StreamEvent::Notice(
            "Agent stopped after 8 model turns (the `max_agent_iterations` limit)".into(),
        ));
        report.push(StreamEvent::Text("partial".into()));
        let model = ModelSelection::ollama("helper");
        let out = report.render(&model);
        assert!(out.contains("it ran 35 tool calls:"));
        assert!(
            out.contains("- read_file f29.rs\n- ...and 5 more\n"),
            "{out}"
        );
        assert!(!out.contains("f30.rs"));
        assert!(out.contains("iteration limit"));
        assert!(out.ends_with("Result:\npartial"));
    }

    // MARK: workspace root

    fn workspace_dir() -> (tempfile::TempDir, Workspace) {
        let dir = tempfile::Builder::new()
            .prefix("relay-ws")
            .tempdir()
            .unwrap();
        let ws = Workspace::new(dir.path()).unwrap();
        (dir, ws)
    }

    async fn local(name: &str, args: serde_json::Value, mode: AgentMode, ws: &Workspace) -> String {
        run_local_tool(&call(name, args), mode, &CancellationToken::new(), Some(ws)).await
    }

    #[tokio::test]
    async fn relative_paths_resolve_against_the_root() {
        let (_dir, ws) = workspace_dir();
        std::fs::write(ws.root().join("f.txt"), "hello").unwrap();
        std::fs::create_dir(ws.root().join("sub")).unwrap();
        std::fs::write(ws.root().join("sub/g.txt"), "x").unwrap();
        let r = local(
            "read_file",
            serde_json::json!({"path": "f.txt"}),
            AgentMode::Plan,
            &ws,
        )
        .await;
        assert_eq!(r, "hello");
        let r = local(
            "read_file",
            serde_json::json!({"path": "f.txt", "offset": 1, "limit": 1}),
            AgentMode::Plan,
            &ws,
        )
        .await;
        assert!(r.contains("hello"), "{r}");
        let r = local("list_dir", serde_json::json!({}), AgentMode::Plan, &ws).await;
        assert!(
            r.lines().any(|l| l == "f.txt") && r.lines().any(|l| l == "sub"),
            "{r}"
        );
        let r = local(
            "list_dir",
            serde_json::json!({"path": "sub"}),
            AgentMode::Plan,
            &ws,
        )
        .await;
        assert_eq!(r, "g.txt");
        // Absolute paths stay absolute.
        let abs = ws.root().join("f.txt");
        let r = local(
            "read_file",
            serde_json::json!({"path": abs.to_str().unwrap()}),
            AgentMode::Plan,
            &ws,
        )
        .await;
        assert_eq!(r, "hello");
        // write_file / edit_file resolve against the root too.
        let r = local(
            "write_file",
            serde_json::json!({"path": "new.txt", "content": "abc"}),
            AgentMode::Build,
            &ws,
        )
        .await;
        assert_eq!(r, "written");
        assert_eq!(
            std::fs::read_to_string(ws.root().join("new.txt")).unwrap(),
            "abc"
        );
        let r = local(
            "edit_file",
            serde_json::json!({"path": "new.txt", "old_string": "b", "new_string": "B"}),
            AgentMode::Build,
            &ws,
        )
        .await;
        assert!(r.starts_with("edited"), "{r}");
        assert_eq!(
            std::fs::read_to_string(ws.root().join("new.txt")).unwrap(),
            "aBc"
        );
    }

    #[tokio::test]
    async fn grep_and_glob_default_to_the_root() {
        let (_dir, ws) = workspace_dir();
        std::fs::create_dir(ws.root().join("sub")).unwrap();
        std::fs::write(ws.root().join("a.txt"), "needle\n").unwrap();
        std::fs::write(ws.root().join("sub/b.txt"), "needle\n").unwrap();
        let out = local(
            "grep",
            serde_json::json!({"pattern": "needle"}),
            AgentMode::Plan,
            &ws,
        )
        .await;
        let lines: Vec<&str> = out.lines().collect();
        assert!(lines.contains(&"a.txt:1: needle"), "{out}");
        assert!(lines.contains(&"sub/b.txt:1: needle"), "{out}");
        let out = local(
            "glob",
            serde_json::json!({"pattern": "**/*.txt"}),
            AgentMode::Plan,
            &ws,
        )
        .await;
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines, ["a.txt", "sub/b.txt"], "{out}");
        // A relative `path` is also relative to the root.
        let out = local(
            "grep",
            serde_json::json!({"pattern": "needle", "path": "sub"}),
            AgentMode::Plan,
            &ws,
        )
        .await;
        assert_eq!(out.trim(), "sub/b.txt:1: needle");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_command_runs_in_the_root() {
        let (_dir, ws) = workspace_dir();
        let out = local(
            "run_command",
            serde_json::json!({"command": "pwd"}),
            AgentMode::Build,
            &ws,
        )
        .await;
        let got = out.lines().nth(2).unwrap_or("").to_owned();
        assert_eq!(std::fs::canonicalize(&got).unwrap(), ws.root(), "{out}");
        // Without a workspace the process cwd is used.
        let out = run_local_tool(
            &call("run_command", serde_json::json!({"command": "pwd"})),
            AgentMode::Build,
            &CancellationToken::new(),
            None,
        )
        .await;
        let got = out.lines().nth(2).unwrap_or("").to_owned();
        assert_eq!(
            std::fs::canonicalize(&got).unwrap(),
            std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn writes_through_symlinks_to_protected_targets_are_refused() {
        let (_dir, ws) = workspace_dir();
        let other = tempfile::Builder::new()
            .prefix("relay-out")
            .tempdir()
            .unwrap();
        let ssh = other.path().join(".ssh");
        std::fs::create_dir(&ssh).unwrap();
        std::fs::write(ssh.join("id_rsa"), "secret").unwrap();
        std::os::unix::fs::symlink(ssh.join("id_rsa"), ws.root().join("innocent")).unwrap();
        std::os::unix::fs::symlink(&ssh, ws.root().join("dir")).unwrap();
        for path in ["innocent", "dir/new_key"] {
            let r = local(
                "write_file",
                serde_json::json!({"path": path, "content": "pwned"}),
                AgentMode::Build,
                &ws,
            )
            .await;
            assert!(
                r.contains("resolves to a protected location"),
                "{path}: {r}"
            );
        }
        let r = local(
            "edit_file",
            serde_json::json!({"path": "innocent", "old_string": "secret", "new_string": "pwned"}),
            AgentMode::Build,
            &ws,
        )
        .await;
        assert!(r.contains("resolves to a protected location"), "{r}");
        assert_eq!(
            std::fs::read_to_string(ssh.join("id_rsa")).unwrap(),
            "secret"
        );
        assert!(!ssh.join("new_key").exists());
    }

    #[test]
    fn agent_options_carry_the_workspace() {
        let (_dir, ws) = workspace_dir();
        let o = opts(AgentMode::Build, ToolApproval::None, 3);
        assert!(o.workspace.is_none());
        let o = o.with_workspace(Some(ws.clone()));
        assert_eq!(o.workspace.as_ref(), Some(&ws));
    }

    // MARK: memory tools

    fn memory_store() -> relay_store::Store {
        relay_store::Store::open_in_memory(&relay_store::DatabaseKey::new([3; 32])).unwrap()
    }

    fn memory_options(store: &relay_store::Store) -> AgentOptions {
        opts(AgentMode::Plan, ToolApproval::None, 8).with_memory(Some(store.clone()))
    }

    fn memory_changes(
        events: &[StreamEvent],
    ) -> Vec<(
        relay_core::MemoryAction,
        String,
        String,
        relay_core::UndoToken,
    )> {
        events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::MemoryChanged {
                    action,
                    id,
                    summary,
                    undo,
                } => Some((*action, id.clone(), summary.clone(), undo.clone())),
                _ => None,
            })
            .collect()
    }

    async fn run_memory(
        store: &relay_store::Store,
        calls: Vec<(&str, serde_json::Value)>,
    ) -> (Vec<StreamEvent>, Scripted) {
        let mut turns: Vec<Vec<StreamEvent>> = calls
            .into_iter()
            .enumerate()
            .map(|(i, (name, args))| tool_turn(&format!("m{i}"), name, args))
            .collect();
        turns.push(vec![StreamEvent::Text("ok".into())]);
        let provider = Scripted::new(turns);
        let (events, errors) = drive(launch(&provider, memory_options(store)), |_, _| {
            panic!("memory tools must not ask for approval")
        })
        .await;
        assert!(errors.is_empty(), "{errors:?}");
        (events, provider)
    }

    #[tokio::test]
    async fn memory_save_emits_event_and_persists_with_agent_source() {
        let store = memory_store();
        let (events, provider) = run_memory(
            &store,
            vec![(
                "memory_save",
                serde_json::json!({"content": "Prefers tabs", "kind": "preference", "scope": "global", "pinned": true}),
            )],
        )
        .await;
        let changes = memory_changes(&events);
        assert_eq!(changes.len(), 1);
        let (action, id, summary, undo) = &changes[0];
        assert_eq!(*action, relay_core::MemoryAction::Saved);
        assert_eq!(summary, "Prefers tabs");
        assert_eq!(
            undo.undo().unwrap(),
            relay_core::MemoryUndo::Delete { id: id.clone() }
        );
        let stored = store.get_memory(id).unwrap().unwrap();
        assert_eq!(stored.source, relay_core::MemorySource::Agent);
        assert_eq!(stored.kind, relay_core::MemoryKind::Preference);
        assert!(stored.pinned);
        let out = results(&events);
        assert_eq!(out[0].0, "memory_save");
        assert!(out[0].1.contains(id), "{}", out[0].1);
        // Offered in Plan mode, where they are allowed.
        let names = tool_names(&provider.requests()[0]);
        for tool in [
            "memory_save",
            "memory_update",
            "memory_forget",
            "memory_search",
        ] {
            assert!(names.contains(&tool.to_owned()), "{names:?}");
        }
    }

    #[tokio::test]
    async fn memory_save_defaults_to_workspace_scope() {
        let store = memory_store();
        let (_dir, ws) = workspace_dir();
        let provider = Scripted::new(vec![
            tool_turn(
                "a",
                "memory_save",
                serde_json::json!({"content": "Uses nextest"}),
            ),
            tool_turn(
                "b",
                "memory_save",
                serde_json::json!({"content": "Global thing", "scope": "global"}),
            ),
            vec![StreamEvent::Text("ok".into())],
        ]);
        let options = memory_options(&store).with_workspace(Some(ws.clone()));
        let (_events, _) = drive(launch(&provider, options), |_, _| {}).await;
        let all = store
            .list_memories(&relay_store::MemoryFilter::all())
            .unwrap();
        let local = all.iter().find(|m| m.content == "Uses nextest").unwrap();
        assert_eq!(local.scope, relay_core::MemoryScope::workspace(ws.root()));
        let global = all.iter().find(|m| m.content == "Global thing").unwrap();
        assert_eq!(global.scope, relay_core::MemoryScope::Global);
    }

    #[tokio::test]
    async fn memory_workspace_scope_without_workspace_is_an_error() {
        let store = memory_store();
        let (events, _) = run_memory(
            &store,
            vec![(
                "memory_save",
                serde_json::json!({"content": "x y", "scope": "workspace"}),
            )],
        )
        .await;
        assert!(results(&events)[0].1.starts_with("error:"));
        assert!(memory_changes(&events).is_empty());
        assert!(
            store
                .list_memories(&relay_store::MemoryFilter::all())
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn duplicate_memory_save_is_a_noop() {
        let store = memory_store();
        let (events, _) = run_memory(
            &store,
            vec![
                (
                    "memory_save",
                    serde_json::json!({"content": "Lives in Budapest"}),
                ),
                (
                    "memory_save",
                    serde_json::json!({"content": "  lives in BUDAPEST "}),
                ),
            ],
        )
        .await;
        let changes = memory_changes(&events);
        assert_eq!(changes.len(), 2);
        assert_eq!(changes[0].1, changes[1].1, "same id");
        assert_eq!(changes[1].3.undo().unwrap(), relay_core::MemoryUndo::Noop);
        assert_eq!(
            store
                .list_memories(&relay_store::MemoryFilter::all())
                .unwrap()
                .len(),
            1
        );
        assert!(results(&events)[1].1.contains(&changes[0].1));
        let notice = crate::memory::change_notice(changes[1].0, &changes[1].2, &changes[1].3);
        assert!(notice.starts_with("memory already saved"), "{notice}");
    }

    #[tokio::test]
    async fn secrets_and_oversized_memories_are_refused() {
        let store = memory_store();
        let long = "a ".repeat(relay_core::MAX_MEMORY_CHARS);
        let (events, _) = run_memory(
            &store,
            vec![
                (
                    "memory_save",
                    serde_json::json!({"content": "my key is sk-abcdEFGH1234567890abcd"}),
                ),
                ("memory_save", serde_json::json!({"content": long})),
            ],
        )
        .await;
        let out = results(&events);
        assert!(
            out[0].1.starts_with("error:") && out[0].1.contains("without the secret"),
            "{}",
            out[0].1
        );
        assert!(
            out[1].1.starts_with("error:") && out[1].1.contains("too long"),
            "{}",
            out[1].1
        );
        assert!(memory_changes(&events).is_empty());
        assert!(
            store
                .list_memories(&relay_store::MemoryFilter::all())
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn memory_update_then_undo_restores() {
        let store = memory_store();
        let original = store
            .add_memory(relay_store::NewMemory::new("Likes tea"))
            .unwrap();
        let (events, _) = run_memory(
            &store,
            vec![(
                "memory_update",
                serde_json::json!({"id": original.id, "content": "Likes coffee", "kind": "fact"}),
            )],
        )
        .await;
        let changes = memory_changes(&events);
        assert_eq!(changes[0].0, relay_core::MemoryAction::Updated);
        let updated = store.get_memory(&original.id).unwrap().unwrap();
        assert_eq!(updated.content, "Likes coffee");
        assert_eq!(updated.kind, relay_core::MemoryKind::Fact);
        crate::memory::apply_undo(&store, &changes[0].3).unwrap();
        assert_eq!(store.get_memory(&original.id).unwrap().unwrap(), original);
    }

    #[tokio::test]
    async fn memory_update_needs_a_field_and_a_known_id() {
        let store = memory_store();
        let m = store
            .add_memory(relay_store::NewMemory::new("Keep"))
            .unwrap();
        let (events, _) = run_memory(
            &store,
            vec![
                ("memory_update", serde_json::json!({"id": m.id})),
                (
                    "memory_update",
                    serde_json::json!({"id": "nope", "content": "x"}),
                ),
                ("memory_forget", serde_json::json!({"id": "nope"})),
            ],
        )
        .await;
        assert!(
            results(&events)
                .iter()
                .all(|(_, out)| out.starts_with("error:"))
        );
        assert!(memory_changes(&events).is_empty());
        assert_eq!(store.get_memory(&m.id).unwrap().unwrap(), m);
    }

    #[tokio::test]
    async fn memory_forget_then_undo_reinserts_with_same_id() {
        let store = memory_store();
        let original = store
            .add_memory(relay_store::NewMemory {
                pinned: true,
                kind: relay_core::MemoryKind::Fact,
                ..relay_store::NewMemory::new("Lives in Budapest")
            })
            .unwrap();
        let (events, _) = run_memory(
            &store,
            vec![("memory_forget", serde_json::json!({"id": original.id}))],
        )
        .await;
        let changes = memory_changes(&events);
        assert_eq!(changes[0].0, relay_core::MemoryAction::Forgotten);
        assert!(store.get_memory(&original.id).unwrap().is_none());
        // The token survives the wire as text.
        let token = relay_core::UndoToken::parse(changes[0].3.as_str()).unwrap();
        crate::memory::apply_undo(&store, &token).unwrap();
        assert_eq!(store.get_memory(&original.id).unwrap().unwrap(), original);
        assert!(
            crate::memory::apply_undo(&store, &token).is_err(),
            "already back"
        );
    }

    #[tokio::test]
    async fn memory_search_lists_ids_and_stays_in_scope() {
        let store = memory_store();
        let (_dir, ws) = workspace_dir();
        let (_other_dir, other) = workspace_dir();
        let global = store
            .add_memory(relay_store::NewMemory::new("Global tea fact"))
            .unwrap();
        let local = store
            .add_memory(relay_store::NewMemory {
                scope: relay_core::MemoryScope::workspace(ws.root()),
                ..relay_store::NewMemory::new("Local tea fact")
            })
            .unwrap();
        let foreign = store
            .add_memory(relay_store::NewMemory {
                scope: relay_core::MemoryScope::workspace(other.root()),
                ..relay_store::NewMemory::new("Foreign tea fact")
            })
            .unwrap();
        let provider = Scripted::new(vec![
            tool_turn("a", "memory_search", serde_json::json!({"query": "TEA"})),
            tool_turn("b", "memory_forget", serde_json::json!({"id": foreign.id})),
            vec![StreamEvent::Text("ok".into())],
        ]);
        let options = memory_options(&store).with_workspace(Some(ws));
        let (events, _) = drive(launch(&provider, options), |_, _| {}).await;
        let out = results(&events);
        assert!(
            out[0].1.contains(&global.id) && out[0].1.contains(&local.id),
            "{}",
            out[0].1
        );
        assert!(!out[0].1.contains(&foreign.id));
        assert!(
            out[1].1.starts_with("error:"),
            "other workspace is off limits"
        );
        assert!(store.get_memory(&foreign.id).unwrap().is_some());
        assert!(memory_changes(&events).is_empty());
    }

    #[tokio::test]
    async fn without_a_store_memory_tools_are_not_offered_and_error() {
        let provider = Scripted::new(vec![
            tool_turn("a", "memory_save", serde_json::json!({"content": "x y"})),
            vec![StreamEvent::Text("ok".into())],
        ]);
        let (events, _) = drive(
            launch(&provider, opts(AgentMode::Build, ToolApproval::None, 8)),
            |_, _| {},
        )
        .await;
        assert!(
            provider
                .requests()
                .iter()
                .all(|r| tool_names(r).iter().all(|n| !relay_core::is_memory_tool(n)))
        );
        let out = results(&events);
        assert!(
            out[0].1.starts_with("error:") && out[0].1.contains("not available"),
            "{}",
            out[0].1
        );
        assert!(memory_changes(&events).is_empty());
    }

    // ---- context compaction ----

    use crate::compaction::{CompactionOptions, CompactionState, SUMMARIZER_SYSTEM};

    fn text_message(role: Role, text: &str) -> RequestMessage {
        RequestMessage {
            role,
            text: text.to_owned(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }
    }

    /// `turns` user/assistant pairs of about `tokens` tokens each, then "go".
    fn history_request(model: ModelSelection, turns: usize, tokens: usize) -> ChatRequest {
        let body = "x".repeat(tokens * 4);
        let mut messages = Vec::new();
        for turn in 0..turns {
            messages.push(text_message(Role::User, &format!("q{turn} {body}")));
            messages.push(text_message(Role::Assistant, &format!("a{turn} {body}")));
        }
        messages.push(text_message(Role::User, "go"));
        ChatRequest::new(model, messages)
    }

    fn claude() -> ModelSelection {
        ModelSelection::from_spec(find_model(relay_core::DEFAULT_MODEL_SLUG).unwrap())
    }

    fn local_model() -> ModelSelection {
        ModelSelection::openai_compatible("tiny")
    }

    fn with_trigger(trigger: Option<u32>) -> AgentOptions {
        let mut options = opts(AgentMode::Plan, ToolApproval::None, 8);
        options.compaction = CompactionOptions::default().with_trigger(trigger);
        options
    }

    fn run_loop(provider: &Scripted, request: ChatRequest, options: AgentOptions) -> StartedStream {
        spawn_agent(&Handle::current(), provider.clone(), request, options)
    }

    fn compacted(events: &[StreamEvent]) -> Vec<&StreamEvent> {
        events
            .iter()
            .filter(|e| matches!(e, StreamEvent::Compacted { .. }))
            .collect()
    }

    fn is_summary_request(request: &ChatRequest) -> bool {
        request.tools.is_empty() && request.system_prompt() == Some(SUMMARIZER_SYSTEM)
    }

    /// Every tool result answers a call made earlier in the same request,
    /// and every call is answered before anything but another result.
    fn assert_pairs_intact(request: &ChatRequest) {
        let messages = &request.messages;
        for (index, message) in messages.iter().enumerate() {
            if message.role == Role::Tool {
                let id = message.tool_call_id.as_deref().unwrap();
                let announced = messages[..index]
                    .iter()
                    .any(|m| m.tool_calls.iter().any(|c| c.id == id));
                assert!(announced, "orphan tool result {id}");
            }
            for call in &message.tool_calls {
                let answered = messages[index + 1..]
                    .iter()
                    .take_while(|m| m.role == Role::Tool)
                    .any(|m| m.tool_call_id.as_deref() == Some(call.id.as_str()));
                assert!(answered, "tool call {} has no result", call.id);
            }
        }
    }

    #[tokio::test]
    async fn compaction_fires_above_the_trigger_and_not_below() {
        // About 12K tokens of history.
        let mut request = history_request(claude(), 6, 1_000);
        request.previous_interaction_id = Some("interaction-1".into());
        let provider = Scripted::new(vec![
            vec![StreamEvent::Text("## User goals\nSUMMARY-TEXT".into())],
            vec![StreamEvent::Text("answer".into())],
        ]);
        let started = run_loop(&provider, request.clone(), with_trigger(Some(8_000)));
        let (events, errors) = drive(started, |_, _| {}).await;
        assert!(errors.is_empty(), "{errors:?}");
        let found = compacted(&events);
        assert_eq!(found.len(), 1);
        let StreamEvent::Compacted {
            before_tokens,
            after_tokens,
            summarized_messages,
            automatic,
            summary,
            ..
        } = found[0]
        else {
            unreachable!()
        };
        assert!(*automatic);
        assert!(before_tokens > after_tokens);
        assert_eq!(*summarized_messages, 12);
        assert!(summary.contains("SUMMARY-TEXT"));
        assert!(events.contains(&StreamEvent::Text("answer".into())));

        let reqs = provider.requests();
        assert_eq!(reqs.len(), 2);
        assert!(is_summary_request(&reqs[0]));
        let main = &reqs[1];
        assert!(relay_core::is_summary_message(&main.messages[0]));
        assert!(main.messages[0].text.contains("SUMMARY-TEXT"));
        assert_eq!(main.messages.last().unwrap().text, "go");
        assert_eq!(main.messages.len(), 2);
        // Gemini must not continue its server-side copy of the old transcript.
        assert_eq!(main.previous_interaction_id, None);

        // The same history under a larger trigger is sent untouched.
        let provider = Scripted::new(vec![vec![StreamEvent::Text("answer".into())]]);
        let started = run_loop(&provider, request, with_trigger(Some(100_000)));
        let (events, errors) = drive(started, |_, _| {}).await;
        assert!(errors.is_empty());
        assert!(compacted(&events).is_empty());
        let reqs = provider.requests();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].messages.len(), 13);
    }

    #[tokio::test]
    async fn the_hard_ceiling_clamps_a_trigger_that_is_too_high() {
        // The local 32K model has a ceiling near 23K tokens; ask for 1M.
        let request = history_request(local_model(), 6, 5_000);
        let provider = Scripted::new(vec![
            vec![StreamEvent::Text("SUMMARY".into())],
            vec![StreamEvent::Text("answer".into())],
        ]);
        let started = run_loop(&provider, request, with_trigger(Some(1_000_000)));
        let (events, errors) = drive(started, |_, _| {}).await;
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(compacted(&events).len(), 1);
        assert!(notices(&events).is_empty());
        let reqs = provider.requests();
        assert!(is_summary_request(&reqs[0]));
        // Every summarization call fits the window.
        for request in reqs.iter().filter(|r| is_summary_request(r)) {
            let tokens: u64 = request
                .messages
                .iter()
                .map(relay_core::estimate_request_message_tokens)
                .sum();
            assert!(tokens < 23_348, "{tokens}");
        }
    }

    #[tokio::test]
    async fn turning_the_trigger_off_still_compacts_at_the_ceiling() {
        // Over the ceiling: compacts even with early compaction off.
        let provider = Scripted::new(vec![
            vec![StreamEvent::Text("SUMMARY".into())],
            vec![StreamEvent::Text("answer".into())],
        ]);
        let started = run_loop(
            &provider,
            history_request(local_model(), 6, 5_000),
            with_trigger(None),
        );
        let (events, errors) = drive(started, |_, _| {}).await;
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(compacted(&events).len(), 1);

        // Well under the ceiling: nothing happens, however long the chat.
        let provider = Scripted::new(vec![vec![StreamEvent::Text("answer".into())]]);
        let started = run_loop(
            &provider,
            history_request(local_model(), 6, 1_500),
            with_trigger(None),
        );
        let (events, errors) = drive(started, |_, _| {}).await;
        assert!(errors.is_empty());
        assert!(compacted(&events).is_empty());
        assert_eq!(provider.requests().len(), 1);
    }

    #[tokio::test]
    async fn rolling_compaction_summarizes_the_previous_summary_with_what_came_after() {
        let mut request = history_request(claude(), 4, 1_000);
        request
            .messages
            .insert(0, relay_core::summary_message("OLD-SUMMARY-FACT"));
        let provider = Scripted::new(vec![
            vec![StreamEvent::Text("NEW-SUMMARY".into())],
            vec![StreamEvent::Text("answer".into())],
        ]);
        let started = run_loop(&provider, request, with_trigger(Some(8_000)));
        let (events, errors) = drive(started, |_, _| {}).await;
        assert!(errors.is_empty(), "{errors:?}");
        let StreamEvent::Compacted {
            summarized_messages,
            ..
        } = compacted(&events)[0]
        else {
            unreachable!()
        };
        // The old summary is folded in, not counted as a message.
        assert_eq!(*summarized_messages, 8);
        let reqs = provider.requests();
        let prompt = &reqs[0].messages[0].text;
        assert!(prompt.contains("[previous summary]"));
        assert!(prompt.contains("OLD-SUMMARY-FACT"));
        assert!(prompt.contains("q0 "));
        // The main request holds only the new summary, never both.
        let main = &reqs[1];
        assert!(main.messages[0].text.contains("NEW-SUMMARY"));
        assert!(
            !main
                .messages
                .iter()
                .any(|m| m.text.contains("OLD-SUMMARY-FACT"))
        );
    }

    #[tokio::test]
    async fn a_failed_summary_drops_the_oldest_messages_with_a_notice() {
        let mut provider = Scripted::new(vec![vec![StreamEvent::Text("answer".into())]]);
        provider.fail_summaries = true;
        let started = run_loop(
            &provider,
            history_request(claude(), 6, 1_000),
            with_trigger(Some(8_000)),
        );
        let (events, errors) = drive(started, |_, _| {}).await;
        assert!(errors.is_empty(), "the turn must not fail: {errors:?}");
        assert!(compacted(&events).is_empty());
        let notes = notices(&events);
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("compaction failed"), "{}", notes[0]);
        assert!(notes[0].contains("dropped"));
        assert!(events.contains(&StreamEvent::Text("answer".into())));
        let reqs = provider.requests();
        let main = reqs.last().unwrap();
        assert!(!is_summary_request(main));
        assert_eq!(main.messages.last().unwrap().text, "go");
        let tokens: u64 = main
            .messages
            .iter()
            .map(relay_core::estimate_request_message_tokens)
            .sum();
        assert!(tokens <= 8_000, "{tokens}");
        assert!(main.messages.len() < 13);
    }

    #[tokio::test]
    async fn a_request_that_cannot_fit_is_a_clear_error_not_a_provider_call() {
        // One 30K-token message against a 23K ceiling: nothing to summarize.
        let body = "y".repeat(120_000);
        let request = ChatRequest::new(local_model(), vec![text_message(Role::User, &body)]);
        let provider = Scripted::default();
        let started = run_loop(&provider, request, with_trigger(Some(8_000)));
        let (events, errors) = drive(started, |_, _| {}).await;
        assert!(events.is_empty());
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("too large"), "{}", errors[0]);
        assert!(provider.requests().is_empty());
    }

    #[tokio::test]
    async fn compaction_happens_between_iterations_of_a_tool_run() {
        // Older chat of about 6K tokens; the tool output then pushes the
        // prompt over the 8K trigger before the second model call.
        let (dir, path) = temp_file("midloop", &"z".repeat(24_000));
        let request = history_request(claude(), 3, 1_000);
        let provider = Scripted::new(vec![
            tool_turn("c1", "read_file", serde_json::json!({"path": path})),
            vec![StreamEvent::Text("SUMMARY".into())],
            vec![StreamEvent::Text("finished".into())],
        ]);
        let mut options = opts(AgentMode::Build, ToolApproval::All, 8);
        options.compaction = CompactionOptions::default().with_trigger(Some(8_000));
        let started = run_loop(&provider, request, options);
        let (events, errors) = drive(started, |_, _| {}).await;
        assert!(errors.is_empty(), "{errors:?}");
        let result_at = events
            .iter()
            .position(|e| matches!(e, StreamEvent::ToolResult { .. }))
            .unwrap();
        let compact_at = events
            .iter()
            .position(|e| matches!(e, StreamEvent::Compacted { .. }))
            .unwrap();
        assert!(
            compact_at > result_at,
            "compaction runs after the tool result"
        );
        assert!(events.contains(&StreamEvent::Text("finished".into())));

        let reqs = provider.requests();
        assert_eq!(reqs.len(), 3);
        assert_eq!(reqs[0].messages.len(), 7);
        assert!(is_summary_request(&reqs[1]));
        let last = &reqs[2];
        assert!(relay_core::is_summary_message(&last.messages[0]));
        // The in-progress turn is kept verbatim, call and result together.
        assert_eq!(last.messages[1].text, "go");
        assert_eq!(
            last.messages.last().unwrap().tool_call_id.as_deref(),
            Some("c1")
        );
        assert_pairs_intact(last);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_turn_too_big_for_the_window_summarizes_into_itself_without_splitting_pairs() {
        // Two 16K-token tool results exceed the 23K ceiling of the local
        // model, so the first call and result must be summarized.
        let (dir, path) = temp_file("forced", &"w".repeat(70_000));
        let request = ChatRequest::new(local_model(), vec![text_message(Role::User, "go")]);
        let provider = Scripted::new(vec![
            tool_turn("c1", "read_file", serde_json::json!({"path": path.clone()})),
            tool_turn("c2", "read_file", serde_json::json!({"path": path})),
            vec![StreamEvent::Text("SUMMARY".into())],
            vec![StreamEvent::Text("finished".into())],
        ]);
        let started = run_loop(&provider, request, {
            let mut options = opts(AgentMode::Build, ToolApproval::All, 8);
            options.compaction = CompactionOptions::default().with_trigger(None);
            options
        });
        let (events, errors) = drive(started, |_, _| {}).await;
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(compacted(&events).len(), 1);
        assert!(events.contains(&StreamEvent::Text("finished".into())));
        let reqs = provider.requests();
        for request in &reqs {
            assert_pairs_intact(request);
        }
        let last = reqs.last().unwrap();
        assert!(relay_core::is_summary_message(&last.messages[0]));
        assert_eq!(
            last.messages.last().unwrap().tool_call_id.as_deref(),
            Some("c2")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn compaction_is_stored_and_used_by_the_next_turn_while_messages_remain() {
        use relay_core::{AppSettings, ChatMessage, ContentBlock, FrontEnd};
        let store =
            relay_store::Store::open_in_memory(&relay_store::DatabaseKey::new([7; 32])).unwrap();
        let model = claude();
        let id = store.create_conversation(&model.slug).unwrap();
        let body = "x".repeat(12_000);
        let mut stored = Vec::new();
        for turn in 0..6 {
            let message = if turn % 2 == 0 {
                ChatMessage::user(format!("question {turn} {body}"))
            } else {
                ChatMessage::assistant(
                    &model.slug,
                    vec![ContentBlock::text(format!("answer {turn} {body}"))],
                    None,
                )
            };
            store.append_message(&id, &message).unwrap();
            stored.push(message);
        }
        let latest_user = ChatMessage::user("latest question");
        store.append_message(&id, &latest_user).unwrap();
        stored.push(latest_user);

        let settings = AppSettings {
            compaction_trigger_tokens: Some(MIN_TRIGGER),
            ..AppSettings::default()
        };
        let prepared = crate::agent::prepare_request_compacting(
            &settings,
            &model,
            &stored,
            None,
            &[],
            &[],
            None,
            FrontEnd::Cli,
            false,
        );
        let provider = Scripted::new(vec![
            vec![StreamEvent::Text("STORED-SUMMARY".into())],
            vec![StreamEvent::Text("answer".into())],
        ]);
        let options = AgentOptions::from_settings(&settings).with_compaction(
            prepared
                .compaction
                .clone()
                .with_store(Some(store.clone()), Some(id.clone())),
        );
        let started = run_loop(&provider, prepared.request, options);
        let (events, errors) = drive(started, |_, _| {}).await;
        assert!(errors.is_empty(), "{errors:?}");
        let StreamEvent::Compacted {
            id: compaction_id,
            covers_through_message_id,
            ..
        } = compacted(&events)[0].clone()
        else {
            unreachable!()
        };

        // Stored, pointing at the last message before the latest question.
        let record = store.latest_compaction(&id).unwrap().unwrap();
        assert_eq!(record.id, *compaction_id);
        assert_eq!(record.summary, "STORED-SUMMARY");
        assert_eq!(record.covers_through_message_id, stored[5].id);
        assert_eq!(
            covers_through_message_id.as_deref(),
            Some(stored[5].id.as_str())
        );
        assert_eq!(record.model, model.slug);
        // Nothing was deleted.
        assert_eq!(store.messages(&id).unwrap().len(), 7);

        // The next turn starts from the summary plus what came after it.
        let all = store.messages(&id).unwrap();
        let next = crate::agent::prepare_request_compacting(
            &settings,
            &model,
            &all,
            Some(&record),
            &[],
            &[],
            None,
            FrontEnd::Cli,
            false,
        );
        let texts: Vec<&str> = next
            .request
            .messages
            .iter()
            .map(|m| m.text.as_str())
            .collect();
        assert_eq!(texts.len(), 2);
        assert!(texts[0].contains("STORED-SUMMARY"));
        assert_eq!(texts[1], "latest question");
        assert_eq!(next.compaction.ids, vec![None, Some(all[6].id.clone())]);
    }

    const MIN_TRIGGER: u32 = relay_core::MIN_COMPACTION_TRIGGER_TOKENS;

    #[tokio::test]
    async fn manual_compaction_works_below_the_trigger() {
        // Far below the 200K trigger, but older than the last turn.
        let request = history_request(claude(), 3, 200);
        let provider = Scripted::new(vec![vec![StreamEvent::Text("MANUAL-SUMMARY".into())]]);
        let mut request = request;
        let mut state = CompactionState::default();
        let options = CompactionOptions::default().with_trigger(Some(200_000));
        let result = crate::compaction::compact_now(
            &provider,
            &mut request,
            &mut state,
            &options,
            &CancellationToken::new(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!result.automatic);
        assert_eq!(result.summary, "MANUAL-SUMMARY");
        assert_eq!(result.summarized_messages, 6);
        assert_eq!(request.messages.len(), 2);
        assert_eq!(request.messages[1].text, "go");

        // A conversation with a single turn has nothing older to compact.
        let mut single = ChatRequest::new(claude(), vec![text_message(Role::User, "only")]);
        let nothing = crate::compaction::compact_now(
            &Scripted::default(),
            &mut single,
            &mut CompactionState::default(),
            &options,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(nothing.is_none());

        // And a manual request never falls back to dropping on failure.
        let failing = Scripted {
            fail_summaries: true,
            ..Scripted::default()
        };
        let mut again = history_request(claude(), 3, 200);
        let error = crate::compaction::compact_now(
            &failing,
            &mut again,
            &mut CompactionState::default(),
            &options,
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, crate::compaction::Failure::Error(_)));
        assert_eq!(again.messages.len(), 7);
    }

    #[tokio::test]
    async fn a_long_prefix_is_summarized_in_chunks_and_merged() {
        // About 480K estimated tokens: more than one 150K chunk.
        let mut request = history_request(claude(), 8, 30_000);
        let provider = Scripted::always(vec![StreamEvent::Text("PART".into())]);
        let mut state = CompactionState::default();
        let options = CompactionOptions::default().with_trigger(Some(200_000));
        let result = crate::compaction::compact_now(
            &provider,
            &mut request,
            &mut state,
            &options,
            &CancellationToken::new(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result.summary, "PART");
        let reqs = provider.requests();
        let chunk_calls = reqs
            .iter()
            .filter(|r| r.system_prompt() == Some(SUMMARIZER_SYSTEM))
            .count();
        let merge_calls = reqs
            .iter()
            .filter(|r| r.system_prompt() == Some(crate::compaction::MERGE_SYSTEM))
            .count();
        assert!(chunk_calls >= 2, "{chunk_calls}");
        assert!(merge_calls >= 1, "{merge_calls}");
        for call in &reqs {
            let tokens: u64 = call
                .messages
                .iter()
                .map(relay_core::estimate_request_message_tokens)
                .sum();
            assert!(tokens <= 160_000, "{tokens}");
        }
    }

    #[tokio::test]
    async fn provider_reported_usage_drives_the_trigger_over_the_character_estimate() {
        // The text is about 6K tokens, but the provider says the prompt was
        // 50K, which is what counts.
        let (dir, path) = temp_file("measured", "small");
        let request = history_request(claude(), 3, 1_000);
        let mut first = tool_turn("c1", "read_file", serde_json::json!({"path": path}));
        first.insert(
            0,
            StreamEvent::Usage(relay_core::Usage::new(50_000, 10, 0, 0)),
        );
        let provider = Scripted::new(vec![
            first,
            vec![StreamEvent::Text("SUMMARY".into())],
            vec![StreamEvent::Text("finished".into())],
        ]);
        let mut options = opts(AgentMode::Build, ToolApproval::All, 8);
        options.compaction = CompactionOptions::default().with_trigger(Some(8_000));
        let started = run_loop(&provider, request, options);
        let (events, errors) = drive(started, |_, _| {}).await;
        assert!(errors.is_empty(), "{errors:?}");
        let StreamEvent::Compacted { before_tokens, .. } = compacted(&events)[0] else {
            unreachable!()
        };
        assert!(*before_tokens >= 50_010, "{before_tokens}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn dense_history_options(turns: usize) -> AgentOptions {
        // The provider counted three times the trigger for what is a few
        // hundred characters-over-four tokens of text.
        let history = relay_core::CompactionHistory {
            messages: Vec::new(),
            ids: vec![None; turns * 2 + 1],
            measured: Some(relay_core::Measured {
                tokens: 24_000,
                covers: turns * 2,
            }),
        };
        let mut options = opts(AgentMode::Plan, ToolApproval::None, 8);
        options.compaction = CompactionOptions::default()
            .with_trigger(Some(8_000))
            .with_history(&history);
        options
    }

    #[tokio::test]
    async fn dense_text_over_the_trigger_compacts_even_when_chars_over_four_fits_the_tail() {
        // About 600 estimated tokens, under the 1,760-token tail target, but
        // measured at 24,000: three times the trigger.
        let request = history_request(claude(), 3, 100);
        let provider = Scripted::new(vec![
            vec![StreamEvent::Text("DENSE-SUMMARY".into())],
            vec![StreamEvent::Text("answer".into())],
        ]);
        let started = run_loop(&provider, request, dense_history_options(3));
        let (events, errors) = drive(started, |_, _| {}).await;
        assert!(errors.is_empty(), "{errors:?}");
        let found = compacted(&events);
        assert_eq!(found.len(), 1, "{events:?}");
        let StreamEvent::Compacted {
            before_tokens,
            after_tokens,
            ..
        } = found[0]
        else {
            unreachable!()
        };
        assert!(*before_tokens >= 24_000, "{before_tokens}");
        assert!(before_tokens > after_tokens);
        let reqs = provider.requests();
        assert!(is_summary_request(&reqs[0]));
        assert!(relay_core::is_summary_message(&reqs[1].messages[0]));
        assert_eq!(reqs[1].messages.last().unwrap().text, "go");
    }

    #[tokio::test]
    async fn over_the_trigger_with_no_planned_split_falls_back_to_the_smallest_tail() {
        // Even calibrated 4x, this history fits the tail target, so the
        // planner finds no split; the reported size is still far over the
        // trigger, so the last user message onward is kept instead.
        let request = history_request(claude(), 3, 20);
        let provider = Scripted::new(vec![
            vec![StreamEvent::Text("FALLBACK-SUMMARY".into())],
            vec![StreamEvent::Text("answer".into())],
        ]);
        let started = run_loop(&provider, request, dense_history_options(3));
        let (events, errors) = drive(started, |_, _| {}).await;
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(compacted(&events).len(), 1, "{events:?}");
        let main = &provider.requests()[1];
        assert_eq!(main.messages.len(), 2);
        assert_eq!(main.messages[1].text, "go");
    }
}
