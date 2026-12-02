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
    EditFile {
        path: String,
        old_string: String,
        new_string: String,
        #[serde(default)]
        replace_all: bool,
    },
    Grep {
        pattern: String,
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        glob: Option<String>,
        #[serde(default)]
        case_insensitive: bool,
        #[serde(default)]
        max_results: Option<u32>,
    },
    Glob {
        pattern: String,
        #[serde(default)]
        path: Option<String>,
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
            Tool::EditFile { .. } => "edit_file",
            Tool::Grep { .. } => "grep",
            Tool::Glob { .. } => "glob",
            Tool::Delegate { .. } => "delegate",
        }
    }
    /// Tools available in the given mode.
    pub fn available(mode: AgentMode) -> Vec<&'static str> {
        match mode {
            // Plan is read-only for local filesystem/commands, but delegation is allowed.
            AgentMode::Plan => vec!["read_file", "list_dir", "grep", "glob", "delegate"],
            AgentMode::Build => vec![
                "read_file",
                "list_dir",
                "grep",
                "glob",
                "run_command",
                "write_file",
                "edit_file",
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

/// Does a command argument look like a path that can leave the working
/// directory: absolute (`/x`, `C:\x`, `\\server`), home-relative (`~`), or
/// containing a `..` component? Also checks the value of `--flag=value`.
fn arg_leaves_workspace(arg: &str) -> bool {
    let strip = |s: &str| s.trim_matches(|c| c == '\'' || c == '"').to_owned();
    let mut candidates = vec![strip(arg)];
    if let Some((_, value)) = arg.split_once('=') {
        candidates.push(strip(value));
    }
    candidates.iter().any(|a| {
        let bytes = a.as_bytes();
        a.starts_with('/')
            || a.starts_with('\\')
            || a.starts_with('~')
            || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
            || a.split(['/', '\\']).any(|part| part == "..")
    })
}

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
    if args.iter().any(|a| arg_leaves_workspace(a)) {
        return false;
    }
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
///
/// With a `workspace`, a filesystem call whose path resolves outside the root
/// is never auto-approved in Plan mode or under `None`/`NonDestructive`;
/// under `ToolApproval::All` reads are approved even when outside (sensitive
/// paths still prompt).
pub fn should_auto_approve(
    mode: AgentMode,
    policy: ToolApproval,
    name: &str,
    args: &serde_json::Value,
    workspace: Option<&crate::Workspace>,
) -> bool {
    // Memory tools touch only Relay's own database, every change is reported
    // to the user and reversible, so they never prompt in any mode or policy.
    if is_memory_tool(name) {
        return true;
    }
    // `ToolApproval::All` means all, in Plan mode too.
    let inside =
        |path: &str| policy == ToolApproval::All || workspace.is_none_or(|ws| ws.contains(path));
    let path_ok = || {
        let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
        !is_sensitive_path(path) && (path.trim().is_empty() || inside(path.trim()))
    };
    // grep/glob search a directory tree; `path` defaults to ".". The walk
    // itself also skips sensitive entries, but an explicitly sensitive root
    // must still go through a prompt.
    let search_ok = || {
        let path = args
            .get("path")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .unwrap_or(".");
        !is_sensitive_path(path) && inside(path)
    };
    match mode {
        AgentMode::Plan => match name {
            "read_file" | "list_dir" => path_ok(),
            "grep" | "glob" => search_ok(),
            "delegate" | "web_search" => true,
            _ => false,
        },
        AgentMode::Build => match policy {
            ToolApproval::All => true,
            ToolApproval::None => false,
            ToolApproval::NonDestructive => match name {
                "read_file" | "list_dir" => path_ok(),
                "grep" | "glob" => search_ok(),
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
            "cat /etc/hosts",
            "ls /",
            "ls ~",
            "ls ~/x",
            "cat ../secret",
            "ls src/../..",
            "ls ..\\x",
            "cat C:\\Users\\u\\x",
            "cat c:/x",
            "cat \\\\server\\share\\x",
            "grep -r foo '/etc'",
            "grep --file=/etc/passwd x",
            "find /tmp -name x",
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
    fn memory_tools_are_separate_and_auto_approved() {
        let specs = memory_tool_specs();
        let names: Vec<_> = specs.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "memory_save",
                "memory_update",
                "memory_forget",
                "memory_search"
            ]
        );
        for spec in &specs {
            assert!(is_memory_tool(&spec.name));
            assert_eq!(spec.parameters["type"], "object");
        }
        assert_eq!(specs[0].parameters["required"], json!(["content"]));
        assert!(specs[0].description.contains("secrets"));
        assert!(!is_memory_tool("read_file") && !is_memory_tool("memory"));
        for mode in [AgentMode::Plan, AgentMode::Build] {
            assert!(
                tool_specs(mode).iter().all(|s| !is_memory_tool(&s.name)),
                "memory tools are appended by the engine, not tool_specs"
            );
            assert!(!Tool::available(mode).iter().any(|n| is_memory_tool(n)));
            for policy in [
                ToolApproval::None,
                ToolApproval::NonDestructive,
                ToolApproval::All,
            ] {
                for spec in &specs {
                    assert!(
                        should_auto_approve(mode, policy, &spec.name, &json!({}), None),
                        "{} in {mode:?}/{policy:?}",
                        spec.name
                    );
                }
            }
        }
    }

    #[test]
    fn new_tools_are_registered_per_mode() {
        let plan = Tool::available(AgentMode::Plan);
        assert!(plan.contains(&"grep") && plan.contains(&"glob"));
        assert!(!plan.contains(&"edit_file"));
        let build = Tool::available(AgentMode::Build);
        assert!(build.contains(&"edit_file") && build.contains(&"grep"));
        let names = |m| {
            tool_specs(m)
                .into_iter()
                .map(|s| s.name)
                .collect::<Vec<_>>()
        };
        let plan = names(AgentMode::Plan);
        assert!(plan.contains(&"grep".to_owned()) && plan.contains(&"glob".to_owned()));
        assert!(!plan.contains(&"edit_file".to_owned()));
        let build = names(AgentMode::Build);
        assert!(build.contains(&"edit_file".to_owned()));
    }

    #[test]
    fn auto_approve_search_and_edit_tools() {
        let ok = json!({"pattern": "x", "path": "src"});
        let bad = json!({"pattern": "x", "path": "/home/u/.ssh"});
        let none = json!({"pattern": "x"});
        let empty = json!({"pattern": "x", "path": "  "});
        for tool in ["grep", "glob"] {
            for (mode, policy) in [
                (AgentMode::Plan, ToolApproval::None),
                (AgentMode::Build, ToolApproval::NonDestructive),
            ] {
                assert!(
                    should_auto_approve(mode, policy, tool, &ok, None),
                    "{tool} ok"
                );
                assert!(
                    should_auto_approve(mode, policy, tool, &none, None),
                    "{tool} default path"
                );
                assert!(
                    should_auto_approve(mode, policy, tool, &empty, None),
                    "{tool} empty path"
                );
                assert!(
                    !should_auto_approve(mode, policy, tool, &bad, None),
                    "{tool} sensitive"
                );
            }
            assert!(!should_auto_approve(
                AgentMode::Build,
                ToolApproval::None,
                tool,
                &ok,
                None
            ));
        }
        let edit = json!({"path": "a.txt", "old_string": "a", "new_string": "b"});
        for policy in [ToolApproval::None, ToolApproval::NonDestructive] {
            assert!(!should_auto_approve(
                AgentMode::Build,
                policy,
                "edit_file",
                &edit,
                None
            ));
            assert!(!should_auto_approve(
                AgentMode::Build,
                policy,
                "write_file",
                &edit,
                None
            ));
        }
        assert!(!should_auto_approve(
            AgentMode::Plan,
            ToolApproval::All,
            "edit_file",
            &edit,
            None
        ));
        assert!(should_auto_approve(
            AgentMode::Build,
            ToolApproval::All,
            "edit_file",
            &edit,
            None
        ));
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
                &url,
                None
            ));
            assert!(!should_auto_approve(
                mode,
                ToolApproval::None,
                "fetch_url",
                &url,
                None
            ));
        }
        assert!(should_auto_approve(
            AgentMode::Build,
            ToolApproval::All,
            "fetch_url",
            &url,
            None
        ));
        assert!(should_auto_approve(
            AgentMode::Plan,
            ToolApproval::None,
            "read_file",
            &ok,
            None
        ));
        assert!(!should_auto_approve(
            AgentMode::Plan,
            ToolApproval::None,
            "read_file",
            &bad,
            None
        ));
        assert!(should_auto_approve(
            AgentMode::Build,
            ToolApproval::NonDestructive,
            "list_dir",
            &ok,
            None
        ));
        assert!(!should_auto_approve(
            AgentMode::Build,
            ToolApproval::NonDestructive,
            "list_dir",
            &bad,
            None
        ));
        assert!(should_auto_approve(
            AgentMode::Build,
            ToolApproval::NonDestructive,
            "run_command",
            &json!({"command": "git status"}),
            None
        ));
        assert!(!should_auto_approve(
            AgentMode::Build,
            ToolApproval::NonDestructive,
            "run_command",
            &json!({"command": "ls; rm x"}),
            None
        ));
    }

    fn test_ws() -> (tempfile::TempDir, crate::Workspace) {
        let dir = tempfile::Builder::new()
            .prefix("relay-ap")
            .tempdir()
            .unwrap();
        let ws = crate::Workspace::new(dir.path()).unwrap();
        (dir, ws)
    }

    #[test]
    fn out_of_root_paths_need_approval_except_under_all() {
        let (dir, ws) = test_ws();
        let outside = dir.path().parent().unwrap().to_str().unwrap().to_owned();
        let inside_args = json!({"path": "src/main.rs"});
        let abs_args = json!({"path": outside});
        let dotdot_args = json!({"path": "sub/../../x"});
        let ws = Some(&ws);
        for tool in ["read_file", "list_dir", "grep", "glob"] {
            // In-root behavior is unchanged.
            assert!(should_auto_approve(
                AgentMode::Plan,
                ToolApproval::None,
                tool,
                &inside_args,
                ws
            ));
            assert!(should_auto_approve(
                AgentMode::Build,
                ToolApproval::NonDestructive,
                tool,
                &inside_args,
                ws
            ));
            for args in [&abs_args, &dotdot_args] {
                assert!(!should_auto_approve(
                    AgentMode::Plan,
                    ToolApproval::None,
                    tool,
                    args,
                    ws
                ));
                for policy in [ToolApproval::None, ToolApproval::NonDestructive] {
                    assert!(
                        !should_auto_approve(AgentMode::Build, policy, tool, args, ws),
                        "{tool} {args}"
                    );
                }
                assert!(should_auto_approve(
                    AgentMode::Build,
                    ToolApproval::All,
                    tool,
                    args,
                    ws
                ));
                // Plan + All approves out-of-root reads, unless the path is
                // sensitive on its own (`..` always is).
                assert_eq!(
                    should_auto_approve(AgentMode::Plan, ToolApproval::All, tool, args, ws),
                    !is_sensitive_path(args["path"].as_str().unwrap()),
                    "{tool} {args}"
                );
                // Without a workspace nothing changes.
                assert!(
                    should_auto_approve(
                        AgentMode::Build,
                        ToolApproval::NonDestructive,
                        tool,
                        &abs_args,
                        None
                    ) || is_sensitive_path(abs_args["path"].as_str().unwrap())
                );
            }
        }
        for tool in ["write_file", "edit_file"] {
            for policy in [ToolApproval::None, ToolApproval::NonDestructive] {
                assert!(!should_auto_approve(
                    AgentMode::Build,
                    policy,
                    tool,
                    &abs_args,
                    ws
                ));
            }
            assert!(should_auto_approve(
                AgentMode::Build,
                ToolApproval::All,
                tool,
                &abs_args,
                ws
            ));
        }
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

/// Build the list of tool specs for the given agent mode.
pub fn tool_specs(mode: AgentMode) -> Vec<ToolSpec> {
    let mut specs = vec![
        ToolSpec {
            name: "read_file".into(),
            description: "Read the contents of a file on the user's machine (read-only). Relative paths resolve against the workspace root; a path outside it needs user approval. Optionally pass `offset` (1-based start line) and/or `limit` (max number of lines) to read only a slice of a large file; a header with the total line count is then included. Very large outputs are truncated.".into(),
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
            description: "List entries in a directory (read-only). Relative paths resolve against the workspace root; a path outside it needs user approval.".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "path": {"type":"string","description":"Directory path"} },
                "required": ["path"]
            }),
        },
        ToolSpec {
            name: "grep".into(),
            description: "Search file contents with a Rust regex (read-only). Prefer this over run_command with grep/rg. Relative paths resolve against the workspace root; searching outside it needs user approval. Respects .gitignore, skips hidden files, binary files and files over 2 MB, and never searches credential files. Returns lines as `path:line_number: text`.".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "pattern": {"type":"string","description":"Regular expression (Rust regex syntax)"},
                    "path": {"type":"string","description":"File or directory to search (default \".\")"},
                    "glob": {"type":"string","description":"Only search files whose name matches this glob, e.g. \"*.rs\""},
                    "case_insensitive": {"type":"boolean","description":"Match case-insensitively (default false)"},
                    "max_results": {"type":"integer","minimum":1,"maximum":1000,"description":"Maximum matching lines to return (default 100, max 1000)"}
                },
                "required": ["pattern"]
            }),
        },
        ToolSpec {
            name: "glob".into(),
            description: "Find files by glob pattern such as \"**/*.rs\" (read-only). Prefer this over run_command with find/ls. Relative paths resolve against the workspace root; searching outside it needs user approval. Respects .gitignore, skips hidden files and credential files. Returns sorted paths relative to the search root (at most 500).".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "pattern": {"type":"string","description":"Glob pattern, e.g. \"**/*.rs\" or \"src/*.toml\""},
                    "path": {"type":"string","description":"Root directory to search (default \".\")"}
                },
                "required": ["pattern"]
            }),
        },
        web_search_spec(),
        fetch_url_spec(),
    ];
    if mode.allows_writes() {
        specs.push(ToolSpec {
            name: "run_command".into(),
            description: "Run a shell command in the workspace root and return its output. Uses PowerShell on Windows and zsh/bash on macOS/Linux. Times out after 120 seconds by default (override with `timeout_secs`, 1-600) and output is truncated if very large. Requires user approval unless auto-approved.".into(),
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
            name: "edit_file".into(),
            description: "Edit an existing text file by replacing `old_string` with `new_string`. Prefer this over write_file when changing an existing file. `old_string` must match the file exactly (including whitespace) and occur exactly once, so include enough surrounding context to be unique, unless `replace_all` is true. Relative paths resolve against the workspace root; a path outside it needs user approval. Requires user approval unless auto-approved.".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type":"string","description":"Path of the file to edit"},
                    "old_string": {"type":"string","description":"Exact text to replace (non-empty)"},
                    "new_string": {"type":"string","description":"Replacement text (must differ from old_string)"},
                    "replace_all": {"type":"boolean","description":"Replace every occurrence instead of requiring a unique match (default false)"}
                },
                "required": ["path","old_string","new_string"]
            }),
        });
        specs.push(ToolSpec {
            name: "write_file".into(),
            description: "Write text content to a file (creates or overwrites the whole file). To change part of an existing file prefer edit_file, which is safer and cheaper. Relative paths resolve against the workspace root; a path outside it needs user approval. Requires user approval unless auto-approved.".into(),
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
        description: format!(
            "Delegate one self-contained task to a sub-agent running on another configured model/provider. The sub-agent has the same tools as you except `delegate`, runs in the same mode and workspace, and its tool calls still need the user's approval under the same policy. It sees no conversation, so put everything it needs in `prompt`. It returns its final report, preceded by a short log of the tool calls it made. Use a model slug (e.g. {}, 'ollama/<model>', 'local/<model>') or 'ollama'/'local' for the configured default local model. Works with cloud and local models that are configured and available.",
            delegate_example_slugs()
        ),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "model": {"type":"string","description":"Target model slug/name/provider alias"},
                "prompt": {"type":"string","description":"Self-contained task for the sub-agent, with all the context it needs"}
            },
            "required": ["model","prompt"]
        }),
    });
    specs
}

