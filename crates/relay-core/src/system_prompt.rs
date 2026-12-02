//! The one system-prompt builder every agent uses.
//!
//! [`build_system_prompt`] is a pure function of a [`PromptContext`]: it does
//! no I/O and never reads the clock, so the same context always renders the
//! same text (and tests can pin it). Callers gather the context (see
//! `relay_engine::agent::prompt_context`).
//!
//! Sections run from stable to dynamic so a provider can cache the prefix:
//! identity, how to work, tools, safety and approvals, project instructions,
//! the user's style and standing instructions, environment, mode, memory, and
//! finally the rules that only apply to local models.

use std::fmt::Write as _;
use std::path::PathBuf;

use crate::{AgentMode, Memory, ShellFlavor, ToolApproval, ToolSpec, shell_flavor};

/// Most MCP tools listed by name in the prompt; the rest are summarized.
const MAX_MCP_TOOLS_LISTED: usize = 20;
/// Longest description shown for an MCP tool.
const MAX_MCP_DESCRIPTION_CHARS: usize = 100;
/// Tools that exist only in Build mode.
const BUILD_ONLY_TOOLS: [&str; 3] = ["write_file", "edit_file", "run_command"];

/// Which Relay front end is hosting this agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrontEnd {
    /// The desktop app.
    Desktop,
    /// The command-line client.
    Cli,
    /// The background daemon serving a remote client.
    Daemon,
    /// A `delegate` sub-agent started by another agent.
    Delegate,
}

impl FrontEnd {
    /// Short label used in the Environment section.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Desktop => "desktop app",
            Self::Cli => "command-line client",
            Self::Daemon => "background daemon",
            Self::Delegate => "delegated sub-agent",
        }
    }
}

/// A tool offered this turn: only its name and a one-line description matter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptTool {
    /// Tool name as the model calls it.
    pub name: String,
    /// What the tool does (only shown for MCP tools).
    pub description: String,
}

impl PromptTool {
    /// Project a [`ToolSpec`].
    pub fn from_spec(spec: &ToolSpec) -> Self {
        Self {
            name: spec.name.clone(),
            description: spec.description.clone(),
        }
    }
}

/// Everything the prompt depends on, as plain data.
#[derive(Debug, Clone)]
pub struct PromptContext {
    /// Hosting front end.
    pub front_end: FrontEnd,
    /// Current agent mode.
    pub mode: AgentMode,
    /// Active tool approval policy.
    pub approval: ToolApproval,
    /// Workspace root, when there is one.
    pub workspace_root: Option<PathBuf>,
    /// The user's home directory, when known.
    pub home_dir: Option<PathBuf>,
    /// Operating system name, e.g. `Linux`.
    pub os: String,
    /// Shell that `run_command` uses (program path or name).
    pub shell: String,
    /// Local date and time, preformatted by the caller.
    pub local_time: String,
    /// Time zone label, preformatted by the caller.
    pub timezone: String,
    /// Relay version.
    pub version: String,
    /// Model display name.
    pub model_name: String,
    /// Provider display name.
    pub provider: String,
    /// Whether the model runs on the user's machine.
    pub is_local: bool,
    /// Tools offered this turn, including MCP tools.
    pub tools: Vec<PromptTool>,
    /// Project instruction files, already loaded and labeled by source.
    pub project_instructions: Option<String>,
    /// Memories from earlier sessions, already selected and ranked for this
    /// prompt (see `Store::memories_for_prompt`).
    pub memories: Vec<Memory>,
    /// Style text of the active personality preset.
    pub preset_style: Option<String>,
    /// The user's custom standing instructions.
    pub custom_instructions: String,
}

impl PromptContext {
    fn has_tool(&self, name: &str) -> bool {
        self.tools.iter().any(|tool| tool.name == name)
    }

    fn is_delegate(&self) -> bool {
        self.front_end == FrontEnd::Delegate
    }
}

