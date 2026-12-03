//! Shared request assembly for the desktop app, the CLI and the daemon.
//!
//! Every front end calls [`prepare_request_in`] so system prompts, tool sets,
//! history fitting, endpoint selection, and credentials cannot drift apart.

use relay_core::{
    AppSettings, ChatMessage, FrontEnd, ModelSelection, PersonalityPreset, PromptContext,
    PromptTool, Provider, ReasoningEffort, ReasoningKind, ToolSpec, build_system_prompt,
    find_builtin_preset, find_model, fit_history, memory_tool_specs, request_history, tool_specs,
};
use std::path::PathBuf;

use relay_providers::ChatRequest;

use crate::{keys, mcp};

/// Resolve a stored Relay slug to full model metadata.
///
/// Unknown slugs fall back exactly like the desktop picker: the default cloud
/// model, then a safe local fallback.
pub fn resolve_model(slug: &str) -> ModelSelection {
    if let Some(spec) = find_model(slug) {
        return ModelSelection::from_spec(spec);
    }
    if let Some(local) = ModelSelection::local_from_slug(slug) {
        return local;
    }
    find_model(relay_core::DEFAULT_MODEL_SLUG)
        .map(ModelSelection::from_spec)
        .unwrap_or_else(|| ModelSelection::ollama("llama3.2"))
}

/// Whether a slug names a curated cloud model. Local slugs are accepted by
/// their `ollama/` or `local/` prefix.
pub fn is_known_model(slug: &str) -> bool {
    find_model(slug).is_some() || ModelSelection::local_from_slug(slug).is_some()
}

/// Reasoning effort actually sent for this model.
pub fn effective_reasoning(settings: &AppSettings, model: &ModelSelection) -> ReasoningEffort {
    if model.reasoning == ReasoningKind::None {
        ReasoningEffort::Off
    } else {
        settings.reasoning
    }
}

/// Tools exposed for the current agent mode (Plan is read-only, Build adds
/// writes and commands), plus any configured MCP tools.
pub fn tools_for(settings: &AppSettings) -> Vec<ToolSpec> {
    let mut specs = tool_specs(settings.agent_mode);
    specs.extend(mcp::global_tools());
    specs
}

/// Local endpoint used by a selected Ollama or OpenAI-compatible model.
pub fn provider_endpoint(settings: &AppSettings, model: &ModelSelection) -> Option<String> {
    if !model.provider.is_local() {
        return None;
    }
    match model.provider {
        Provider::Ollama => Some(settings.ollama_base_url.clone()),
        _ => Some(settings.local_base_url.clone()),
    }
}

/// Context window that a request actually has to fit into.
///
/// The bundled Nemotron server is launched with the user's `-c` value, which
/// is usually much smaller than the model's native window. Requests and status
/// meters must use that configured size rather than the generic local default.
pub fn context_window(settings: &AppSettings, model: &ModelSelection) -> u32 {
    if crate::bundled::BundledVariant::from_model_slug(&model.slug).is_some() {
        settings.bundled_context_size.max(512)
    } else {
        model.context_window
    }
}

/// The hard ceiling (the most Relay ever sends) and the effective compaction
/// trigger for `model` under `settings`, in tokens.
pub fn compaction_limits(settings: &AppSettings, model: &ModelSelection) -> (u32, u32) {
    let mut sized = model.clone();
    sized.context_window = context_window(settings, model);
    let reserved = ChatRequest::new(sized.clone(), Vec::new())
        .with_max_output_tokens(settings.max_output_tokens)
        .output_limit();
    let ceiling = sized.input_ceiling(sized.context_window, reserved);
    (
        ceiling,
        relay_core::effective_trigger(settings.compaction_trigger_tokens, ceiling),
    )
}

/// Facts about the machine and the moment that the system prompt reports.
///
/// Gathered once per turn by [`HostInfo::detect`]; tests build one by hand so
/// the rendered prompt is reproducible.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostInfo {
    pub home_dir: Option<PathBuf>,
    pub os: String,
    pub shell: String,
    pub local_time: String,
    pub timezone: String,
}

impl HostInfo {
    /// Read the home directory, shell and clock from this process.
    pub fn detect() -> Self {
        let home_dir = relay_core::platform::home_dir();
        let now = chrono::Local::now();
        let offset = format!("UTC{}", now.format("%:z"));
        let timezone = match std::env::var("TZ") {
            Ok(name) if !name.trim().is_empty() => format!("{offset} ({})", name.trim()),
            _ => offset,
        };
        Self {
            home_dir,
            os: relay_core::platform::platform_name().to_owned(),
            shell: relay_core::platform::default_shell(),
            local_time: now.format("%Y-%m-%d %H:%M (%A)").to_string(),
            timezone,
        }
    }
}