/// Names of the memory tools (see [`memory_tool_specs`]).
const MEMORY_TOOLS: [&str; 4] = [
    "memory_save",
    "memory_update",
    "memory_forget",
    "memory_search",
];

/// Is `name` one of the memory tools?
pub fn is_memory_tool(name: &str) -> bool {
    MEMORY_TOOLS.contains(&name)
}

/// Specs for the memory tools. They are not part of [`tool_specs`]: the engine
/// adds them only when a memory store is available. They work in both Plan and
/// Build mode because they touch Relay's own database, not the user's files.
pub fn memory_tool_specs() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: "memory_save".into(),
            description: "Save a durable memory that Relay will show you in future sessions. Save only facts and preferences that stay useful across conversations (how the user likes things done, facts about them or their setup, lasting project conventions). Never save secrets such as passwords, API keys or tokens, and do not save one-off task details or things that are obvious from the workspace. Keep each memory to one short sentence or two. Before saving, use memory_search to check whether a similar memory exists and prefer memory_update over creating a duplicate. The user is told about every saved memory and can undo it.".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "content": {"type":"string","description":"The fact or preference to remember, stated briefly and self-contained"},
                    "kind": {"type":"string","enum":["preference","fact","project","note"],"description":"What the memory is about (default \"note\")"},
                    "scope": {"type":"string","enum":["global","workspace"],"description":"\"workspace\" applies only in the current workspace, \"global\" everywhere (default: workspace when one is open, otherwise global)"},
                    "pinned": {"type":"boolean","description":"Always include this memory in the prompt (default false); use sparingly"}
                },
                "required": ["content"]
            }),
        },
        ToolSpec {
            name: "memory_update".into(),
            description: "Change an existing memory by id (get ids from memory_search). Prefer this over saving a near-duplicate when a remembered fact has changed. Pass at least one of `content`, `kind` or `pinned`. Never put secrets in a memory. The user is told about the change and can undo it.".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "id": {"type":"string","description":"Id of the memory, from memory_search"},
                    "content": {"type":"string","description":"The new text (replaces the old text)"},
                    "kind": {"type":"string","enum":["preference","fact","project","note"],"description":"New kind"},
                    "pinned": {"type":"boolean","description":"New pinned state"}
                },
                "required": ["id"]
            }),
        },
        ToolSpec {
            name: "memory_forget".into(),
            description: "Delete a memory by id (get ids from memory_search). Use it when a memory is wrong, outdated, or the user asks you to forget something. The user is told about the deletion and can undo it.".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "id": {"type":"string","description":"Id of the memory, from memory_search"}
                },
                "required": ["id"]
            }),
        },
        ToolSpec {
            name: "memory_search".into(),
            description: "Search saved memories visible here (global ones plus this workspace's), read-only. Returns each memory's id, kind, scope, pinned flag and text, so you can target memory_update or memory_forget. Without `query` it lists the most recent memories.".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": {"type":"string","description":"Case-insensitive text the memory must contain"},
                    "limit": {"type":"integer","minimum":1,"maximum":50,"description":"Maximum memories to return (default 20, max 50)"}
                }
            }),
        },
    ]
}

/// One catalog slug per cloud provider, quoted, for the `delegate` description.
fn delegate_example_slugs() -> String {
    let mut seen = Vec::new();
    let mut slugs = Vec::new();
    for spec in crate::models() {
        if !seen.contains(&spec.provider) {
            seen.push(spec.provider);
            slugs.push(format!("'{}'", spec.slug));
        }
    }
    slugs.join(", ")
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
