//! Tool definitions available to the agent.

use serde::{Deserialize, Serialize};

/// Agent operating mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum AgentMode {
    #[default]
    Plan,
    Build,
}

impl AgentMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Build => "build",
        }
    }
    pub const fn label(self) -> &'static str {
        match self {
            Self::Plan => "Plan",
            Self::Build => "Build",
        }
    }
    pub fn allows_writes(self) -> bool {
        matches!(self, Self::Build)
    }
}

/// Auto-approval policy for tool execution in Build mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ToolApproval {
    /// Ask before every tool/command.
    #[default]
    None,
    /// Auto-approve read-only and non-destructive actions; ask for destructive ones.
    NonDestructive,
    /// Auto-approve everything (dangerous).
    All,
}

impl ToolApproval {
    pub const fn label(self) -> &'static str {
        match self {
            Self::None => "Auto-approve none",
            Self::NonDestructive => "Auto-approve non-destructive",
            Self::All => "Auto-approve all",
        }
    }
}

/// A tool the model may call.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "name", rename_all = "snake_case")]
pub enum Tool {
    ReadFile {
        path: String,
    },
    ListDir {
        path: String,
    },
    RunCommand {
        command: String,
    },
    WriteFile {
        path: String,
        content: String,
    },
    /// Delegate a subtask to another configured model/provider (including local).
    Delegate {
        model: String,
        prompt: String,
    },
}

impl Tool {
    pub fn name(&self) -> &'static str {
        match self {
            Tool::ReadFile { .. } => "read_file",
            Tool::ListDir { .. } => "list_dir",
            Tool::RunCommand { .. } => "run_command",
            Tool::WriteFile { .. } => "write_file",
            Tool::Delegate { .. } => "delegate",
        }
    }
    /// Tools available in the given mode.
    pub fn available(mode: AgentMode) -> Vec<&'static str> {
        match mode {
            // Plan is read-only for local filesystem/commands, but delegation is allowed.
            AgentMode::Plan => vec!["read_file", "list_dir", "delegate"],
            AgentMode::Build => vec![
                "read_file",
                "list_dir",
                "run_command",
                "write_file",
                "delegate",
            ],
        }
    }
}

/// Read-only commands that may be auto-approved (first word, lowercased).
const SAFE_COMMANDS: &[&str] = &[
    // POSIX
    "ls",
    "cat",
    "head",
    "tail",
    "grep",
    "rg",
    "find",
    "pwd",
    "echo",
    "whoami",
    "id",
    "uname",
    "which",
    "type",
    "stat",
    "file",
    "wc",
    "du",
    "df",
    "tree",
    "hostname",
    // PowerShell / cmd
    "dir",
    "get-childitem",
    "gci",
    "get-content",
    "gc",
    "get-location",
    "get-item",
    "gi",
    "get-itemproperty",
    "get-process",
    "gps",
    "get-service",
    "gsv",
    "get-date",
    "get-command",
    "gcm",
    "get-help",
    "help",
    "select-string",
    "sls",
    "measure-object",
    "measure",
    "test-path",
    "resolve-path",
    "get-filehash",
    "get-acl",
    "systeminfo",
    "ipconfig",
    "get-netipaddress",
    "get-netadapter",
    "get-volume",
    "get-disk",
    "get-computerinfo",
    "get-culture",
    "get-timezone",
    "ver",
    "where.exe",
    "more",
];

const FIND_DENIED: &[&str] = &[
    "-delete", "-exec", "-execdir", "-ok", "-okdir", "-fprint", "-fprint0", "-fprintf", "-fls",
];

const GIT_SAFE_SUBCOMMANDS: &[&str] = &[
    "status",
    "log",
    "diff",
    "show",
    "branch",
    "rev-parse",
    "describe",
    "ls-files",
    "remote",
];

const GIT_BRANCH_DENIED: &[&str] = &[
    "-d",
    "-D",
    "-m",
    "-M",
    "-c",
    "-C",
    "--delete",
    "--move",
    "--copy",
    "--set-upstream-to",
    "-u",
];