/// Assemble the prompt inputs for one turn. Reads the project instruction
/// files from the workspace root (never when there is no workspace).
#[allow(clippy::too_many_arguments)]
pub fn prompt_context(
    settings: &AppSettings,
    model: &ModelSelection,
    presets: &[PersonalityPreset],
    memories: &[relay_core::Memory],
    workspace: Option<&relay_core::Workspace>,
    front_end: FrontEnd,
    memory_tools: bool,
    host: HostInfo,
) -> PromptContext {
    let preset = presets
        .iter()
        .find(|preset| preset.id == settings.active_preset_id)
        .cloned()
        .or_else(|| find_builtin_preset(&settings.active_preset_id));
    PromptContext {
        front_end,
        mode: settings.agent_mode,
        approval: settings.tool_approval,
        workspace_root: workspace.map(|ws| ws.root().to_path_buf()),
        home_dir: host.home_dir,
        os: host.os,
        shell: host.shell,
        local_time: host.local_time,
        timezone: host.timezone,
        version: relay_core::VERSION.to_owned(),
        model_name: model.name.clone(),
        provider: model.provider.label().to_owned(),
        is_local: model.is_local(),
        // The engine adds the memory tools to the request itself; they are
        // listed here only so the prompt can explain them.
        tools: tools_for(settings)
            .iter()
            .chain(memory_tools.then(memory_tool_specs).iter().flatten())
            .map(PromptTool::from_spec)
            .collect(),
        project_instructions: workspace
            .and_then(|ws| crate::project::load_project_instructions(ws.root()))
            .map(|loaded| loaded.text),
        memories: memories.to_vec(),
        preset_style: preset.map(|preset| preset.instructions),
        custom_instructions: settings.custom_instructions.clone(),
    }
}

/// The exact system prompt a turn started now would send.
pub fn system_prompt_text(
    settings: &AppSettings,
    model: &ModelSelection,
    presets: &[PersonalityPreset],
    memories: &[relay_core::Memory],
    workspace: Option<&relay_core::Workspace>,
    front_end: FrontEnd,
    memory_tools: bool,
) -> String {
    build_system_prompt(&prompt_context(
        settings,
        model,
        presets,
        memories,
        workspace,
        front_end,
        memory_tools,
        HostInfo::detect(),
    ))
}

/// Tools a `delegate` sub-agent is offered: the same set as its parent in
/// `mode` (built-ins plus MCP tools) minus `delegate`, since sub-agents do not
/// nest.
pub fn subagent_tools(mode: relay_core::AgentMode) -> Vec<ToolSpec> {
    let mut specs = tool_specs(mode);
    specs.retain(|spec| spec.name != "delegate");
    specs.extend(mcp::global_tools());
    specs
}

/// Prompt context for a `delegate` sub-agent: the parent's mode, approval
/// policy and workspace, the tools it is offered and the workspace's project
/// instructions, but no user text, style or memories (it sees no
/// conversation).
pub fn delegate_prompt_context(
    model: &ModelSelection,
    mode: relay_core::AgentMode,
    approval: relay_core::ToolApproval,
    workspace: Option<&relay_core::Workspace>,
    tools: &[ToolSpec],
    project_instructions: Option<String>,
    host: HostInfo,
) -> PromptContext {
    PromptContext {
        front_end: FrontEnd::Delegate,
        mode,
        approval,
        workspace_root: workspace.map(|ws| ws.root().to_path_buf()),
        home_dir: host.home_dir,
        os: host.os,
        shell: host.shell,
        local_time: host.local_time,
        timezone: host.timezone,
        version: relay_core::VERSION.to_owned(),
        model_name: model.name.clone(),
        provider: model.provider.label().to_owned(),
        is_local: model.is_local(),
        tools: tools.iter().map(PromptTool::from_spec).collect(),
        project_instructions,
        memories: Vec::new(),
        preset_style: None,
        custom_instructions: String::new(),
    }
}

/// The system prompt for a `delegate` sub-agent running `model`.
pub fn delegate_system_prompt(
    model: &ModelSelection,
    mode: relay_core::AgentMode,
    approval: relay_core::ToolApproval,
    workspace: Option<&relay_core::Workspace>,
    tools: &[ToolSpec],
    project_instructions: Option<String>,
    host: HostInfo,
) -> String {
    build_system_prompt(&delegate_prompt_context(
        model,
        mode,
        approval,
        workspace,
        tools,
        project_instructions,
        host,
    ))
}

