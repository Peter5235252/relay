//! Minimal MCP (Model Context Protocol) client over stdio.
//!
//! Spawns configured servers, performs the JSON-RPC `initialize` handshake,
//! discovers their tools, and routes `tools/call` requests.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use relay_core::McpServerConfig;

#[derive(Clone, Debug)]
pub struct McpTool {
    pub server: String,
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

impl Drop for McpServer {
    fn drop(&mut self) {
        if let Ok(mut g) = self.child.lock()
            && let Some(mut c) = g.take()
        {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// How long one request waits for the server's answer.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

pub struct McpServer {
    name: String,
    child: Mutex<Option<Child>>,
    stdin: Mutex<Option<std::process::ChildStdin>>,
    pending: Arc<Mutex<HashMap<u64, mpsc::SyncSender<Value>>>>,
    next_id: AtomicU64,
}

impl McpServer {
    pub fn start(config: &McpServerConfig) -> Result<Arc<Self>, String> {
        // Honor PATHEXT on Windows so commands like `npx` and `uvx` resolve to
        // their .cmd/.bat shims instead of failing with "not found".
        let program = relay_core::platform::resolve_program(&config.command)
            .unwrap_or_else(|| std::path::PathBuf::from(&config.command));
        let mut cmd = Command::new(&program);
        cmd.args(&config.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        for kv in &config.env {
            if let Some((k, v)) = kv.split_once('=') {
                cmd.env(k, v);
            }
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("spawn {}: {e}", config.command))?;
        let stdin = child.stdin.take().ok_or("no stdin")?;
        let stdout = child.stdout.take().ok_or("no stdout")?;

        let server = Arc::new(Self {
            name: config.name.clone(),
            child: Mutex::new(Some(child)),
            stdin: Mutex::new(Some(stdin)),
            pending: Arc::new(Mutex::new(HashMap::new())),
            next_id: AtomicU64::new(1),
        });

        // Reader thread dispatches responses.
        let pending = server.pending.clone();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                let line = line.trim().to_owned();
                if line.is_empty() {
                    continue;
                }
                if let Ok(v) = serde_json::from_str::<Value>(&line)
                    && let Some(id) = v.get("id").and_then(|x| x.as_u64())
                    && let Some(tx) = pending.lock().ok().and_then(|mut m| m.remove(&id))
                {
                    let _ = tx.send(v);
                }
            }
            // The server closed its stdout: wake every waiting request now
            // instead of letting each run into its timeout.
            if let Ok(mut map) = pending.lock() {
                map.clear();
            }
        });

        Ok(server)
    }

    fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::sync_channel(1);
        self.pending
            .lock()
            .map_err(|e| e.to_string())?
            .insert(id, tx);
        let msg = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        {
            let mut g = self.stdin.lock().map_err(|e| e.to_string())?;
            let stdin = g.as_mut().ok_or("stdin closed")?;
            writeln!(stdin, "{msg}").map_err(|e| e.to_string())?;
            stdin.flush().map_err(|e| e.to_string())?;
        }
        // Block on the response, giving up after the request timeout.
        let resp = tokio::task::block_in_place(|| rx.recv_timeout(REQUEST_TIMEOUT));
        let resp = match resp {
            Ok(v) => v,
            Err(RecvTimeoutError::Timeout) => {
                if let Ok(mut map) = self.pending.lock() {
                    map.remove(&id);
                }
                return Err("timeout".to_owned());
            }
            Err(RecvTimeoutError::Disconnected) => return Err("closed".to_owned()),
        };
        if let Some(err) = resp.get("error") {
            return Err(err.to_string());
        }
        Ok(resp.get("result").cloned().unwrap_or(Value::Null))
    }

    pub fn initialize(&self) -> Result<(), String> {
        let _ = self.request(
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name":"relay","version":"0.1.8"}
            }),
        )?;
        // Send initialized notification (no response expected).
        let msg = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
        if let Ok(mut g) = self.stdin.lock()
            && let Some(stdin) = g.as_mut()
        {
            let _ = writeln!(stdin, "{msg}");
            let _ = stdin.flush();
        }
        Ok(())
    }

    pub fn list_tools(&self) -> Result<Vec<McpTool>, String> {
        let res = self.request("tools/list", json!({}))?;
        let mut out = Vec::new();
        if let Some(tools) = res.get("tools").and_then(|t| t.as_array()) {
            for t in tools {
                let name = t
                    .get("name")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_owned();
                let desc = t
                    .get("description")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_owned();
                let params = t
                    .get("inputSchema")
                    .cloned()
                    .unwrap_or(json!({"type":"object"}));
                out.push(McpTool {
                    server: self.name.clone(),
                    name,
                    description: desc,
                    parameters: params,
                });
            }
        }
        Ok(out)
    }

    pub fn call_tool(&self, tool: &str, args: Value) -> Result<String, String> {
        let res = self.request("tools/call", json!({"name":tool,"arguments":args}))?;
        // Extract text content.
        if let Some(content) = res.get("content").and_then(|c| c.as_array()) {
            let mut s = String::new();
            for c in content {
                if let Some(t) = c.get("text").and_then(|x| x.as_str()) {
                    s.push_str(t);
                    s.push('\n');
                }
            }
            if !s.is_empty() {
                return Ok(s);
            }
        }
        Ok(res.to_string())
    }
}

#[derive(Default)]
pub struct McpRegistry {
    pub servers: Vec<(McpServerConfig, Arc<McpServer>)>,
    pub tools: Vec<McpTool>,
}

