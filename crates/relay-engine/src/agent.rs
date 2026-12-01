//! Shared request assembly for the desktop app and CLI.
//!
//! Both front ends call [`prepare_request`] so system prompts, tool sets,
//! history fitting, endpoint selection, and credentials cannot drift apart.

use relay_core::{
    AppSettings, ChatMessage, ModelSelection, PersonalityPreset, Provider, ReasoningEffort,
    ReasoningKind, ToolSpec, compose_system_prompt, find_builtin_preset, find_model, fit_history,
    request_history, tool_specs,
};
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

/// The system-prompt line describing the workspace root.
fn workspace_prompt(workspace: &relay_core::Workspace) -> String {
    format!(
        "\n\nWorkspace root: {}. Relative paths resolve there, and commands run there; paths outside it need user approval.",
        workspace.root().display()
    )
}

/// Build the complete provider request for one turn.
///
/// `messages` is canonical history (including the just-saved user message).
/// `presets` is the store's preset list and `memories` are the cross-session
/// memories. The request is fitted to the selected model's context window.
pub fn prepare_request(
    settings: &AppSettings,
    model: &ModelSelection,
    messages: &[ChatMessage],
    presets: &[PersonalityPreset],
    memories: &[(String, String)],
) -> ChatRequest {
    prepare_request_in(settings, model, messages, presets, memories, None)
}

/// Like [`prepare_request`], and tells the model about the workspace root
/// when there is one.
pub fn prepare_request_in(
    settings: &AppSettings,
    model: &ModelSelection,
    messages: &[ChatMessage],
    presets: &[PersonalityPreset],
    memories: &[(String, String)],
    workspace: Option<&relay_core::Workspace>,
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

    let preset = presets
        .iter()
        .find(|preset| preset.id == settings.active_preset_id)
        .cloned()
        .or_else(|| find_builtin_preset(&settings.active_preset_id));

    let mut custom = settings.custom_instructions.clone();
    if !memories.is_empty() {
        custom.push_str("\n\nCross-session memory:\n");
        for (_, content) in memories {
            custom.push_str("- ");
            custom.push_str(content);
            custom.push('\n');
        }
    }

    let mut system = compose_system_prompt(preset.as_ref(), &custom)
        .unwrap_or_else(|| relay_core::BASE_SYSTEM_PROMPT.to_owned());
    system.push_str("\n\n");
    system.push_str(relay_core::shell_instructions());
    if let Some(ws) = workspace {
        system.push_str(&workspace_prompt(ws));
    }
    if model.is_local() {
        system.push_str("\n\nLocal model tool-use rules: Use the provided function/tool calls exactly as specified—do not invent tool call syntax in plain text. Before claiming a file was created/changed, ensure a write tool call succeeded; before claiming contents, ensure read/list tool results show them. For Desktop on localized systems (e.g. Hungarian 'Asztal'), locate it via the home directory reported by the platform (run `echo $HOME` in a POSIX shell or `echo $env:USERPROFILE` in PowerShell, then list_dir) rather than guessing paths. If unsure, inspect first, then act, then verify with a tool.");
    }
    system.push_str("\n\nYou have access to tools including web_search, fetch_url, file, and terminal operations (when enabled). Use them when needed to obtain current information or perform actions. Never say you cannot access the internet or live data—use web_search instead.");

    let system_opt = if system.trim().is_empty() {
        None
    } else {
        Some(system)
    };
    request = request.with_system_prompt(system_opt.clone());
    request.messages = fit_history(
        request_history(messages),
        context_window,
        request.output_limit(),
        system_opt.as_deref(),
    );

    if let Some(endpoint) = provider_endpoint(settings, model) {
        request = request.with_endpoint(endpoint);
    }
    if let Some(key) = keys::resolve(model.provider) {
        request = request.with_api_key(key);
    }
    request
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
    fn prompt_mentions_web_and_memory() {
        let settings = AppSettings::default();
        let request = prepare_request(
            &settings,
            &model(),
            &[ChatMessage::user("hello")],
            &[],
            &[("id".to_owned(), "likes tea".to_owned())],
        );
        let prompt = request.system_prompt().unwrap_or_default();
        assert!(prompt.contains("web_search"));
        assert!(prompt.contains("likes tea"));
        assert_eq!(request.reasoning, settings.reasoning);
        assert!(request.reasoning != ReasoningEffort::Max);
    }

    #[test]
    fn prompt_mentions_workspace_root_only_when_set() {
        let settings = AppSettings::default();
        let dir = tempfile::tempdir().unwrap();
        let ws = relay_core::Workspace::new(dir.path()).unwrap();
        let msgs = [ChatMessage::user("hi")];
        let with = prepare_request_in(&settings, &model(), &msgs, &[], &[], Some(&ws));
        let prompt = with.system_prompt().unwrap_or_default();
        assert!(prompt.contains("Workspace root:"));
        assert!(prompt.contains(&ws.root().display().to_string()));
        let without = prepare_request(&settings, &model(), &msgs, &[], &[]);
        assert!(
            !without
                .system_prompt()
                .unwrap_or_default()
                .contains("Workspace root")
        );
    }
}
