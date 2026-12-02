#![allow(clippy::unwrap_used)]
//! Golden tests for the system prompt. Run with `RELAY_BLESS=1` to rewrite
//! the expected files under `tests/prompts/` after an intentional change.

use std::path::PathBuf;

use relay_core::{
    AgentMode, FrontEnd, Memory, MemoryKind, MemoryScope, PromptContext, PromptTool, ToolApproval,
    build_system_prompt, memory_tool_specs, tool_specs,
};

fn context(front_end: FrontEnd, mode: AgentMode) -> PromptContext {
    PromptContext {
        front_end,
        mode,
        approval: ToolApproval::NonDestructive,
        workspace_root: Some(PathBuf::from("/home/user/project")),
        home_dir: Some(PathBuf::from("/home/user")),
        os: "Linux".to_owned(),
        shell: "/bin/bash".to_owned(),
        local_time: "2026-12-02 14:05 (Wednesday)".to_owned(),
        timezone: "UTC+01:00".to_owned(),
        version: "0.0.0-test".to_owned(),
        model_name: "Claude Sonnet 4".to_owned(),
        provider: "Anthropic".to_owned(),
        is_local: false,
        tools: tool_specs(mode).iter().map(PromptTool::from_spec).collect(),
        project_instructions: None,
        memories: Vec::new(),
        preset_style: None,
        custom_instructions: String::new(),
    }
}

fn check(name: &str, prompt: &str) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/prompts")
        .join(format!("{name}.txt"));
    if std::env::var_os("RELAY_BLESS").is_some() {
        std::fs::write(&path, format!("{prompt}\n")).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error} (run with RELAY_BLESS=1)", path.display()));
    let expected = expected.replace("\r\n", "\n");
    assert_eq!(prompt, expected.trim_end_matches('\n'), "golden {name}");
}

#[test]
fn build_desktop_cloud() {
    let mut ctx = context(FrontEnd::Desktop, AgentMode::Build);
    ctx.preset_style = Some("Answer in the fewest words that fully solve the problem.".to_owned());
    check("build_desktop_cloud", &build_system_prompt(&ctx));
}

#[test]
fn plan_cli() {
    let ctx = context(FrontEnd::Cli, AgentMode::Plan);
    let prompt = build_system_prompt(&ctx);
    for tool in ["write_file", "edit_file", "run_command"] {
        assert!(!ctx.tools.iter().any(|t| t.name == tool));
        assert!(prompt.contains(&format!("`{tool}`")));
    }
    assert!(prompt.contains("Current mode: Plan (read-only)"));
    assert!(prompt.contains("(`/build`)"));
    assert!(!prompt.contains("Commands: `run_command`"));
    check("plan_cli", &prompt);
}

#[test]
fn daemon_without_workspace() {
    let mut ctx = context(FrontEnd::Daemon, AgentMode::Build);
    ctx.workspace_root = None;
    let prompt = build_system_prompt(&ctx);
    assert!(
        prompt.contains(
            "No workspace: relative paths resolve against the process working directory."
        )
    );
    assert!(!prompt.contains("Workspace root:"));
    check("daemon_no_workspace", &prompt);
}

#[test]
fn local_model_rules() {
    let mut ctx = context(FrontEnd::Desktop, AgentMode::Build);
    ctx.is_local = true;
    ctx.provider = "Ollama".to_owned();
    ctx.model_name = "llama3.2".to_owned();
    let prompt = build_system_prompt(&ctx);
    assert!(prompt.contains("## Local model rules"));
    assert!(prompt.contains("home directory given in Environment"));
    assert!(!prompt.contains("Asztal"));
    check("local_model", &prompt);
}