/// Everything of a turn's request except the conversation messages.
#[allow(clippy::too_many_arguments)]
fn request_shell(
    settings: &AppSettings,
    model: &ModelSelection,
    presets: &[PersonalityPreset],
    memories: &[relay_core::Memory],
    workspace: Option<&relay_core::Workspace>,
    front_end: FrontEnd,
    memory_tools: bool,
) -> ChatRequest {
    let reasoning = effective_reasoning(settings, model);
    let tools = tools_for(settings);
    let context_window = context_window(settings, model);

    let mut request_model = model.clone();
    request_model.context_window = context_window;
    let mut request = ChatRequest::new(request_model, Vec::new())
        .with_reasoning(reasoning)
        .with_temperature(settings.temperature)
        .with_max_output_tokens(settings.max_output_tokens)
        .with_tools(tools);

    let system = system_prompt_text(
        settings,
        model,
        presets,
        memories,
        workspace,
        front_end,
        memory_tools,
    );
    request = request.with_system_prompt(Some(system));

    if let Some(endpoint) = provider_endpoint(settings, model) {
        request = request.with_endpoint(endpoint);
    }
    if let Some(key) = keys::resolve(model.provider) {
        request = request.with_api_key(key);
    }
    request
}

/// Build the complete provider request for one turn.
///
/// `messages` is canonical history (including the just-saved user message).
/// `presets` is the store's preset list and `memories` are the cross-session
/// memories. The request is fitted to the selected model's context window by
/// dropping the oldest turns; front ends that compact use
/// [`prepare_request_compacting`] instead.
#[allow(clippy::too_many_arguments)]
pub fn prepare_request_in(
    settings: &AppSettings,
    model: &ModelSelection,
    messages: &[ChatMessage],
    presets: &[PersonalityPreset],
    memories: &[relay_core::Memory],
    workspace: Option<&relay_core::Workspace>,
    front_end: FrontEnd,
    memory_tools: bool,
) -> ChatRequest {
    let mut request = request_shell(
        settings,
        model,
        presets,
        memories,
        workspace,
        front_end,
        memory_tools,
    );
    request.messages = fit_history(
        request_history(messages),
        request.model.context_window,
        request.output_limit(),
        request.system_prompt(),
    );
    request
}

/// A request plus the compaction bookkeeping that belongs to its messages.
#[derive(Debug, Clone)]
pub struct PreparedRequest {
    /// The provider request. Its messages are the latest compaction's
    /// summary (if any) followed by the stored messages after it, unfitted:
    /// the agent loop compacts before it sends them.
    pub request: ChatRequest,
    /// Hand to `AgentOptions::with_compaction` (after attaching the store
    /// with `with_store`) or to `compaction::compact_now`.
    pub compaction: crate::compaction::CompactionOptions,
}