/// Start one configured server and discover its tools. `None` when the config
/// is blank or the server fails to start, initialize, or is unusable.
fn start_one(c: &McpServerConfig) -> Option<(Arc<McpServer>, Vec<McpTool>)> {
    if c.command.trim().is_empty() {
        return None;
    }
    let srv = match McpServer::start(c) {
        Ok(srv) => srv,
        Err(e) => {
            eprintln!("MCP {} start failed: {e}", c.name);
            return None;
        }
    };
    if let Err(e) = srv.initialize() {
        eprintln!("MCP {} init failed: {e}", c.name);
        return None;
    }
    let tools = srv.list_tools().unwrap_or_else(|e| {
        eprintln!("MCP {} list_tools failed: {e}", c.name);
        Vec::new()
    });
    Some((srv, tools))
}

impl McpRegistry {
    /// Start every server, concurrently, and wait for all of them. Servers and
    /// tools keep the order of `configs`.
    pub fn load(configs: &[McpServerConfig]) -> Self {
        let started: Vec<Option<(Arc<McpServer>, Vec<McpTool>)>> = std::thread::scope(|scope| {
            let handles: Vec<_> = configs
                .iter()
                .map(|c| scope.spawn(move || start_one(c)))
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().ok().flatten())
                .collect()
        });
        let mut registry = Self::default();
        for (c, started) in configs.iter().zip(started) {
            if let Some((srv, tools)) = started {
                registry.tools.extend(tools);
                registry.servers.push((c.clone(), srv));
            }
        }
        registry
    }

    pub fn tool_specs(&self) -> Vec<relay_core::ToolSpec> {
        self.tools
            .iter()
            .map(|t| relay_core::ToolSpec {
                name: format!("mcp__{}__{}", t.server, t.name),
                description: format!("[MCP:{}] {}", t.server, t.description),
                parameters: t.parameters.clone(),
            })
            .collect()
    }

    pub fn call(&self, prefixed: &str, args: Value) -> String {
        // prefixed: mcp__<server>__<tool>
        let rest = prefixed.trim_start_matches("mcp__");
        let mut parts = rest.splitn(2, "__");
        let server_name = parts.next().unwrap_or("");
        let tool_name = parts.next().unwrap_or("");
        for (cfg, srv) in &self.servers {
            if cfg.name == server_name {
                return srv
                    .call_tool(tool_name, args)
                    .unwrap_or_else(|e| format!("error: {e}"));
            }
        }
        "error: MCP server not found".to_owned()
    }
}

// Global registry.
struct Global {
    /// Bumped on every (re)initialization so a slow start from an earlier
    /// configuration never lands in the current registry.
    generation: u64,
    /// Server names in configuration order, for a stable tool order.
    order: Vec<String>,
    registry: McpRegistry,
}

static REGISTRY: std::sync::OnceLock<Mutex<Global>> = std::sync::OnceLock::new();

fn global() -> &'static Mutex<Global> {
    REGISTRY.get_or_init(|| {
        Mutex::new(Global {
            generation: 0,
            order: Vec::new(),
            registry: McpRegistry::default(),
        })
    })
}

/// Replace the global registry with `configs`' servers, started concurrently,
/// and return once all of them are ready (or have failed).
pub fn init_global(configs: &[McpServerConfig]) {
    let registry = McpRegistry::load(configs);
    let order = configs.iter().map(|c| c.name.clone()).collect();
    let old = if let Ok(mut g) = global().lock() {
        g.generation += 1;
        g.order = order;
        std::mem::replace(&mut g.registry, registry)
    } else {
        return;
    };
    // Stops the replaced servers outside the lock.
    drop(old);
}

/// Replace the global registry with `configs`' servers without waiting. Each
/// server starts on its own thread and its tools become visible to
/// [`global_tools`] as soon as it is ready; nothing blocks the caller.
pub fn init_global_background(configs: &[McpServerConfig]) {
    let (generation, old) = {
        let Ok(mut g) = global().lock() else {
            return;
        };
        g.generation += 1;
        g.order = configs.iter().map(|c| c.name.clone()).collect();
        (g.generation, std::mem::take(&mut g.registry))
    };
    drop(old);
    for config in configs.iter().filter(|c| !c.command.trim().is_empty()) {
        let config = config.clone();
        std::thread::spawn(move || {
            let Some((srv, tools)) = start_one(&config) else {
                return;
            };
            let Ok(mut g) = global().lock() else {
                return;
            };
            if g.generation != generation {
                // Superseded while starting; dropping `srv` stops the process.
                return;
            }
            g.registry.tools.extend(tools);
            g.registry.servers.push((config, srv));
            let order = g.order.clone();
            let rank = |name: &str| order.iter().position(|n| n == name).unwrap_or(usize::MAX);
            g.registry.tools.sort_by_key(|t| rank(&t.server));
            g.registry.servers.sort_by_key(|(c, _)| rank(&c.name));
        });
    }
}

pub fn global_tools() -> Vec<relay_core::ToolSpec> {
    global()
        .lock()
        .map(|g| g.registry.tool_specs())
        .unwrap_or_default()
}

pub fn global_call(name: &str, args: Value) -> Option<String> {
    // Resolve the server under the lock, then call without holding it so a
    // slow tool never blocks tool discovery or other calls.
    let rest = name.trim_start_matches("mcp__");
    let server_name = rest.split("__").next().unwrap_or("");
    let server = {
        let g = global().lock().ok()?;
        g.registry
            .servers
            .iter()
            .find(|(cfg, _)| cfg.name == server_name)
            .map(|(_, srv)| srv.clone())
    };
    Some(match server {
        Some(srv) => {
            let tool_name = rest.split_once("__").map_or("", |(_, tool)| tool);
            srv.call_tool(tool_name, args)
                .unwrap_or_else(|e| format!("error: {e}"))
        }
        None => "error: MCP server not found".to_owned(),
    })
}