#[test]
fn memories_have_their_own_section() {
    let mut ctx = context(FrontEnd::Cli, AgentMode::Build);
    ctx.custom_instructions = "Always answer in Hungarian.".to_owned();
    let mut preference = Memory::new("1", "Prefers tabs over spaces");
    preference.kind = MemoryKind::Preference;
    preference.pinned = true;
    let mut project = Memory::new(
        "2",
        "Works on the relay repo; run cargo test before committing",
    );
    project.kind = MemoryKind::Project;
    project.scope = MemoryScope::Workspace(PathBuf::from("/home/user/project"));
    let mut fact = Memory::new("3", "Lives in Budapest");
    fact.kind = MemoryKind::Fact;
    ctx.memories = vec![preference, project, fact];
    let prompt = build_system_prompt(&ctx);
    let standing = prompt.find("## Standing instructions").unwrap();
    let memory = prompt.find("## Memory").unwrap();
    assert!(standing < memory);
    assert!(!prompt[standing..memory].contains("Prefers tabs"));
    assert!(prompt.contains("memories from earlier sessions"));
    assert!(prompt.contains("may be outdated"));
    assert!(prompt.contains("current request always wins"));
    assert!(prompt.contains("- [preference, global, pinned] Prefers tabs over spaces"));
    assert!(prompt.contains("- [project, this workspace] Works on the relay repo"));
    assert!(prompt.contains("- [fact, global] Lives in Budapest"));
    check("memories", &prompt);
}

#[test]
fn memory_tools_are_described_when_offered() {
    let mut ctx = context(FrontEnd::Cli, AgentMode::Build);
    assert!(!build_system_prompt(&ctx).contains("`memory_save`"));
    ctx.tools
        .extend(memory_tool_specs().iter().map(PromptTool::from_spec));
    ctx.memories = vec![Memory::new("1", "Lives in Budapest")];
    let prompt = build_system_prompt(&ctx);
    assert!(prompt.contains("Memory: `memory_save`"));
    assert!(prompt.contains("use `memory_search` to find one"));
    check("memory_tools", &prompt);
}

#[test]
fn project_instructions_and_approval_policies() {
    let mut ctx = context(FrontEnd::Cli, AgentMode::Build);
    ctx.project_instructions = Some("### /home/user/project/AGENTS.md\nUse cargo test.".to_owned());
    ctx.approval = ToolApproval::All;
    let prompt = build_system_prompt(&ctx);
    assert!(prompt.contains("## Project instructions"));
    assert!(prompt.contains("everything is auto-approved"));
    ctx.approval = ToolApproval::None;
    assert!(build_system_prompt(&ctx).contains("Approval policy: strict"));
}

#[test]
fn delegate_prompt() {
    let mut ctx = context(FrontEnd::Delegate, AgentMode::Plan);
    ctx.tools.retain(|tool| tool.name != "delegate");
    ctx.project_instructions = Some("### /home/user/project/AGENTS.md\nDo not commit.".to_owned());
    let prompt = build_system_prompt(&ctx);
    assert!(prompt.contains("## Project instructions") && prompt.contains("Do not commit."));
    assert!(prompt.contains("adapt, or note it in your report"));
    assert!(!prompt.contains("adapt or ask"));
    assert!(!prompt.contains("You have no tools."));
    assert!(prompt.contains("sub-agent working for Relay's main agent"));
    assert!(prompt.contains("cannot delegate"));
    assert!(prompt.contains("## Tools") && prompt.contains("`read_file`"));
    assert!(prompt.contains("## Safety and approvals"));
    assert!(prompt.contains("- Workspace root:"));
    assert!(prompt.contains("Current mode: Plan (read-only)"));
    assert!(!prompt.contains("Delegation:"));
    assert!(!prompt.contains("switch to Build mode"));
    check("delegate", &prompt);
}

#[test]
fn fixed_part_stays_small() {
    for mode in [AgentMode::Plan, AgentMode::Build] {
        let chars = build_system_prompt(&context(FrontEnd::Desktop, mode)).len();
        assert!(chars / 4 < 1_200, "{mode:?}: ~{} tokens", chars / 4);
    }
}