/// Like [`prepare_request_in`], but built for automatic compaction: history
/// starts from `compaction` (the conversation's latest, when it has one) and
/// is not trimmed here; the agent loop summarizes what does not fit instead
/// of silently dropping it.
#[allow(clippy::too_many_arguments)]
pub fn prepare_request_compacting(
    settings: &AppSettings,
    model: &ModelSelection,
    messages: &[ChatMessage],
    compaction: Option<&relay_core::Compaction>,
    presets: &[PersonalityPreset],
    memories: &[relay_core::Memory],
    workspace: Option<&relay_core::Workspace>,
    front_end: FrontEnd,
    memory_tools: bool,
) -> PreparedRequest {
    let mut request = request_shell(
        settings,
        model,
        presets,
        memories,
        workspace,
        front_end,
        memory_tools,
    );
    let history = relay_core::history_for_request(messages, compaction, &model.slug);
    let options =
        crate::compaction::CompactionOptions::from_settings(settings).with_history(&history);
    request.messages = history.messages;
    PreparedRequest {
        request,
        compaction: options,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use relay_core::{ChatMessage, ReasoningEffort};

    fn model() -> ModelSelection {
        resolve_model(relay_core::DEFAULT_MODEL_SLUG)
    }

    #[test]
    fn build_mode_includes_file_tools() {
        let settings = AppSettings {
            agent_mode: relay_core::AgentMode::Build,
            ..Default::default()
        };
        let names: Vec<_> = tools_for(&settings)
            .into_iter()
            .map(|tool| tool.name)
            .collect();
        for expected in ["web_search", "fetch_url", "read_file", "write_file"] {
            assert!(names.contains(&expected.to_owned()), "missing {expected}");
        }
    }

    #[test]
    fn plan_mode_omits_write_tools() {
        let settings = AppSettings::default();
        let names: Vec<_> = tools_for(&settings)
            .into_iter()
            .map(|tool| tool.name)
            .collect();
        assert!(names.contains(&"read_file".to_owned()));
        assert!(!names.contains(&"write_file".to_owned()));
    }

    #[test]
    fn bundled_model_uses_configured_context_window() {
        let settings = AppSettings {
            bundled_context_size: 4_096,
            ..Default::default()
        };
        let bundled = resolve_model("local/Nemotron-3.5-Bolt-E4B-Q4_K_M");
        assert_eq!(context_window(&settings, &bundled), 4_096);
        let cloud = model();
        assert_eq!(context_window(&settings, &cloud), cloud.context_window);
    }

    #[test]
    fn compaction_limits_follow_the_model_and_the_setting() {
        let settings = AppSettings::default();
        let (ceiling, trigger) = compaction_limits(&settings, &model());
        assert_eq!(ceiling, 828_400);
        assert_eq!(trigger, 200_000);

        let off = AppSettings {
            compaction_trigger_tokens: None,
            ..AppSettings::default()
        };
        assert_eq!(compaction_limits(&off, &model()), (828_400, 828_400));

        // A trigger above the ceiling is clamped to it.
        let local = resolve_model("local/some-model");
        let (ceiling, trigger) = compaction_limits(&settings, &local);
        assert_eq!(ceiling, 23_348);
        assert_eq!(trigger, ceiling);

        // A smaller output cap leaves more room for the prompt.
        let capped = AppSettings {
            max_output_tokens: 8_000,
            ..AppSettings::default()
        };
        assert!(compaction_limits(&capped, &model()).0 > 900_000);
    }

    #[test]
    fn prompt_mentions_web_and_memory() {
        let settings = AppSettings::default();
        let request = prepare_request_in(
            &settings,
            &model(),
            &[ChatMessage::user("hello")],
            &[],
            &[relay_core::Memory::new("id", "likes tea")],
            None,
            FrontEnd::Cli,
            false,
        );
        let prompt = request.system_prompt().unwrap_or_default();
        assert!(prompt.contains("web_search"));
        assert!(prompt.contains("likes tea"));
        assert!(prompt.contains("## Memory"));
        assert_eq!(request.reasoning, settings.reasoning);
        assert!(request.reasoning != ReasoningEffort::Max);
    }

    #[test]
    fn prompt_explains_memory_tools_only_when_offered() {
        let settings = AppSettings::default();
        let text = |memory_tools| {
            system_prompt_text(
                &settings,
                &model(),
                &[],
                &[],
                None,
                FrontEnd::Cli,
                memory_tools,
            )
        };
        assert!(!text(false).contains("memory_save"));
        assert!(text(true).contains("`memory_save`"));
    }

    #[test]
    fn prompt_mentions_workspace_root_only_when_set() {
        let settings = AppSettings::default();
        let dir = tempfile::tempdir().unwrap();
        let ws = relay_core::Workspace::new(dir.path()).unwrap();
        let msgs = [ChatMessage::user("hi")];
        let with = prepare_request_in(
            &settings,
            &model(),
            &msgs,
            &[],
            &[],
            Some(&ws),
            FrontEnd::Desktop,
            false,
        );
        let prompt = with.system_prompt().unwrap_or_default();
        assert!(prompt.contains("Workspace root:"));
        assert!(prompt.contains(&ws.root().display().to_string()));
        let without = prepare_request_in(
            &settings,
            &model(),
            &msgs,
            &[],
            &[],
            None,
            FrontEnd::Daemon,
            false,
        );
        let text = without.system_prompt().unwrap_or_default();
        assert!(!text.contains("Workspace root"));
        assert!(text.contains("No workspace"));
    }

    #[test]
    fn project_files_are_loaded_only_with_a_workspace() {
        let settings = AppSettings::default();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), "Use tabs.").unwrap();
        let ws = relay_core::Workspace::new(dir.path()).unwrap();
        let with = system_prompt_text(
            &settings,
            &model(),
            &[],
            &[],
            Some(&ws),
            FrontEnd::Cli,
            false,
        );
        assert!(with.contains("## Project instructions"));
        assert!(with.contains("Use tabs."));
        let without = system_prompt_text(&settings, &model(), &[], &[], None, FrontEnd::Cli, false);
        assert!(!without.contains("Use tabs."));
    }
}