/// Heuristic: is a shell command read-only enough to auto-approve?
///
/// Deliberately strict: no shell metacharacters (chaining, pipes, redirects,
/// substitution), and the first word must be on an exact allowlist with
/// per-command argument checks. Anything else requires explicit approval.
pub fn is_command_nondestructive(cmd: &str) -> bool {
    let c = cmd.trim();
    if c.is_empty() {
        return false;
    }
    if c.chars()
        .any(|ch| matches!(ch, ';' | '&' | '|' | '`' | '$' | '>' | '<') || ch.is_control())
    {
        return false;
    }
    let words: Vec<&str> = c.split_whitespace().collect();
    let first = words[0].to_lowercase();
    let args = &words[1..];
    match first.as_str() {
        "find" => !args
            .iter()
            .any(|a| FIND_DENIED.contains(&a.to_lowercase().as_str())),
        "git" => {
            let Some(sub) = args.first() else {
                return false;
            };
            let rest = &args[1..];
            if !GIT_SAFE_SUBCOMMANDS.contains(sub) {
                return false;
            }
            if rest
                .iter()
                .any(|a| a.starts_with("--output") || a.starts_with("-o"))
            {
                return false;
            }
            match *sub {
                "branch" => !rest.iter().any(|a| {
                    GIT_BRANCH_DENIED.contains(a)
                        || a.starts_with("--set-upstream-to")
                        || a.starts_with("--delete")
                        || a.starts_with("--move")
                        || a.starts_with("--copy")
                }),
                "remote" => rest.is_empty() || rest == ["-v"],
                _ => true,
            }
        }
        "cargo" | "rustc" | "python" | "python3" | "node" | "pwsh" => args == ["--version"],
        "powershell" => args.len() == 1 && args[0].eq_ignore_ascii_case("-version"),
        other => SAFE_COMMANDS.contains(&other),
    }
}

/// Does this path point at credentials/secrets or escape via `..`?
pub fn is_sensitive_path(path: &str) -> bool {
    let p = path.to_lowercase().replace('\\', "/");
    // Relay's own data dir (encrypted DB, model downloads) on each platform.
    const RELAY_DATA: &[&str] = &[
        ".local/share/relay/",
        "application support/relay/",
        "appdata/roaming/relay/",
    ];
    let with_slash = format!("{p}/");
    if p.contains("..")
        || p.contains(".config/gcloud")
        || p.contains("/etc/shadow")
        || RELAY_DATA.iter().any(|d| with_slash.contains(d))
    {
        return true;
    }
    const DIRS: &[&str] = &[
        ".ssh",
        ".gnupg",
        ".aws",
        ".azure",
        ".kube",
        ".docker",
        ".netrc",
        ".npmrc",
        ".pypirc",
        ".git-credentials",
        ".password-store",
        "keychains",
    ];
    let mut comps = p.split('/').filter(|s| !s.is_empty()).peekable();
    let mut last = "";
    while let Some(comp) = comps.next() {
        if DIRS.contains(&comp) {
            return true;
        }
        if comps.peek().is_none() {
            last = comp;
        }
    }
    last.starts_with(".env")
        || last.ends_with("id_rsa")
        || last.ends_with("id_ed25519")
        || last.ends_with(".pem")
        || last.ends_with(".key")
}