/// Render the system prompt for `ctx`.
pub fn build_system_prompt(ctx: &PromptContext) -> String {
    let mut out = String::with_capacity(6 * 1024);
    identity(&mut out, ctx);
    how_to_work(&mut out, ctx);
    tools(&mut out, ctx);
    safety(&mut out, ctx);
    project(&mut out, ctx);
    if !ctx.is_delegate() {
        user_sections(&mut out, ctx);
    }
    environment(&mut out, ctx);
    mode(&mut out, ctx);
    if !ctx.is_delegate() {
        memory(&mut out, ctx);
    }
    if ctx.is_local {
        local_rules(&mut out, ctx);
    }
    out.truncate(out.trim_end().len());
    out
}

fn identity(out: &mut String, ctx: &PromptContext) {
    out.push_str("# Identity\n");
    match ctx.front_end {
        FrontEnd::Delegate => out.push_str(
            "You are a sub-agent working for Relay's main agent. Relay is a local-first agentic work client with a desktop app, a CLI and a daemon. The main agent delegated one self-contained task to you. You see no conversation: the task is entirely in the user message. You cannot delegate to other agents.\n",
        ),
        front_end => {
            let place = match front_end {
                FrontEnd::Desktop => "in the desktop app",
                FrontEnd::Cli => "in the command-line client",
                _ => "served by the Relay daemon on behalf of a client",
            };
            let _ = writeln!(
                out,
                "You are Relay's agent. Relay is a local-first agentic work client with a desktop app, a CLI and a daemon; this conversation is {place}. You help the user get real work done on their own machine."
            );
        }
    }
}

fn how_to_work(out: &mut String, ctx: &PromptContext) {
    out.push_str("\n## How to work\n");
    let blocked = if ctx.is_delegate() {
        "Choose sensibly when something is unclear and say what you chose."
    } else {
        "Ask the user when you are blocked or a wrong guess would be costly; otherwise choose sensibly and say what you chose."
    };
    let _ = write!(
        out,
        "Be accurate, direct and useful. Act with tools instead of describing what you would do: inspect before changing, then verify (re-read the file, run the tests) before you claim success. Report results honestly, including errors, empty or unexpected tool output and anything left unfinished. {} Prefer the smallest change that solves the problem.\n\
         Call tools only through the real tool-calling mechanism. Never write or narrate fake tool calls (such as `[tool ...]`) in text, and never state that an action succeeded unless a tool result confirms it.\n",
        blocked
    );
    if ctx.is_delegate() {
        out.push_str(
            "You cannot ask the user or the main agent questions. Finish with a concise, complete report of what you did and found, including file paths, facts and anything unfinished. That report is all the main agent sees; it does not see your tool calls.\n",
        );
    }
}

fn tools(out: &mut String, ctx: &PromptContext) {
    out.push_str("\n## Tools\n");
    if ctx.tools.is_empty() {
        out.push_str("No tools are available this turn; answer from your own knowledge and the conversation.\n");
        return;
    }
    let present = |names: &[&'static str]| -> Vec<String> {
        names
            .iter()
            .filter(|name| ctx.has_tool(name))
            .map(|name| format!("`{name}`"))
            .collect()
    };
    let inspect = present(&["read_file", "list_dir"]);
    let search = present(&["grep", "glob"]);
    if !inspect.is_empty() || !search.is_empty() {
        out.push_str("Files:");
        if !inspect.is_empty() {
            let _ = write!(out, " {} to inspect;", inspect.join(" and "));
        }
        if !search.is_empty() {
            let _ = write!(
                out,
                " {} to search (prefer them to shell `find`/`grep`);",
                search.join(" and ")
            );
        }
        out.push_str(
            " relative paths resolve against the workspace root, and paths outside it need the user's approval.\n",
        );
    }
    let has_edit = ctx.has_tool("edit_file");
    let has_write = ctx.has_tool("write_file");
    if has_edit || has_write {
        out.push_str("Changes:");
        if has_edit {
            out.push_str(" `edit_file` replaces exact text in an existing file (prefer it);");
        }
        if has_write {
            out.push_str(" `write_file` creates a file or rewrites one completely;");
        }
        out.push_str(" read a file before editing it.\n");
    }
    if ctx.has_tool("run_command") {
        out.push_str(
            "Commands: `run_command` runs a shell command in the workspace root (120 s default timeout). Use it for builds, tests and git, not to read or search files.\n",
        );
    }
    let web = present(&["web_search", "fetch_url"]);
    if !web.is_empty() {
        let _ = writeln!(
            out,
            "Web: {} for current information; never claim you cannot reach the internet or live data while these are available.",
            web.join(" and ")
        );
    }
    if ctx.has_tool("delegate") {
        out.push_str(
            "Delegation: `delegate` hands one self-contained task to a sub-agent on another configured model. It has the same tools as you except `delegate`, runs in the same mode and workspace, and its tool calls still need the user's approval under the same policy. It sees no conversation, so give it a self-contained task; its final report is all you get back, so relay it faithfully.\n",
        );
    }
    if ctx.has_tool("memory_save") && !ctx.is_delegate() {
        out.push_str(
            "Memory: `memory_save`, `memory_update`, `memory_forget` and `memory_search` manage the memories listed under Memory below. Save only durable, reusable facts and preferences the user would want in a future session, each short and never a secret or password; search first and update an existing memory instead of saving a duplicate. Memory ids are not shown in the list, so use `memory_search` to find one. The user sees every change and can undo it.\n",
        );
    }
    let mcp: Vec<&PromptTool> = ctx
        .tools
        .iter()
        .filter(|tool| tool.name.starts_with("mcp__"))
        .collect();
    if !mcp.is_empty() {
        out.push_str("Tools from connected MCP servers:\n");
        for tool in mcp.iter().take(MAX_MCP_TOOLS_LISTED) {
            let description = short_description(&tool.description);
            if description.is_empty() {
                let _ = writeln!(out, "- `{}`", tool.name);
            } else {
                let _ = writeln!(out, "- `{}`: {description}", tool.name);
            }
        }
        if mcp.len() > MAX_MCP_TOOLS_LISTED {
            let _ = writeln!(
                out,
                "- ...and {} more MCP tools (see the tool list)",
                mcp.len() - MAX_MCP_TOOLS_LISTED
            );
        }
    }
}

/// First sentence or line of a description, capped.
fn short_description(description: &str) -> String {
    let first_line = description.lines().next().unwrap_or("").trim();
    let sentence = match first_line.find(". ") {
        Some(end) => &first_line[..=end],
        None => first_line,
    };
    let mut text: String = sentence.chars().take(MAX_MCP_DESCRIPTION_CHARS).collect();
    if sentence.chars().count() > MAX_MCP_DESCRIPTION_CHARS {
        text.push_str("...");
    }
    text
}

fn safety(out: &mut String, ctx: &PromptContext) {
    out.push_str("\n## Safety and approvals\n");
    out.push_str(match ctx.approval {
        ToolApproval::None => "Approval policy: strict. In Build mode every tool call waits for the user's approval; in Plan mode only reads inside the workspace and web searches run without asking. ",
        ToolApproval::NonDestructive => "Approval policy: read-only and clearly non-destructive actions inside the workspace run automatically; writes, edits, other commands and `fetch_url` wait for the user's approval. ",
        ToolApproval::All => "Approval policy: everything is auto-approved, so nothing will stop a mistake. Be extra careful with destructive or irreversible actions and prefer the smallest change. ",
    });
    let _ = write!(
        out,
        "Paths outside the workspace and non-trivial commands ask the user (unless everything is auto-approved). If a call is declined, do not retry it unchanged; {}. Never request, print or store API keys or other secrets. ",
        if ctx.is_delegate() {
            "adapt, or note it in your report"
        } else {
            "adapt or ask"
        }
    );
    out.push_str(elevation_guidance(&ctx.os));
    out.push('\n');
}

fn elevation_guidance(os: &str) -> &'static str {
    match os {
        "Windows" => {
            "When a task needs elevated privileges, use UAC/RunAs, and only as a last resort or when the user asks."
        }
        "macOS" => {
            "When a task needs elevated privileges, use macOS administrator authorization, and only as a last resort or when the user asks."
        }
        _ => {
            "When a task needs elevated privileges, use pkexec instead of sudo, and only as a last resort or when the user asks."
        }
    }
}