/// Should this tool call be auto-approved given mode/policy?
///
/// `fetch_url` is never auto-approved (except by `ToolApproval::All`) because
/// the URL can carry exfiltrated data. Callers must prompt when this is false.
pub fn should_auto_approve(
    mode: AgentMode,
    policy: ToolApproval,
    name: &str,
    args: &serde_json::Value,
) -> bool {
    let path_ok = || {
        let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
        !is_sensitive_path(path)
    };
    match mode {
        AgentMode::Plan => match name {
            "read_file" | "list_dir" => path_ok(),
            "delegate" | "web_search" => true,
            _ => false,
        },
        AgentMode::Build => match policy {
            ToolApproval::All => true,
            ToolApproval::None => false,
            ToolApproval::NonDestructive => match name {
                "read_file" | "list_dir" => path_ok(),
                "web_search" => true,
                "run_command" => {
                    let cmd = args.get("command").and_then(|v| v.as_str()).unwrap_or("");
                    is_command_nondestructive(cmd)
                }
                _ => false,
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn command_heuristic() {
        let deny = [
            "",
            "   ",
            "python3 --version; python -c \"import os\"",
            "cat x | sh",
            "ls && rm -rf /",
            "ls & rm x",
            "echo `id`",
            "echo $(id)",
            "echo $HOME",
            "echo hi > f",
            "cat < f",
            "ls\nrm x",
            "ls\r\nrm x",
            "find . -delete",
            "find . -exec rm {} ;",
            "find . -execdir rm {} +",
            "find . -fprint out",
            "git branch -D x",
            "git branch --delete x",
            "git branch -m a b",
            "git branch --set-upstream-to=origin/x",
            "git diff --output=x",
            "git log -o x",
            "git push",
            "git remote add x y",
            "git",
            "lsblk",
            "idle",
            "env",
            "printenv",
            "python --version --foo",
            "python -c pass",
            "cargo --version x",
            "rm x",
            "curl http://x",
        ];
        for c in deny {
            assert!(!is_command_nondestructive(c), "should deny: {c:?}");
        }
        let allow = [
            "ls",
            "ls -la src",
            "cat Cargo.toml",
            "grep -rn foo .",
            "find . -name '*.rs'",
            "git status",
            "git log --oneline -5",
            "git diff HEAD~1",
            "git branch",
            "git branch -a",
            "git remote",
            "git remote -v",
            "cargo --version",
            "python3 --version",
            "node --version",
            "powershell -version",
            "Get-ChildItem -Recurse",
            "pwd",
            "  whoami  ",
        ];
        for c in allow {
            assert!(is_command_nondestructive(c), "should allow: {c:?}");
        }
    }

    #[test]
    fn sensitive_paths() {
        for p in [
            "/home/u/.ssh/id_rsa",
            "~/.aws/credentials",
            "C:\\Users\\u\\.ssh\\config",
            "/home/u/.config/gcloud/x",
            "/etc/shadow",
            "project/.env",
            "project/.env.local",
            "../secret",
            "a/b/server.pem",
            "a/tls.key",
            "/home/u/.local/share/relay/db",
            "/home/u/.npmrc",
            "/home/u/Library/Keychains/login.keychain",
            "keys/id_ed25519",
        ] {
            assert!(is_sensitive_path(p), "should be sensitive: {p}");
        }
        for p in [
            "src/main.rs",
            "/home/u/project/README.md",
            "/home/user/relay/crates/relay-core/src/tool.rs",
            "C:\\Users\\u\\AppData\\Roaming\\relay-notes\\a.txt",
            ".",
            "docs/environment.md",
        ] {
            assert!(!is_sensitive_path(p), "should not be sensitive: {p}");
        }
    }

    #[test]
    fn auto_approve_policy() {
        let ok = json!({"path": "src/lib.rs"});
        let bad = json!({"path": "/home/u/.ssh/id_rsa"});
        let url = json!({"url": "https://example.com"});
        for mode in [AgentMode::Plan, AgentMode::Build] {
            assert!(!should_auto_approve(
                mode,
                ToolApproval::NonDestructive,
                "fetch_url",
                &url
            ));
            assert!(!should_auto_approve(
                mode,
                ToolApproval::None,
                "fetch_url",
                &url
            ));
        }
        assert!(should_auto_approve(
            AgentMode::Build,
            ToolApproval::All,
            "fetch_url",
            &url
        ));
        assert!(should_auto_approve(
            AgentMode::Plan,
            ToolApproval::None,
            "read_file",
            &ok
        ));
        assert!(!should_auto_approve(
            AgentMode::Plan,
            ToolApproval::None,
            "read_file",
            &bad
        ));
        assert!(should_auto_approve(
            AgentMode::Build,
            ToolApproval::NonDestructive,
            "list_dir",
            &ok
        ));
        assert!(!should_auto_approve(
            AgentMode::Build,
            ToolApproval::NonDestructive,
            "list_dir",
            &bad
        ));
        assert!(should_auto_approve(
            AgentMode::Build,
            ToolApproval::NonDestructive,
            "run_command",
            &json!({"command": "git status"})
        ));
        assert!(!should_auto_approve(
            AgentMode::Build,
            ToolApproval::NonDestructive,
            "run_command",
            &json!({"command": "ls; rm x"})
        ));
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResult {
    pub call_id: String,
    pub output: String,
    pub is_error: bool,
}

/// Configuration for an external MCP (Model Context Protocol) server launched over stdio.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct McpServerConfig {
    /// Friendly name used as a prefix for its tools.
    pub name: String,
    /// Executable to spawn.
    pub command: String,
    /// Arguments passed to the executable.
    #[serde(default)]
    pub args: Vec<String>,
    /// Environment variables (KEY=VALUE).
    #[serde(default)]
    pub env: Vec<String>,
}

/// JSON-schema description of a callable tool.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

/// Build the minimal tool specs available in Chat mode (web search only).
pub fn chat_tool_specs() -> Vec<ToolSpec> {
    vec![web_search_spec(), fetch_url_spec()]
}

/// Build the list of tool specs for the given agent mode (Work mode).
pub fn tool_specs(mode: AgentMode) -> Vec<ToolSpec> {
    let mut specs = vec![
        ToolSpec {
            name: "read_file".into(),
            description: "Read the contents of a file on the user's machine (read-only). Optionally pass `offset` (1-based start line) and/or `limit` (max number of lines) to read only a slice of a large file; a header with the total line count is then included. Very large outputs are truncated.".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type":"string","description":"Absolute or relative file path"},
                    "offset": {"type":"integer","minimum":1,"description":"Optional 1-based line number to start reading from"},
                    "limit": {"type":"integer","minimum":1,"description":"Optional maximum number of lines to return"}
                },
                "required": ["path"]
            }),
        },
        ToolSpec {
            name: "list_dir".into(),
            description: "List entries in a directory (read-only).".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "path": {"type":"string","description":"Directory path"} },
                "required": ["path"]
            }),
        },
        web_search_spec(),
        fetch_url_spec(),
    ];
    if mode.allows_writes() {
        specs.push(ToolSpec {
            name: "run_command".into(),
            description: "Run a shell command and return its output. Uses PowerShell on Windows and zsh/bash on macOS/Linux. Times out after 120 seconds by default (override with `timeout_secs`, 1-600) and output is truncated if very large. Requires user approval unless auto-approved.".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "command": {"type":"string","description":"Shell command to execute (PowerShell syntax on Windows)"},
                    "timeout_secs": {"type":"integer","minimum":1,"maximum":600,"description":"Optional timeout in seconds (default 120, max 600)"}
                },
                "required": ["command"]
            }),
        });
        specs.push(ToolSpec {
            name: "write_file".into(),
            description: "Write text content to a file (creates or overwrites). Requires user approval unless auto-approved.".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type":"string"},
                    "content": {"type":"string"}
                },
                "required": ["path","content"]
            }),
        });
    }
    specs.push(ToolSpec {
        name: "delegate".into(),
        description: "Delegate a subtask to another configured model/provider and return its response. Use a model slug (e.g. 'gemini-2.5-pro', 'claude-sonnet-4', 'gpt-4o', 'ollama/<model>', 'local/<model>') or 'ollama'/'local' to use the configured default local model. Works with cloud and local models that are configured/available.".into(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "model": {"type":"string","description":"Target model slug/name/provider alias"},
                "prompt": {"type":"string","description":"Subtask instructions/prompt for the delegated model"}
            },
            "required": ["model","prompt"]
        }),
    });
    specs
}

fn web_search_spec() -> ToolSpec {
    ToolSpec {
        name: "web_search".into(),
        description: "Search the web (DuckDuckGo) and return titles, URLs, and snippets. Use for current information.".into(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "query": {"type":"string","description":"Search query"},
                "max_results": {"type":"integer","description":"Number of results (default 5, max 10)"}
            },
            "required": ["query"]
        }),
    }
}

fn fetch_url_spec() -> ToolSpec {
    ToolSpec {
        name: "fetch_url".into(),
        description:
            "Fetch a web page and return its text content (HTML stripped). Use to read a result."
                .into(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "url": {"type":"string","description":"http(s) URL to fetch"}
            },
            "required": ["url"]
        }),
    }
}