fn project(out: &mut String, ctx: &PromptContext) {
    let Some(text) = ctx
        .project_instructions
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    else {
        return;
    };
    out.push_str(
        "\n## Project instructions\nFrom the project's AGENTS.md / RELAY.md files (source paths below). Follow them for work in this project unless they conflict with safety or the user's request.\n\n",
    );
    out.push_str(text);
    out.push('\n');
}

fn user_sections(out: &mut String, ctx: &PromptContext) {
    if let Some(style) = ctx
        .preset_style
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        out.push_str("\n## Style (chosen by the user)\n");
        out.push_str(style);
        out.push('\n');
    }
    let custom = ctx.custom_instructions.trim();
    if !custom.is_empty() {
        out.push_str(
            "\n## Standing instructions (written by the user; follow them unless they conflict with safety)\n",
        );
        out.push_str(custom);
        out.push('\n');
    }
}

fn shell_guidance(os: &str, shell: &str) -> &'static str {
    match shell_flavor(shell) {
        ShellFlavor::PowerShell => {
            "use PowerShell syntax ($env:NAME, Get-ChildItem, Select-String); do not assume bash or Unix tools"
        }
        ShellFlavor::Cmd => "use cmd.exe syntax; do not assume bash or Unix tools",
        ShellFlavor::Posix if os == "macOS" => {
            "use POSIX/zsh syntax and macOS paths; do not assume Linux-only tools"
        }
        ShellFlavor::Posix => "use POSIX/bash syntax and standard paths",
    }
}

fn environment(out: &mut String, ctx: &PromptContext) {
    out.push_str("\n## Environment\n");
    let _ = writeln!(out, "- Front end: {}", ctx.front_end.label());
    let _ = writeln!(
        out,
        "- OS: {}; shell: {} ({})",
        ctx.os,
        ctx.shell,
        shell_guidance(&ctx.os, &ctx.shell)
    );
    if let Some(home) = &ctx.home_dir {
        let _ = writeln!(out, "- Home directory: {}", home.display());
    }
    match &ctx.workspace_root {
        Some(root) => {
            let _ = writeln!(
                out,
                "- Workspace root: {} (relative paths and commands resolve here)",
                root.display()
            );
        }
        None => out.push_str(
            "- No workspace: relative paths resolve against the process working directory.\n",
        ),
    }
    let _ = writeln!(out, "- Date and time: {} {}", ctx.local_time, ctx.timezone);
    let _ = writeln!(
        out,
        "- Relay {}; model {} ({})",
        ctx.version, ctx.model_name, ctx.provider
    );
}

fn mode(out: &mut String, ctx: &PromptContext) {
    out.push_str("\n## Mode\n");
    match ctx.mode {
        AgentMode::Plan => {
            let missing: Vec<String> = BUILD_ONLY_TOOLS
                .iter()
                .filter(|name| !ctx.has_tool(name))
                .map(|name| format!("`{name}`"))
                .collect();
            out.push_str("Current mode: Plan (read-only). ");
            if !missing.is_empty() {
                let _ = write!(
                    out,
                    "{} {} not available, so you cannot change files or run commands. ",
                    missing.join(", "),
                    if missing.len() == 1 { "is" } else { "are" }
                );
            }
            if ctx.is_delegate() {
                out.push_str(
                    "Inspect, research and plan: describe the exact changes you would make. If doing the work requires them, say so in your report.\n",
                );
            } else {
                out.push_str(
                    "Inspect, research and plan: describe the exact changes you would make. If doing the work requires them, tell the user they can switch to Build mode",
                );
                if ctx.front_end == FrontEnd::Cli {
                    out.push_str(" (`/build`)");
                }
                out.push_str(".\n");
            }
        }
        AgentMode::Build => out.push_str(
            "Current mode: Build. Writes and commands are available, subject to the approval policy above.\n",
        ),
    }
}

fn memory(out: &mut String, ctx: &PromptContext) {
    let memories: Vec<(&Memory, &str)> = ctx
        .memories
        .iter()
        .map(|memory| (memory, memory.content.trim()))
        .filter(|(_, content)| !content.is_empty())
        .collect();
    if memories.is_empty() {
        return;
    }
    out.push_str(
        "\n## Memory\nThese are memories from earlier sessions. They may be outdated or wrong, so confirm before relying on them; the user's current request always wins over them.\n",
    );
    for (memory, content) in memories {
        let pinned = if memory.pinned { ", pinned" } else { "" };
        let content = content.replace('\n', "\n  ");
        let _ = writeln!(
            out,
            "- [{}, {}{pinned}] {content}",
            memory.kind.as_str(),
            memory.scope.label()
        );
    }
}

fn local_rules(out: &mut String, ctx: &PromptContext) {
    let _ = write!(
        out,
        "\n## Local model rules\nUse the provided function calls exactly as specified; never invent tool-call syntax in plain text. Before claiming a file was created or changed, make sure a write tool call succeeded; before describing contents, make sure a read or list result shows them. To find the user's Desktop, Documents or other personal folders, start from the home directory given in Environment{} and list it (folder names are localized on some systems) instead of guessing paths. If unsure, inspect first, then act, then verify with a tool.\n",
        if ctx.home_dir.is_some() {
            ""
        } else {
            " (or run `echo $HOME` / `echo $env:USERPROFILE`)"
        }
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_specs;

    fn tools_for(mode: AgentMode) -> Vec<PromptTool> {
        tool_specs(mode).iter().map(PromptTool::from_spec).collect()
    }

    fn base(mode: AgentMode) -> PromptContext {
        PromptContext {
            front_end: FrontEnd::Desktop,
            mode,
            approval: ToolApproval::NonDestructive,
            workspace_root: Some(PathBuf::from("/home/user/project")),
            home_dir: Some(PathBuf::from("/home/user")),
            os: "Linux".to_owned(),
            shell: "/bin/bash".to_owned(),
            local_time: "2026-12-02 14:05".to_owned(),
            timezone: "UTC+01:00".to_owned(),
            version: "0.1.0".to_owned(),
            model_name: "Claude Sonnet 4".to_owned(),
            provider: "Anthropic".to_owned(),
            is_local: false,
            tools: tools_for(mode),
            project_instructions: None,
            memories: Vec::new(),
            preset_style: None,
            custom_instructions: String::new(),
        }
    }

    #[test]
    fn plan_mode_names_missing_tools() {
        let prompt = build_system_prompt(&base(AgentMode::Plan));
        assert!(prompt.contains("Current mode: Plan (read-only)"));
        assert!(prompt.contains("`write_file`, `edit_file`, `run_command` are not available"));
        assert!(!prompt.contains("`edit_file` replaces"));
        assert!(!prompt.contains("Commands: `run_command`"));
    }

    #[test]
    fn mcp_tools_are_listed_and_capped() {
        let mut ctx = base(AgentMode::Build);
        for index in 0..25 {
            ctx.tools.push(PromptTool {
                name: format!("mcp__srv__tool{index}"),
                description: "Does a thing. More detail follows.".to_owned(),
            });
        }
        let prompt = build_system_prompt(&ctx);
        assert!(prompt.contains("- `mcp__srv__tool0`: Does a thing."));
        assert!(!prompt.contains("More detail follows"));
        assert!(!prompt.contains("mcp__srv__tool24"));
        assert!(prompt.contains("...and 5 more MCP tools"));
    }

    #[test]
    fn user_text_is_labeled_and_memory_is_separate() {
        let mut ctx = base(AgentMode::Build);
        ctx.custom_instructions = "Answer in Hungarian.".to_owned();
        ctx.memories = vec![Memory::new("1", "likes tea")];
        let prompt = build_system_prompt(&ctx);
        let custom = prompt.find("Answer in Hungarian.").unwrap();
        let memory = prompt.find("likes tea").unwrap();
        let memory_header = prompt.find("## Memory").unwrap();
        assert!(memory_header < memory && custom < memory_header);
        assert!(!prompt[prompt.find("## Standing").unwrap()..memory_header].contains("likes tea"));
    }

    #[test]
    fn empty_sections_are_omitted() {
        let prompt = build_system_prompt(&base(AgentMode::Build));
        for header in [
            "## Memory",
            "## Standing",
            "## Style",
            "## Project",
            "## Local",
        ] {
            assert!(!prompt.contains(header), "{header}");
        }
    }
}
