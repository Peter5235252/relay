//! Management commands: sessions, models, settings, keys, presets, memory,
//! MCP, local runtimes, web access, and diagnostics.
//!
//! Every command reads and writes the same encrypted database and the same
//! engine helpers as the desktop app. Nothing here has a desktop-only shortcut.

use std::path::PathBuf;
use std::process::Child;
use std::process::Command as ProcessCommand;
use std::sync::{Arc, Mutex};

use relay_core::{
    AgentMode, AppSettings, ColorPreset, ConversationSummary, McpServerConfig, PersonalityPreset,
    Provider, ReasoningEffort, ReasoningKind, ToolApproval, format_tokens_exact, models,
};
use relay_engine::{agent, bundled, keys, local, mcp, search};
use relay_store::Store;
use serde_json::{Value, json};

use crate::args::{
    BundledCommand, Command, KeysCommand, McpCommand, MemoryCommand, OllamaCommand, PresetsCommand,
    SessionsCommand, SettingsCommand,
};
use crate::chat;
use crate::error::CliError;
use crate::output;
use crate::settings_state::{Change, SettingsState};

/// Shared state for one CLI invocation.
pub struct CliContext {
    /// Encrypted store opened with the same master key as the desktop app.
    pub store: Store,
    /// Saved settings, this run's overrides, and their combination. Private on
    /// purpose: read through [`Self::settings`], change through the methods
    /// below, so overrides cannot reach the database by accident.
    settings: SettingsState,
    /// Tokio handle used by the provider/agent bridge.
    pub runtime: tokio::runtime::Handle,
    /// Bundled llama-server process, kept alive for the whole invocation.
    pub bundled: Arc<Mutex<bundled::BundledState>>,
    /// Ollama daemon started by this CLI, stopped on exit.
    pub ollama_child: Option<Child>,
    /// Process exit code on success (130 after Ctrl-C at the chat prompt).
    pub exit_code: u8,
    /// "Always allow this session" tool approvals; memory only, never saved.
    pub allowances: crate::approvals::SessionAllowances,
    /// The workspace root for this run: relative tool paths resolve here and
    /// commands run here. Read once at startup (or from `--workspace`), and
    /// changed only by `/workspace`; never re-read from the process cwd.
    pub workspace: Option<relay_core::Workspace>,
    /// Undo token of the agent's latest memory change, for `/memory undo`.
    /// Memory only; a run never reads it back from disk.
    pub last_memory_undo: Option<relay_core::UndoToken>,
}

impl CliContext {
    pub fn new(store: Store, saved: AppSettings, runtime: tokio::runtime::Handle) -> Self {
        Self {
            store,
            settings: SettingsState::new(saved),
            runtime,
            bundled: Arc::new(Mutex::new(bundled::BundledState::default())),
            ollama_child: None,
            exit_code: 0,
            allowances: Default::default(),
            workspace: relay_core::Workspace::from_current_dir(),
            last_memory_undo: None,
        }
    }

    /// The settings behaviour should use: saved plus this run's overrides.
    pub fn settings(&self) -> &AppSettings {
        self.settings.effective()
    }

    /// Persist one explicit change to the stored settings (and apply it to
    /// this run). Only what `change` assigns is written; overrides never are.
    pub fn persist(
        &mut self,
        change: impl FnMut(&mut AppSettings) -> Result<(), CliError>,
    ) -> Result<(), CliError> {
        self.settings.persist(&self.store, change)
    }

    /// Apply generation settings for this run, and also store them as the new
    /// defaults when `save` is set (`--save`).
    pub fn apply_changes(&mut self, changes: Vec<Change>, save: bool) -> Result<(), CliError> {
        if save {
            self.settings.persist_changes(&self.store, &changes)
        } else {
            for change in changes {
                self.settings.override_session(change);
            }
            Ok(())
        }
    }

    /// `settings reset`.
    pub fn reset_settings(&mut self) -> Result<(), CliError> {
        self.settings.reset(&self.store)
    }

    /// Restart MCP servers from the current settings.
    pub fn reload_mcp(&self) {
        mcp::init_global(&self.settings().mcp_servers);
    }

    /// Stop processes this CLI started. A server that was already running is
    /// left alone because it belongs to the desktop app or the user.
    pub fn shutdown(&mut self) {
        bundled::stop(&self.bundled);
        if let Some(mut child) = self.ollama_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Whether a command can use tools, so MCP servers must be running for it.
///
/// Spawning every configured stdio server is slow and prints failures, so
/// management commands (`sessions`, `settings`, `keys`, `status`, ...) skip it.
/// `status` only reports how many servers are configured.
pub fn needs_mcp(command: &Command) -> bool {
    match command {
        Command::Chat(_) | Command::Prompt(..) | Command::Mcp(_) => true,
        Command::Sessions(_)
        | Command::Models { .. }
        | Command::Model { .. }
        | Command::Settings(_)
        | Command::Keys(_)
        | Command::Presets(_)
        | Command::Memory(_)
        | Command::ShowPrompt { .. }
        | Command::Bundled(_)
        | Command::Ollama(_)
        | Command::Web { .. }
        | Command::Fetch { .. }
        | Command::Shell
        | Command::Completions { .. }
        | Command::Clear
        | Command::Status { .. }
        | Command::About { .. }
        | Command::Help(_)
        | Command::Version => false,
    }
}

/// Dispatch one parsed command.
pub async fn dispatch(command: Command, ctx: &mut CliContext) -> Result<(), CliError> {
    match command {
        Command::Chat(options) => chat::run_chat(ctx, options).await,
        Command::Prompt(options, prompt) => chat::run_prompt(ctx, options, prompt).await,
        Command::Sessions(command) => sessions(ctx, command),
        Command::Models { json } => list_models(ctx.settings(), json).map_err(CliError::from),
        Command::Model { slug } => model(ctx, slug),
        Command::Settings(command) => settings(ctx, command),
        Command::Keys(command) => provider_keys(command),
        Command::Presets(command) => presets(ctx, command),
        Command::Memory(command) => memory_command(ctx, command).await.map_err(CliError::from),
        Command::ShowPrompt {
            mode,
            model,
            workspace,
        } => show_prompt(ctx, mode, model, workspace).map_err(CliError::from),
        Command::Mcp(command) => mcp_command(ctx, command).map_err(CliError::from),
        Command::Bundled(command) => bundled_command(ctx, command).await.map_err(CliError::from),
        Command::Ollama(command) => ollama_command(ctx, command).await.map_err(CliError::from),
        Command::Web { query, json } => web(&query, json).await.map_err(CliError::from),
        Command::Fetch { url } => {
            println!("{}", search::fetch_url(&url).await);
            Ok(())
        }
        Command::Shell => shell().map_err(CliError::from),
        Command::Completions { shell } => {
            print!("{}", crate::args::completions(shell));
            Ok(())
        }
        Command::Clear => {
            output::clear_screen();
            Ok(())
        }
        Command::Status { json } => status(ctx, json).await.map_err(CliError::from),
        Command::About { json } => about(json).map_err(CliError::from),
        Command::Help(topic) => {
            print!("{}", crate::args::help_for(&topic));
            Ok(())
        }
        Command::Version => {
            println!("relay-cli {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
    }
}

// MARK: Sessions

fn sessions(ctx: &mut CliContext, command: SessionsCommand) -> Result<(), CliError> {
    match command {
        SessionsCommand::List {
            archived,
            json,
            limit,
        } => {
            let mut items = if archived {
                ctx.store
                    .list_archived_conversations()
                    .map_err(|error| error.to_string())?
            } else {
                ctx.store
                    .list_conversations()
                    .map_err(|error| error.to_string())?
            };
            if let Some(limit) = limit {
                items.truncate(limit);
            }
            if json {
                return output::json(&items).map_err(CliError::from);
            }
            if items.is_empty() {
                println!(
                    "No {}conversations.",
                    if archived { "archived " } else { "" }
                );
                return Ok(());
            }
            let rows = items
                .iter()
                .enumerate()
                .map(|(index, item)| {
                    vec![
                        (index + 1).to_string(),
                        output::short_id(&item.id),
                        item.title.clone(),
                        item.model_label(),
                        item.message_count.to_string(),
                        output::local_time(item.updated_at),
                        flags(item),
                    ]
                })
                .collect::<Vec<_>>();
            output::table(
                &["#", "ID", "Title", "Model", "Msgs", "Updated", "Flags"],
                &rows,
            );
            Ok(())
        }
        SessionsCommand::Search { query, json } => {
            let items = ctx
                .store
                .search_conversations(&query)
                .map_err(|error| error.to_string())?;
            if json {
                return output::json(&items).map_err(CliError::from);
            }
            if items.is_empty() {
                println!("No conversations matched “{query}”.");
                return Ok(());
            }
            let rows = items
                .iter()
                .map(|item| {
                    vec![
                        output::short_id(&item.id),
                        item.title.clone(),
                        item.model_label(),
                        item.message_count.to_string(),
                        output::local_time(item.updated_at),
                    ]
                })
                .collect::<Vec<_>>();
            output::table(&["ID", "Title", "Model", "Msgs", "Updated"], &rows);
            Ok(())
        }
        SessionsCommand::Show { id, json, thinking } => {
            let summary = resolve_session(&ctx.store, &id)?;
            let messages = ctx
                .store
                .messages(&summary.id)
                .map_err(|error| error.to_string())?;
            if json {
                return output::json(&json!({
                    "conversation": summary,
                    "messages": messages,
                }))
                .map_err(CliError::from);
            }
            println!("{}  [{}]", summary.title, output::short_id(&summary.id));
            println!(
                "{} · {} messages · updated {}",
                summary.model_label(),
                summary.message_count,
                output::local_time(summary.updated_at)
            );
            println!();
            print!(
                "{}",
                chat::render_messages(&messages, thinking, ctx.settings())
            );
            Ok(())
        }
        SessionsCommand::New { model } => {
            let slug = model.unwrap_or_else(|| ctx.settings().default_model.clone());
            if !agent::is_known_model(&slug) {
                return Err(CliError::unknown_model(&slug));
            }
            let id = ctx
                .store
                .create_conversation(&slug)
                .map_err(|error| error.to_string())?;

            println!("{id}");
            eprintln!("New conversation · {slug}");
            Ok(())
        }
        SessionsCommand::Rename { id, title } => {
            let summary = resolve_session(&ctx.store, &id)?;
            ctx.store
                .rename_conversation(&summary.id, &title)
                .map_err(|error| error.to_string())?;
            println!(
                "Renamed {} to “{}”.",
                output::short_id(&summary.id),
                title.trim()
            );
            Ok(())
        }
        SessionsCommand::Pin { id, pinned } => {
            let summary = resolve_session(&ctx.store, &id)?;
            ctx.store
                .set_pinned(&summary.id, pinned)
                .map_err(|error| error.to_string())?;
            println!(
                "{} {}.",
                if pinned { "Pinned" } else { "Unpinned" },
                output::short_id(&summary.id)
            );
            Ok(())
        }
        SessionsCommand::Archive { id, archived } => {
            let summary = resolve_session(&ctx.store, &id)?;
            ctx.store
                .set_archived(&summary.id, archived)
                .map_err(|error| error.to_string())?;
            println!(
                "{} {}.",
                if archived { "Archived" } else { "Unarchived" },
                output::short_id(&summary.id)
            );
            Ok(())
        }
        SessionsCommand::Model { id, slug } => {
            if !agent::is_known_model(&slug) {
                return Err(CliError::unknown_model(&slug));
            }
            let summary = resolve_session(&ctx.store, &id)?;
            // Per-conversation state only: the default model is untouched.
            ctx.store
                .set_conversation_model(&summary.id, &slug)
                .map_err(|error| error.to_string())?;
            println!("{} now uses {slug}.", output::short_id(&summary.id));
            Ok(())
        }
        SessionsCommand::Delete { ids, all, yes } => {
            if all {
                let count = ctx
                    .store
                    .list_conversations()
                    .map_err(|error| error.to_string())?
                    .len();
                let archived = ctx
                    .store
                    .list_archived_conversations()
                    .map_err(|error| error.to_string())?
                    .len();
                let total = count + archived;
                if !output::confirm(
                    &format!("Delete all {total} conversations? This cannot be undone."),
                    yes,
                ) {
                    return Err(output::cancelled().into());
                }
                ctx.store
                    .delete_all_conversations()
                    .map_err(|error| error.to_string())?;
                println!("Deleted {total} conversations.");
                return Ok(());
            }
            let mut resolved = Vec::new();
            for id in &ids {
                resolved.push(resolve_session(&ctx.store, id)?);
            }
            if !output::confirm(
                &format!(
                    "Delete {} conversation{}? This cannot be undone.",
                    resolved.len(),
                    if resolved.len() == 1 { "" } else { "s" }
                ),
                yes,
            ) {
                return Err(output::cancelled().into());
            }
            for summary in &resolved {
                ctx.store
                    .delete_conversation(&summary.id)
                    .map_err(|error| error.to_string())?;
                println!(
                    "Deleted “{}” ({}).",
                    summary.title,
                    output::short_id(&summary.id)
                );
            }
            Ok(())
        }
        SessionsCommand::Export {
            id,
            all,
            output: path,
            copy,
        } => {
            let (label, text) = if all {
                (
                    "all conversations".to_owned(),
                    ctx.store
                        .export_all_markdown()
                        .map_err(|error| error.to_string())?,
                )
            } else {
                let summary = match id {
                    Some(id) => resolve_session(&ctx.store, &id)?,
                    None => ctx
                        .store
                        .latest_conversation()
                        .map_err(|error| error.to_string())?
                        .ok_or_else(|| CliError::not_found("No conversations to export."))?,
                };
                (
                    summary.title.clone(),
                    ctx.store
                        .export_markdown(&summary.id)
                        .map_err(|error| error.to_string())?,
                )
            };

            let mut acted = false;
            if let Some(path) = path {
                write_export(&path, &text)?;
                eprintln!("Exported {label} to {}", path.display());
                acted = true;
            }
            if copy {
                output::copy_to_clipboard(&text)?;
                eprintln!("Copied {label} to the clipboard.");
                acted = true;
            }
            if !acted {
                print!("{text}");
            }
            Ok(())
        }
    }
}

fn flags(summary: &ConversationSummary) -> String {
    let mut parts = Vec::new();
    if summary.pinned {
        parts.push("pinned");
    }
    if summary.archived {
        parts.push("archived");
    }
    parts.join(",")
}

fn write_export(path: &PathBuf, text: &str) -> Result<(), String> {
    std::fs::write(path, text)
        .map_err(|error| format!("could not write {}: {error}", path.display()))
}

/// Resolve a full id, unique prefix, `last`, or a 1-based list index.
pub fn resolve_session(store: &Store, input: &str) -> Result<ConversationSummary, CliError> {
    let input = input.trim();
    if input.is_empty()
        || input.eq_ignore_ascii_case("last")
        || input.eq_ignore_ascii_case("latest")
    {
        return store
            .latest_conversation()
            .map_err(|error| error.to_string())?
            .ok_or_else(|| CliError::not_found("No conversations yet."));
    }

    if let Ok(summary) = store.conversation(input) {
        return Ok(summary);
    }

    let mut all = store
        .list_conversations()
        .map_err(|error| error.to_string())?;
    all.extend(
        store
            .list_archived_conversations()
            .map_err(|error| error.to_string())?,
    );

    let mut matches: Vec<ConversationSummary> = all
        .iter()
        .filter(|summary| summary.id.starts_with(input))
        .cloned()
        .collect();
    match matches.len() {
        1 => return Ok(matches.remove(0)),
        0 => {}
        _ => {
            let choices = matches
                .iter()
                .take(5)
                .map(|summary| format!("{} ({})", output::short_id(&summary.id), summary.title))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(CliError::usage(format!(
                "“{input}” matches {} conversations: {choices}",
                matches.len()
            )));
        }
    }

    if let Ok(index) = input.parse::<usize>()
        && index > 0
        && let Some(summary) = store
            .list_conversations()
            .map_err(|error| error.to_string())?
            .get(index - 1)
    {
        return Ok(summary.clone());
    }

    Err(CliError::not_found(format!(
        "No conversation matches “{input}”."
    )))
}

// MARK: Models

pub fn list_models(settings: &AppSettings, json: bool) -> Result<(), String> {
    let installed = local::installed_ollama_models();
    if json {
        let cloud = models()
            .iter()
            .map(|spec| {
                json!({
                    "slug": spec.slug,
                    "name": spec.name,
                    "provider": spec.provider.id(),
                    "provider_label": spec.provider.label(),
                    "tagline": spec.tagline,
                    "context_window": spec.context_window,
                    "max_input": spec.max_input,
                    "max_output": spec.max_output,
                    "reasoning": spec.reasoning,
                })
            })
            .collect::<Vec<_>>();
        let bundled_models = bundled::BundledVariant::all()
            .iter()
            .map(|variant| {
                json!({
                    "slug": format!("local/{}", variant.id()),
                    "name": variant.display_name(),
                    "downloaded": bundled::downloaded(*variant),
                    "tagline": variant.tagline(),
                    "context_window": settings.bundled_context_size.max(512),
                    "reasoning": ReasoningKind::Toggle,
                })
            })
            .collect::<Vec<_>>();
        let curated = local::CURATED
            .iter()
            .map(|model| {
                json!({
                    "slug": format!("ollama/{}", model.tag),
                    "tag": model.tag,
                    "name": model.name,
                    "license": model.license,
                    "installed": local::installed(model.tag),
                    "reasoning": ReasoningKind::Toggle,
                })
            })
            .collect::<Vec<_>>();
        return output::json(&json!({
            "cloud": cloud,
            "bundled": bundled_models,
            "local": {
                "base_url": settings.local_base_url,
                "model": settings.local_model,
            },
            "ollama": {
                "base_url": settings.ollama_base_url,
                "model": settings.ollama_model,
                "installed": installed,
                "curated": curated,
            },
        }));
    }

    output::heading("Cloud models");
    for provider in Provider::CLOUD {
        println!("{}", provider.label());
        for spec in models().iter().filter(|spec| spec.provider == provider) {
            println!(
                "  {:<26} {:<26} {:>9} ctx · {}",
                spec.slug,
                spec.name,
                relay_core::format_tokens_exact(u64::from(spec.context_window)),
                reasoning_kind_label(spec.reasoning)
            );
            println!("  {:<26} {}", "", output::truncate(spec.tagline, 90));
        }
    }

    output::heading("Bundled local models (strictly opt-in downloads)");
    for variant in bundled::BundledVariant::all() {
        println!(
            "  {:<46} {} · {} · {} ctx",
            format!("local/{}", variant.id()),
            if bundled::downloaded(variant) {
                "downloaded"
            } else {
                "not downloaded"
            },
            variant.display_name(),
            relay_core::format_tokens_exact(u64::from(settings.bundled_context_size.max(512)))
        );
    }

    output::heading("OpenAI-compatible endpoint");
    let local_model = settings.local_model.trim();
    let local_is_bundled = !local_model.is_empty()
        && (bundled::BundledVariant::from_id(local_model).is_some()
            || bundled::BundledVariant::from_model_slug(&format!("local/{local_model}")).is_some());
    if local_model.is_empty() || local_is_bundled {
        println!("  No local model configured (settings set local_model <name>).");
    } else {
        println!(
            "  local/{} · {} · {} context · reasoning not supported",
            local_model,
            settings.local_base_url,
            format_tokens_exact(u64::from(
                relay_core::ModelSelection::openai_compatible(local_model).context_window
            ))
        );
    }

    output::heading("Ollama models");
    let configured_ollama = settings.ollama_model.trim();
    if configured_ollama.is_empty() && installed.is_empty() {
        println!("  No installed models detected (Ollama may be stopped).");
    } else {
        if !configured_ollama.is_empty() && !installed.iter().any(|name| name == configured_ollama)
        {
            println!("  ollama/{configured_ollama} · configured · on/off reasoning");
        }
        for name in &installed {
            println!("  ollama/{name} · on/off reasoning");
        }
    }
    let mut installable = Vec::new();
    for model in local::CURATED {
        if !local::installed(model.tag) {
            installable.push(format!(
                "  ollama/{:<24} {} · {}",
                model.tag, model.name, model.license
            ));
        }
    }
    if !installable.is_empty() {
        println!("  Installable (needs download):");
        for line in installable {
            println!("{line}");
        }
    }
    Ok(())
}

fn model(ctx: &mut CliContext, slug: Option<String>) -> Result<(), CliError> {
    if let Some(slug) = slug {
        if !agent::is_known_model(&slug) {
            return Err(CliError::unknown_model(&slug));
        }
        // The explicit, persistent way to change the default model.
        ctx.persist(|settings| {
            settings.default_model.clone_from(&slug);
            Ok(())
        })?;
        println!("Default model: {slug}");
        return Ok(());
    }
    let current = agent::resolve_model(&ctx.settings().default_model);
    println!("{}", current.slug);
    eprintln!(
        "{} · {} · {} context · model max output {}",
        current.name,
        current.provider.label(),
        relay_core::format_tokens_exact(u64::from(agent::context_window(ctx.settings(), &current))),
        format_tokens_exact(u64::from(current.max_output))
    );
    eprintln!(
        "reasoning {} ({}) · temperature {:.2} · output cap {} · preset {}",
        agent::effective_reasoning(ctx.settings(), &current).label(),
        reasoning_kind_label(current.reasoning),
        ctx.settings().temperature,
        output::token_limit(ctx.settings().max_output_tokens),
        ctx.settings().active_preset_id
    );
    Ok(())
}

// MARK: Settings

fn settings(ctx: &mut CliContext, command: SettingsCommand) -> Result<(), CliError> {
    match command {
        SettingsCommand::Show { json } => {
            let value = serde_json::to_value(ctx.settings()).map_err(|error| error.to_string())?;
            if json {
                return output::json(&value).map_err(CliError::from);
            }
            output::heading("Relay settings");
            if let Some(object) = value.as_object() {
                for (key, value) in object {
                    println!("{:<28} {}", key, format_setting(value));
                }
            }
            println!();
            println!("Database: {}", ctx.store.path().display());
            Ok(())
        }
        SettingsCommand::Get { key } => {
            let key = canonical_setting_key(&key);
            if key == "interaction_mode" {
                return Err(CliError::usage(format!("interaction_mode {MODE_REMOVED}")));
            }
            let value = serde_json::to_value(ctx.settings()).map_err(|error| error.to_string())?;
            let value = value
                .get(key)
                .ok_or_else(|| CliError::usage(format!("Unknown setting: {key}")))?;
            match value {
                Value::String(text) => println!("{text}"),
                other => println!("{}", output::json_compact(other)),
            }
            Ok(())
        }
        SettingsCommand::Set { key, value } => set_setting(ctx, &key, &value),
        SettingsCommand::Reset { yes } => {
            if !output::confirm(
                "Reset every preference to its default? Conversations, keys, and presets are kept.",
                yes,
            ) {
                return Err(output::cancelled().into());
            }
            ctx.reset_settings()?;
            println!("Settings reset to defaults.");
            Ok(())
        }
        SettingsCommand::Path => {
            println!("data:     {}", data_dir()?.display());
            println!("database: {}", ctx.store.path().display());
            Ok(())
        }
    }
}

fn data_dir() -> Result<PathBuf, String> {
    relay_store::default_data_dir().map_err(|error| error.to_string())
}

fn format_setting(value: &Value) -> String {
    match value {
        Value::String(text) => {
            if !text.is_empty() && !text.chars().any(char::is_whitespace) && text.len() <= 80 {
                text.clone()
            } else {
                output::json_compact(text)
            }
        }
        other => output::json_compact(other),
    }
}

/// Canonical setting name, accepting the friendly aliases used in chat flags.
fn canonical_setting_key(key: &str) -> &str {
    let key = key.trim();
    match key {
        "max_output" | "max-output" | "max_tokens" | "max-tokens" => "max_output_tokens",
        "compact_at" | "compact-at" | "compaction" | "compaction_trigger" => {
            "compaction_trigger_tokens"
        }
        "reasoning_effort" | "reasoning-effort" => "reasoning",
        "instructions" | "custom-instructions" => "custom_instructions",
        "preset" | "personality" => "active_preset_id",
        "ollama_url" => "ollama_base_url",
        "local_url" => "local_base_url",
        "thinking" => "show_thinking",
        _ => key,
    }
}

fn set_setting(ctx: &mut CliContext, key: &str, value: &str) -> Result<(), CliError> {
    let key = canonical_setting_key(key);
    if key == "interaction_mode" {
        return Err(CliError::usage(format!("interaction_mode {MODE_REMOVED}")));
    }
    let value = value.trim();
    // Existence checks need the store, so they happen before the closure that
    // is applied to the stored and the effective settings.
    if key == "default_model" && !agent::is_known_model(value) {
        return Err(CliError::unknown_model(value));
    }
    if key == "active_preset_id" && !preset_exists(ctx, value)? {
        return Err(CliError::unknown_preset(value));
    }
    ctx.persist(|settings| apply_setting(settings, key, value).map_err(CliError::usage))?;
    let settings = ctx.settings();
    if key == "temperature" {
        println!("temperature = {:.2}", settings.temperature);
    } else {
        let snapshot = serde_json::to_value(settings).map_err(|error| error.to_string())?;
        let shown = snapshot
            .get(key)
            .map(format_setting)
            .unwrap_or_else(|| format_setting(&Value::String(value.to_owned())));
        println!("{key} = {shown}");
    }
    Ok(())
}

/// Assign one setting by name. Pure, so it can run on any copy of the
/// settings; a failure means a bad key or value (the caller reports usage).
fn apply_setting(settings: &mut AppSettings, key: &str, value: &str) -> Result<(), String> {
    match key {
        "default_model" => settings.default_model = value.to_owned(),
        "appearance" => settings.appearance = parse_appearance(value)?,
        "agent_mode" => settings.agent_mode = parse_agent_mode(value)?,
        "tool_approval" => settings.tool_approval = parse_approval(value)?,
        "reasoning" => settings.reasoning = parse_reasoning(value)?,
        "temperature" => settings.temperature = parse_temperature(value)?,
        "max_output_tokens" => {
            settings.max_output_tokens = parse_max_output_tokens(value)?;
        }
        "compaction_trigger_tokens" => {
            settings.compaction_trigger_tokens = relay_core::parse_trigger(value)?;
        }
        "max_agent_iterations" => {
            let parsed: u32 = value
                .parse()
                .map_err(|_| "max_agent_iterations must be an integer".to_owned())?;
            if !(relay_core::MIN_AGENT_ITERATIONS..=relay_core::MAX_AGENT_ITERATIONS)
                .contains(&parsed)
            {
                return Err(format!(
                    "max_agent_iterations must be between {} and {}",
                    relay_core::MIN_AGENT_ITERATIONS,
                    relay_core::MAX_AGENT_ITERATIONS
                ));
            }
            settings.max_agent_iterations = parsed;
        }
        "custom_instructions" => settings.custom_instructions = value.to_owned(),
        "active_preset_id" => settings.active_preset_id = value.to_owned(),
        "show_thinking" => settings.show_thinking = parse_bool(value)?,
        "send_on_enter" => settings.send_on_enter = parse_bool(value)?,
        "clear_on_start" => settings.clear_on_start = parse_bool(value)?,
        "ollama_base_url" => settings.ollama_base_url = value.to_owned(),
        "ollama_model" => settings.ollama_model = value.to_owned(),
        "local_base_url" => settings.local_base_url = value.to_owned(),
        "local_model" => settings.local_model = value.to_owned(),
        "bundled_model_variant" => {
            let variant = bundled::BundledVariant::from_id(value)
                .ok_or_else(|| "bundled_model_variant must be standard or uncensored".to_owned())?;
            settings.bundled_model_variant = variant.id().to_owned();
        }
        "bundled_context_size" => {
            settings.bundled_context_size = value
                .parse()
                .map_err(|_| "bundled_context_size must be an integer".to_owned())?;
        }
        "mcp_servers" => {
            let configs: Vec<McpServerConfig> = serde_json::from_str(value)
                .map_err(|error| format!("mcp_servers must be a JSON array: {error}"))?;
            validate_mcp_configs(&configs)?;
            settings.mcp_servers = configs;
        }
        "font_family" => settings.font_family = value.to_owned(),
        "mono_font_family" => settings.mono_font_family = value.to_owned(),
        "font_size" => {
            settings.font_size = value
                .parse()
                .map_err(|_| "font_size must be a number".to_owned())?;
        }
        "color_preset" => {
            let parsed = value.parse::<ColorPreset>().unwrap_or_default();
            if parsed == ColorPreset::Default
                && !value.eq_ignore_ascii_case("default")
                && !value.eq_ignore_ascii_case("system")
            {
                return Err(format!(
                    "Unknown color preset: {value} (default, ocean, forest, rose, amber, violet, graphite)"
                ));
            }
            settings.color_preset = parsed;
        }
        "onboarding_complete" => settings.onboarding_complete = parse_bool(value)?,
        "last_memory_summary_at" => {
            settings.last_memory_summary_at = value
                .parse()
                .map_err(|_| "last_memory_summary_at must be a timestamp".to_owned())?;
        }
        other => {
            return Err(format!(
                "Unknown setting: {other}\n\n{}",
                crate::args::settings_help()
            ));
        }
    }
    Ok(())
}

fn parse_bool(value: &str) -> Result<bool, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err("value must be true or false".to_owned()),
    }
}

/// Parse and validate a sampling temperature.
pub fn parse_temperature(value: &str) -> Result<f64, String> {
    let parsed: f64 = value
        .trim()
        .parse()
        .map_err(|_| "temperature must be a number between 0 and 2".to_owned())?;
    if !parsed.is_finite() || !(0.0..=2.0).contains(&parsed) {
        return Err("temperature must be between 0 and 2".to_owned());
    }
    Ok(parsed)
}

/// Parse and validate an output cap. Zero means the model default.
pub fn parse_max_output_tokens(value: &str) -> Result<u32, String> {
    let parsed: u32 = value
        .trim()
        .parse()
        .map_err(|_| "max_output_tokens must be an integer".to_owned())?;
    if parsed > 1_000_000 {
        return Err("max_output_tokens must be 1,000,000 or less".to_owned());
    }
    Ok(parsed)
}

/// Human-readable reasoning capability for a model.
pub fn reasoning_kind_label(kind: ReasoningKind) -> &'static str {
    match kind {
        ReasoningKind::None => "not supported",
        ReasoningKind::Effort => "effort levels",
        ReasoningKind::Toggle => "on/off switch",
    }
}

/// Whether a preset id names a stored or built-in personality.
pub fn preset_exists(ctx: &CliContext, id: &str) -> Result<bool, String> {
    if relay_core::find_builtin_preset(id).is_some() {
        return Ok(true);
    }
    Ok(ctx
        .store
        .presets()
        .map_err(|error| error.to_string())?
        .iter()
        .any(|preset| preset.id == id))
}

fn parse_appearance(value: &str) -> Result<relay_core::Appearance, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "system" | "auto" => Ok(relay_core::Appearance::System),
        "light" => Ok(relay_core::Appearance::Light),
        "dark" => Ok(relay_core::Appearance::Dark),
        _ => Err("appearance must be system, light, or dark".to_owned()),
    }
}

fn parse_agent_mode(value: &str) -> Result<AgentMode, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "plan" => Ok(AgentMode::Plan),
        "build" => Ok(AgentMode::Build),
        _ => Err("agent_mode must be plan or build".to_owned()),
    }
}

pub fn parse_approval(value: &str) -> Result<ToolApproval, String> {
    match value.trim().to_ascii_lowercase().replace('_', "-").as_str() {
        "none" | "ask" => Ok(ToolApproval::None),
        "non-destructive" | "nondestructive" | "safe" => Ok(ToolApproval::NonDestructive),
        "all" | "auto" => Ok(ToolApproval::All),
        _ => Err("tool_approval must be none, non-destructive, or all".to_owned()),
    }
}

/// Shown for the removed Chat/Work mode (`/mode`, `settings get/set
/// interaction_mode`). One-release deprecation shim; delete with the others.
pub const MODE_REMOVED: &str =
    "removed: Relay is always agentic; use /plan or /build (or --plan/--build)";

pub fn parse_reasoning(value: &str) -> Result<ReasoningEffort, String> {
    ReasoningEffort::ALL
        .iter()
        .copied()
        .find(|effort| effort.label().eq_ignore_ascii_case(value.trim()))
        .ok_or_else(|| "reasoning must be off, low, medium, high, or max".to_owned())
}

// MARK: Keys

fn provider_keys(command: KeysCommand) -> Result<(), CliError> {
    match command {
        KeysCommand::List => {
            let rows = Provider::ALL
                .iter()
                .filter(|provider| **provider != Provider::Ollama)
                .map(|provider| {
                    let source = keys::source(*provider);
                    vec![
                        provider.id().to_owned(),
                        provider.label().to_owned(),
                        source.label().to_owned(),
                        keys::environment_hint(*provider),
                    ]
                })
                .collect::<Vec<_>>();
            output::table(&["Provider", "Service", "Source", "Fallback"], &rows);
            Ok(())
        }
        KeysCommand::Set { provider, value } => {
            let provider = parse_provider(&provider)?;
            let value = match value {
                Some(value) => value,
                None => {
                    output::read_secret(&format!("{} API key (blank clears): ", provider.label()))?
                }
            };
            keys::save(provider, &value).map_err(CliError::auth)?;
            if value.trim().is_empty() {
                println!("Cleared the {} key.", provider.label());
            } else {
                println!(
                    "Saved the {} key ({}) .",
                    provider.label(),
                    keys::source(provider).label()
                );
            }
            Ok(())
        }
        KeysCommand::Clear { provider, yes } => {
            let provider = parse_provider(&provider)?;
            if !output::confirm(
                &format!("Remove the stored {} API key?", provider.label()),
                yes,
            ) {
                return Err(output::cancelled().into());
            }
            keys::clear(provider).map_err(CliError::auth)?;
            println!("Cleared the {} key.", provider.label());
            Ok(())
        }
    }
}

fn parse_provider(value: &str) -> Result<Provider, CliError> {
    match value.trim().to_ascii_lowercase().as_str() {
        "gemini" | "google" => Ok(Provider::Gemini),
        "anthropic" | "claude" => Ok(Provider::Anthropic),
        "openai" | "gpt" => Ok(Provider::OpenAi),
        "local" | "local-endpoint" | "openai-compatible" | "openai_compatible" => {
            Ok(Provider::OpenAiCompatible)
        }
        "ollama" => Err(CliError::usage("Ollama models do not need an API key")),
        other => Err(CliError::usage(format!(
            "Unknown provider: {other} (gemini, anthropic, openai, local)"
        ))),
    }
}

// MARK: Presets

fn presets(ctx: &mut CliContext, command: PresetsCommand) -> Result<(), CliError> {
    match command {
        PresetsCommand::List { json } => {
            let presets = ctx.store.presets().map_err(|error| error.to_string())?;
            if json {
                return output::json(&presets).map_err(CliError::from);
            }
            let rows = presets
                .iter()
                .map(|preset| {
                    vec![
                        preset.id.clone(),
                        preset.name.clone(),
                        if preset.builtin {
                            "built-in".to_owned()
                        } else {
                            "custom".to_owned()
                        },
                        preset.description.clone(),
                    ]
                })
                .collect::<Vec<_>>();
            output::table(&["ID", "Name", "Kind", "Description"], &rows);
            Ok(())
        }
        PresetsCommand::Show { id, json } => {
            let preset = find_preset(ctx, &id)?;
            if json {
                return output::json(&preset).map_err(CliError::from);
            }
            println!("{}  [{}]", preset.name, preset.id);
            println!(
                "{}{}",
                preset.description,
                if preset.builtin { " · built-in" } else { "" }
            );
            println!();
            println!("{}", preset.instructions);
            Ok(())
        }
        PresetsCommand::Use { id } => {
            let preset = find_preset(ctx, &id)?;
            ctx.persist(|settings| {
                settings.active_preset_id.clone_from(&preset.id);
                Ok(())
            })?;
            println!("Active personality: {} ({})", preset.name, preset.id);
            Ok(())
        }
        PresetsCommand::Create {
            name,
            description,
            instructions,
        } => {
            let preset = PersonalityPreset {
                id: uuid::Uuid::new_v4().to_string(),
                name: name.trim().to_owned(),
                description,
                instructions,
                builtin: false,
            };
            if preset.name.is_empty() {
                return Err(CliError::usage("A preset needs a name."));
            }
            ctx.store
                .save_preset(&preset)
                .map_err(|error| error.to_string())?;
            println!("{}", preset.id);
            eprintln!("Created preset “{}”.", preset.name);
            Ok(())
        }
        PresetsCommand::Edit {
            id,
            name,
            description,
            instructions,
        } => {
            let mut preset = find_preset(ctx, &id)?;
            if preset.builtin {
                return Err(CliError::usage(
                    "Built-in presets are read-only; duplicate it first with `presets duplicate`.",
                ));
            }
            if let Some(name) = name {
                if name.trim().is_empty() {
                    return Err(CliError::usage("A preset needs a name."));
                }
                preset.name = name;
            }
            if let Some(description) = description {
                preset.description = description;
            }
            if let Some(instructions) = instructions {
                preset.instructions = instructions;
            }
            ctx.store
                .save_preset(&preset)
                .map_err(|error| error.to_string())?;
            println!("Updated preset “{}”.", preset.name);
            Ok(())
        }
        PresetsCommand::Duplicate { id, name } => {
            let source = find_preset(ctx, &id)?;
            let preset = PersonalityPreset {
                id: uuid::Uuid::new_v4().to_string(),
                name: name.unwrap_or_else(|| format!("{} copy", source.name)),
                description: source.description,
                instructions: source.instructions,
                builtin: false,
            };
            ctx.store
                .save_preset(&preset)
                .map_err(|error| error.to_string())?;
            println!("{}", preset.id);
            eprintln!("Duplicated to “{}”.", preset.name);
            Ok(())
        }
        PresetsCommand::Delete { id, yes } => {
            let preset = find_preset(ctx, &id)?;
            if preset.builtin {
                return Err(CliError::usage(
                    "Built-in presets cannot be deleted; duplicate it to customize.",
                ));
            }
            if !output::confirm(&format!("Delete preset “{}”?", preset.name), yes) {
                return Err(output::cancelled().into());
            }
            ctx.store
                .delete_preset(&preset.id)
                .map_err(|error| error.to_string())?;
            // Only the stored default matters: a preset deleted while it is
            // this run's override simply stops resolving.
            if ctx.settings().active_preset_id == preset.id {
                ctx.persist(|settings| {
                    if settings.active_preset_id == preset.id {
                        "balanced".clone_into(&mut settings.active_preset_id);
                    }
                    Ok(())
                })?;
            }
            println!("Deleted preset “{}”.", preset.name);
            Ok(())
        }
    }
}

fn find_preset(ctx: &CliContext, id: &str) -> Result<PersonalityPreset, CliError> {
    let presets = ctx.store.presets().map_err(|error| error.to_string())?;
    presets
        .iter()
        .find(|preset| preset.id == id)
        .cloned()
        .or_else(|| relay_core::find_builtin_preset(id))
        .ok_or_else(|| CliError::unknown_preset(id))
}

// MARK: Memory

/// `relay prompt show`: print the system prompt a turn would send now. MCP
/// servers are not started for this command, so their tools are not listed.
fn show_prompt(
    ctx: &mut CliContext,
    mode: Option<relay_core::AgentMode>,
    model: Option<String>,
    workspace: Option<std::path::PathBuf>,
) -> Result<(), String> {
    let mut settings = ctx.settings().clone();
    if let Some(mode) = mode {
        settings.agent_mode = mode;
    }
    let slug = model.unwrap_or_else(|| settings.default_model.clone());
    if !agent::is_known_model(&slug) {
        return Err(format!("unknown model: {slug}"));
    }
    let model = agent::resolve_model(&slug);
    let workspace = match workspace {
        Some(dir) => Some(crate::chat::resolve_workspace_dir(&dir, None)?),
        None => ctx.workspace.clone(),
    };
    let presets = ctx.store.presets().map_err(|error| error.to_string())?;
    let memories = relay_engine::memory::prompt_memories(&ctx.store, workspace.as_ref());
    let text = agent::system_prompt_text(
        &settings,
        &model,
        &presets,
        &memories,
        workspace.as_ref(),
        relay_core::FrontEnd::Cli,
        true,
    );
    if !settings.mcp_servers.is_empty() {
        eprintln!(
            "note: MCP servers are not started for this command, so their tools are not listed."
        );
    }
    println!("{text}");
    Ok(())
}

/// The workspace a memory command applies to: `-C DIR`, else the one the CLI
/// started in (the same resolution `relay prompt show` uses).
fn memory_workspace(
    ctx: &CliContext,
    dir: Option<&std::path::Path>,
) -> Result<Option<relay_core::Workspace>, String> {
    match dir {
        Some(dir) => Ok(Some(crate::chat::resolve_workspace_dir(dir, None)?)),
        None => Ok(ctx.workspace.clone()),
    }
}

/// `(scope/kind[, pinned])`: the compact tag shown next to a memory.
pub(crate) fn memory_tag(memory: &relay_core::Memory) -> String {
    let scope = match memory.scope {
        relay_core::MemoryScope::Global => "global",
        relay_core::MemoryScope::Workspace(_) => "ws",
    };
    let pinned = if memory.pinned { ", pinned" } else { "" };
    format!("({scope}/{}{pinned})", memory.kind)
}

/// One list line: `[id] (scope/kind) text`.
pub(crate) fn memory_line(memory: &relay_core::Memory) -> String {
    format!(
        "[{}] {} {}",
        output::short_id(&memory.id),
        memory_tag(memory),
        memory.content
    )
}

fn memory_json(memory: &relay_core::Memory) -> serde_json::Value {
    json!({
        "id": memory.id,
        "content": memory.content,
        "scope": memory.scope.to_db_string(),
        "kind": memory.kind.as_str(),
        "source": memory.source.as_str(),
        "pinned": memory.pinned,
        "created_at": memory.created_at,
        "updated_at": memory.updated_at,
        "last_used_at": memory.last_used_at,
    })
}

/// The single memory whose id starts with `prefix`.
pub(crate) fn find_memory(
    store: &relay_store::Store,
    prefix: &str,
) -> Result<relay_core::Memory, String> {
    let memories = store
        .list_memories(&relay_store::MemoryFilter::all())
        .map_err(|error| error.to_string())?;
    let mut matches = memories
        .into_iter()
        .filter(|memory| !prefix.is_empty() && memory.id.starts_with(prefix));
    match (matches.next(), matches.next()) {
        (Some(memory), None) => Ok(memory),
        (None, _) => Err(format!("No memory matches “{prefix}”.")),
        _ => Err(format!(
            "“{prefix}” matches more than one memory; use more characters."
        )),
    }
}

/// The memories `relay memory list` and `/memory` show by default: global
/// ones plus the current workspace's.
pub(crate) fn default_memory_filter(
    workspace: Option<&relay_core::Workspace>,
) -> relay_store::MemoryFilter {
    match workspace {
        Some(workspace) => relay_store::MemoryFilter {
            scope: Some(relay_core::MemoryScope::workspace(workspace.root())),
            include_global: true,
            query: None,
        },
        None => relay_store::MemoryFilter::global(),
    }
}

async fn memory_command(ctx: &mut CliContext, command: MemoryCommand) -> Result<(), String> {
    match command {
        MemoryCommand::List {
            json,
            all,
            workspace,
            dir,
            search,
        } => {
            let current = memory_workspace(ctx, dir.as_deref())?;
            let mut filter = if all {
                relay_store::MemoryFilter::all()
            } else if workspace {
                let current = current
                    .as_ref()
                    .ok_or_else(|| "no workspace here; use -C DIR".to_owned())?;
                relay_store::MemoryFilter {
                    scope: Some(relay_core::MemoryScope::workspace(current.root())),
                    ..relay_store::MemoryFilter::default()
                }
            } else {
                default_memory_filter(current.as_ref())
            };
            filter.query = search;
            let memories = ctx
                .store
                .list_memories(&filter)
                .map_err(|error| error.to_string())?;
            if json {
                let items = memories.iter().map(memory_json).collect::<Vec<_>>();
                return output::json(&items);
            }
            if memories.is_empty() {
                println!("No cross-session memories yet.");
                return Ok(());
            }
            for memory in &memories {
                println!("{}", memory_line(memory));
            }
            Ok(())
        }
        MemoryCommand::Add {
            text,
            workspace,
            pin,
            kind,
            dir,
        } => {
            let scope = if workspace {
                let current = memory_workspace(ctx, dir.as_deref())?
                    .ok_or_else(|| "no workspace here; use -C DIR".to_owned())?;
                relay_core::MemoryScope::workspace(current.root())
            } else {
                relay_core::MemoryScope::Global
            };
            let memory = ctx
                .store
                .add_memory(relay_store::NewMemory {
                    content: text,
                    scope,
                    kind: kind.unwrap_or_default(),
                    source: relay_core::MemorySource::User,
                    pinned: pin,
                })
                .map_err(|error| error.to_string())?;
            println!("{}", output::short_id(&memory.id));
            eprintln!("Remembered.");
            Ok(())
        }
        MemoryCommand::Delete { id, yes } => {
            let memory = find_memory(&ctx.store, &id)?;
            if !output::confirm(
                &format!(
                    "Forget this memory?\n  {}",
                    output::truncate(&memory.content, 160)
                ),
                yes,
            ) {
                return Err(output::cancelled());
            }
            ctx.store
                .delete_memory(&memory.id)
                .map_err(|error| error.to_string())?;
            println!("Memory forgotten.");
            Ok(())
        }
        MemoryCommand::Summarize { force } => chat::summarize_memory(ctx, force).await,
    }
}

// MARK: MCP

fn mcp_command(ctx: &mut CliContext, command: McpCommand) -> Result<(), String> {
    match command {
        McpCommand::List { json } => {
            let servers = &ctx.settings().mcp_servers;
            if json {
                return output::json(servers);
            }
            if servers.is_empty() {
                println!("No MCP servers configured. Add one with `relay-cli mcp add`.");
                return Ok(());
            }
            let rows = servers
                .iter()
                .map(|server| {
                    vec![
                        server.name.clone(),
                        server.command.clone(),
                        server.args.join(" "),
                        server.env.join(" "),
                    ]
                })
                .collect::<Vec<_>>();
            output::table(&["Name", "Command", "Arguments", "Environment"], &rows);
            Ok(())
        }
        McpCommand::Tools { json } => {
            let tools = mcp::global_tools();
            if json {
                return output::json(&tools);
            }
            if tools.is_empty() {
                println!("No MCP tools are available.");
                return Ok(());
            }
            let rows = tools
                .iter()
                .map(|tool| vec![tool.name.clone(), output::truncate(&tool.description, 80)])
                .collect::<Vec<_>>();
            output::table(&["Tool", "Description"], &rows);
            Ok(())
        }
        McpCommand::Call { tool, arguments } => {
            let arguments: Value = serde_json::from_str(&arguments)
                .map_err(|error| format!("arguments must be JSON: {error}"))?;
            let output = match mcp::global_call(&tool, arguments.clone()) {
                Some(output) => output,
                None => {
                    ctx.reload_mcp();
                    mcp::global_call(&tool, arguments)
                        .ok_or_else(|| format!("MCP tool not found: {tool}"))?
                }
            };
            println!("{output}");
            Ok(())
        }
        McpCommand::Add {
            name,
            command,
            args,
            env,
        } => {
            let config = McpServerConfig {
                name,
                command,
                args,
                env,
            };
            validate_mcp_configs(std::slice::from_ref(&config))?;
            let added = config.name.clone();
            ctx.persist(|settings| {
                settings
                    .mcp_servers
                    .retain(|server| server.name != config.name);
                settings.mcp_servers.push(config.clone());
                Ok(())
            })?;
            ctx.reload_mcp();
            println!(
                "Added MCP server “{added}”; {} tools available.",
                mcp::global_tools().len()
            );
            Ok(())
        }
        McpCommand::Remove { name, yes } => {
            if !ctx
                .settings()
                .mcp_servers
                .iter()
                .any(|server| server.name == name)
            {
                return Err(format!("No MCP server named “{name}”."));
            }
            if !output::confirm(&format!("Remove MCP server “{name}”?"), yes) {
                return Err(output::cancelled());
            }
            ctx.persist(|settings| {
                settings.mcp_servers.retain(|server| server.name != name);
                Ok(())
            })?;
            ctx.reload_mcp();
            println!("Removed MCP server “{name}”.");
            Ok(())
        }
        McpCommand::Reload => {
            ctx.reload_mcp();
            println!(
                "Reloaded {} MCP server{}; {} tools available.",
                ctx.settings().mcp_servers.len(),
                if ctx.settings().mcp_servers.len() == 1 {
                    ""
                } else {
                    "s"
                },
                mcp::global_tools().len()
            );
            Ok(())
        }
    }
}

fn validate_mcp_configs(configs: &[McpServerConfig]) -> Result<(), String> {
    let mut names = std::collections::HashSet::new();
    for config in configs {
        if config.name.trim().is_empty() {
            return Err("Every MCP server needs a name.".to_owned());
        }
        if config.name.contains("__") {
            return Err("MCP server names cannot contain “__”.".to_owned());
        }
        if config.command.trim().is_empty() {
            return Err(format!("MCP server “{}” needs a command.", config.name));
        }
        if !names.insert(config.name.clone()) {
            return Err(format!("Duplicate MCP server name: {}", config.name));
        }
    }
    Ok(())
}

// MARK: Bundled models

async fn bundled_command(ctx: &mut CliContext, command: BundledCommand) -> Result<(), String> {
    match command {
        BundledCommand::Status { json } => {
            let status = bundled_status(ctx).await;
            if json {
                return output::json(&status);
            }
            output::heading("Bundled Nemotron");
            println!("Selected variant: {}", ctx.settings().bundled_model_variant);
            println!(
                "Model downloaded: {}",
                yes_no(status["downloaded"].as_bool())
            );
            if let Some(path) = status["model_path"].as_str() {
                println!("Model path:       {path}");
            }
            println!(
                "llama-server:     {}",
                yes_no(status["llama_server"].as_bool())
            );
            println!("Running:          {}", yes_no(status["running"].as_bool()));
            if status["running"].as_bool() == Some(true) {
                println!("Endpoint:         {}", bundled::endpoint());
            }
            if let Some(message) = status["message"].as_str()
                && !message.is_empty()
            {
                println!("State:            {message}");
            }
            if let Some(error) = status["error"].as_str() {
                println!("Error:            {error}");
            }
            Ok(())
        }
        BundledCommand::Prepare { variant, yes } => {
            let variant = bundled::BundledVariant::from_id(&variant)
                .ok_or_else(|| "variant must be standard or uncensored".to_owned())?;
            if bundled::probe_running_variant(variant).await {
                println!(
                    "Bundled server is already running at {}.",
                    bundled::endpoint()
                );
                return Ok(());
            }
            let need_download = !bundled::downloaded(variant);
            let need_server = bundled::llama_server_path().is_none();
            if (need_download || need_server) && !yes {
                if need_download {
                    eprintln!(
                        "This downloads {} from:\n  {}\nto {}",
                        variant.download_label(),
                        variant.gguf_url(),
                        bundled::model_path_for(variant)
                            .map(|path| path.display().to_string())
                            .unwrap_or_else(|| "the Relay data directory".to_owned())
                    );
                }
                if need_server {
                    eprintln!(
                        "It also downloads a llama.cpp llama-server build (Vulkan, ~{} MB).",
                        50
                    );
                }
                if !output::confirm(
                    "Download and run the bundled model? This is a large network transfer.",
                    false,
                ) {
                    return Err(output::cancelled());
                }
            }
            chat::prepare_bundled(ctx, variant, ctx.settings().bundled_context_size).await?;
            println!("Bundled model ready at {}.", bundled::endpoint());
            println!("Press Ctrl+C to stop the server.");
            let _ = tokio::signal::ctrl_c().await;
            bundled::stop(&ctx.bundled);
            Ok(())
        }
        BundledCommand::Path => {
            let variant = selected_bundled_variant(ctx.settings());
            println!(
                "model: {}",
                bundled::model_path_for(variant)
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "unavailable".to_owned())
            );
            println!(
                "server: {}",
                bundled::llama_server_path()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "not installed".to_owned())
            );
            println!("endpoint: {}", bundled::endpoint());
            Ok(())
        }
    }
}

fn yes_no(value: Option<bool>) -> &'static str {
    if value == Some(true) { "yes" } else { "no" }
}

fn selected_bundled_variant(settings: &AppSettings) -> bundled::BundledVariant {
    bundled::BundledVariant::from_id(&settings.bundled_model_variant)
        .or_else(|| bundled::BundledVariant::from_model_slug(&settings.local_model))
        .unwrap_or(bundled::DEFAULT_VARIANT)
}

async fn bundled_status(ctx: &CliContext) -> Value {
    let variant = selected_bundled_variant(ctx.settings());
    let status = ctx
        .bundled
        .lock()
        .map(|state| state.status())
        .unwrap_or_default();
    let running = bundled::probe_running().await;
    let running_variant = bundled::running_variant().await;
    json!({
        "variant": variant.id(),
        "name": variant.display_name(),
        "downloaded": bundled::downloaded(variant),
        "model_path": bundled::model_path_for(variant).map(|path| path.display().to_string()),
        "llama_server": bundled::llama_server_path().map(|path| path.display().to_string()),
        "running": running,
        "running_variant": running_variant.map(|running| running.id()),
        "endpoint": bundled::endpoint(),
        "message": status.message,
        "error": status.error,
        "progress": status.progress,
        "in_process_ready": status.ready,
    })
}

// MARK: Ollama

async fn ollama_command(ctx: &mut CliContext, command: OllamaCommand) -> Result<(), String> {
    match command {
        OllamaCommand::Status { json } => {
            let reachable = local::ollama_reachable(&ctx.settings().ollama_base_url).await;
            let installed = if reachable {
                local::list_models_api(&ctx.settings().ollama_base_url)
                    .await
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            if json {
                return output::json(&json!({
                    "base_url": ctx.settings().ollama_base_url,
                    "reachable": reachable,
                    "installed": installed,
                    "default_model": ctx.settings().ollama_model,
                }));
            }
            println!("Endpoint: {}", ctx.settings().ollama_base_url);
            println!("Reachable: {}", yes_no(Some(reachable)));
            println!(
                "Default model: {}",
                if ctx.settings().ollama_model.is_empty() {
                    "(none)"
                } else {
                    &ctx.settings().ollama_model
                }
            );
            println!("Installed models: {}", installed.len());
            for name in installed {
                println!("  {name}");
            }
            Ok(())
        }
        OllamaCommand::List { json } => {
            ensure_ollama(ctx).await?;
            let installed = local::list_models_api(&ctx.settings().ollama_base_url)
                .await
                .unwrap_or_else(|_| local::installed_ollama_models());
            if json {
                let curated = local::CURATED
                    .iter()
                    .map(|model| {
                        json!({
                            "tag": model.tag,
                            "name": model.name,
                            "license": model.license,
                            "installed": local::installed(model.tag),
                        })
                    })
                    .collect::<Vec<_>>();
                return output::json(&json!({"installed": installed, "curated": curated}));
            }
            if installed.is_empty() {
                println!("No Ollama models installed.");
            } else {
                output::heading("Installed Ollama models");
                for name in &installed {
                    println!("  {name}");
                }
            }
            let missing = local::CURATED
                .iter()
                .filter(|model| !local::installed(model.tag))
                .collect::<Vec<_>>();
            if !missing.is_empty() {
                println!();
                output::heading("Installable curated models");
                for model in missing {
                    println!("  {:<24} {} · {}", model.tag, model.name, model.license);
                }
                println!("\nInstall with `relay-cli ollama pull <tag>` (asks before downloading).");
            }
            Ok(())
        }
        OllamaCommand::Pull { tag, yes } => {
            ensure_ollama(ctx).await?;
            let label = local::curated(&tag)
                .map(|model| format!("{} ({})", model.name, model.license))
                .unwrap_or_else(|| tag.clone());
            if !output::confirm(
                &format!("Download Ollama model {label}? This can be several gigabytes."),
                yes,
            ) {
                return Err(output::cancelled());
            }
            eprintln!("Pulling {tag}…");
            local::pull(&tag)?;
            ctx.persist(|settings| {
                settings.ollama_model.clone_from(&tag);
                Ok(())
            })?;
            println!("Installed {tag}.");
            Ok(())
        }
        OllamaCommand::Serve => {
            if local::ollama_reachable(&ctx.settings().ollama_base_url).await {
                println!(
                    "Ollama is already running at {}.",
                    ctx.settings().ollama_base_url
                );
                return Ok(());
            }
            ensure_ollama(ctx).await?;
            println!(
                "Ollama running at {}. Press Ctrl+C to stop it.",
                ctx.settings().ollama_base_url
            );
            let _ = tokio::signal::ctrl_c().await;
            if let Some(mut child) = ctx.ollama_child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            Ok(())
        }
    }
}

/// Make sure an Ollama daemon is answering, starting one if necessary.
pub async fn ensure_ollama(ctx: &mut CliContext) -> Result<(), String> {
    if local::ollama_reachable(&ctx.settings().ollama_base_url).await {
        return Ok(());
    }
    if let Some(child) = local::ensure_ollama_running(&ctx.settings().ollama_base_url).await? {
        ctx.ollama_child = Some(child);
    }
    Ok(())
}

// MARK: Web, shell, diagnostics

async fn web(query: &str, json: bool) -> Result<(), String> {
    let results = search::web_search(query, 8).await;
    if json {
        return output::json(&json!({"query": query, "results": results}));
    }
    println!("{results}");
    Ok(())
}

fn shell() -> Result<(), String> {
    let shell = relay_core::default_shell();
    let flavor = relay_core::shell_flavor(&shell);
    eprintln!("Opening {shell}. Type `exit` to return to Relay CLI.");
    let status = ProcessCommand::new(&shell)
        .args(flavor.interactive_args())
        .env("RELAY_CLI", "1")
        .status()
        .map_err(|error| format!("could not start {shell}: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{shell} exited with {status}"))
    }
}

pub async fn status(ctx: &mut CliContext, json: bool) -> Result<(), String> {
    let stats = ctx.store.stats().map_err(|error| error.to_string())?;
    let count = ctx
        .store
        .list_conversations()
        .map_err(|error| error.to_string())?
        .len();
    let archived = ctx
        .store
        .list_archived_conversations()
        .map_err(|error| error.to_string())?
        .len();
    let model = agent::resolve_model(&ctx.settings().default_model);
    let key_sources = Provider::CLOUD
        .iter()
        .map(|provider| {
            (
                provider.id().to_owned(),
                keys::source(*provider).label().to_owned(),
            )
        })
        .collect::<Vec<_>>();
    let ollama_reachable = local::ollama_reachable(&ctx.settings().ollama_base_url).await;
    let bundled_running = bundled::probe_running().await;
    let variant = selected_bundled_variant(ctx.settings());

    if json {
        return output::json(&json!({
            "version": env!("CARGO_PKG_VERSION"),
            "data_dir": data_dir().ok().map(|path| path.display().to_string()),
            "database": ctx.store.path().display().to_string(),
            "workspace": ctx.workspace.as_ref().map(|ws| ws.root().display().to_string()),
            "conversations": count,
            "archived": archived,
            "messages": stats.messages,
            "tokens": stats.tokens,
            "model": {
                "slug": model.slug,
                "name": model.name,
                "provider": model.provider.id(),
                "context_window": agent::context_window(ctx.settings(), &model),
                "max_output": model.max_output,
                "reasoning": model.reasoning,
                "effective_reasoning": agent::effective_reasoning(ctx.settings(), &model),
            },
            "keys": key_sources,
            "ollama": {
                "base_url": ctx.settings().ollama_base_url,
                "reachable": ollama_reachable,
                "model": ctx.settings().ollama_model,
            },
            "bundled": {
                "variant": variant.id(),
                "downloaded": bundled::downloaded(variant),
                "running": bundled_running,
                "endpoint": bundled::endpoint(),
            },
            "mcp": {
                "servers": ctx.settings().mcp_servers.len(),
                // Servers are not started for `status`; see `relay-cli mcp tools`.
                "tools": null,
            },
            "settings": {
                "agent_mode": ctx.settings().agent_mode,
                "tool_approval": ctx.settings().tool_approval,
                "reasoning": ctx.settings().reasoning,
                "temperature": ctx.settings().temperature,
                "max_output_tokens": ctx.settings().max_output_tokens,
                "max_agent_iterations": ctx.settings().max_agent_iterations,
                "compaction_trigger_tokens": ctx.settings().compaction_trigger_tokens,
                "active_preset_id": ctx.settings().active_preset_id,
                "custom_instructions": !ctx.settings().custom_instructions.trim().is_empty(),
                "show_thinking": ctx.settings().show_thinking,
            },
        }));
    }

    output::heading("Relay CLI status");
    println!("Version:      {}", env!("CARGO_PKG_VERSION"));
    println!("Database:     {}", ctx.store.path().display());
    println!(
        "Workspace:    {}",
        output::workspace_label(ctx.workspace.as_ref())
    );
    println!(
        "History:      {} active · {} archived · {} messages · {} tokens",
        count,
        archived,
        stats.messages,
        format_tokens_exact(stats.tokens)
    );
    println!();
    println!(
        "Model:        {} ({}) · {} context",
        model.name,
        model.provider.label(),
        relay_core::format_tokens_exact(u64::from(agent::context_window(ctx.settings(), &model)))
    );
    println!(
        "Generation:   temp {:.2} · output {} · preset {}",
        ctx.settings().temperature,
        output::token_limit(ctx.settings().max_output_tokens),
        ctx.settings().active_preset_id
    );
    println!(
        "Mode:         {} · approval {}",
        ctx.settings().agent_mode.label(),
        ctx.settings().tool_approval.label()
    );
    println!(
        "Reasoning:    {} · {}",
        agent::effective_reasoning(ctx.settings(), &model).label(),
        reasoning_kind_label(model.reasoning)
    );
    let (ceiling, trigger) = agent::compaction_limits(ctx.settings(), &model);
    println!(
        "Compaction:   {} · compacts at {} tokens (hard limit {})",
        relay_core::trigger_label(ctx.settings().compaction_trigger_tokens),
        relay_core::format_tokens_exact(u64::from(trigger)),
        relay_core::format_tokens_exact(u64::from(ceiling))
    );
    println!();
    println!("Cloud keys:");
    for (provider, source) in &key_sources {
        println!("  {provider:<12} {source}");
    }
    println!();
    println!(
        "Ollama:       {} · {}",
        ctx.settings().ollama_base_url,
        if ollama_reachable {
            "reachable"
        } else {
            "offline"
        }
    );
    println!(
        "Bundled:      {} · {} · {}",
        variant.display_name(),
        if bundled::downloaded(variant) {
            "downloaded"
        } else {
            "not downloaded"
        },
        if bundled_running {
            "running"
        } else {
            "stopped"
        }
    );
    println!(
        "MCP:          {} configured (not started; `relay-cli mcp tools` lists their tools)",
        ctx.settings().mcp_servers.len(),
    );
    Ok(())
}

fn about(json: bool) -> Result<(), String> {
    if json {
        return output::json(&json!({
            "name": "Relay CLI",
            "version": env!("CARGO_PKG_VERSION"),
            "license": relay_core::LICENSE,
            "repository": relay_core::PROJECT_URL,
            "description": "The Relay desktop app's capability set without the window.",
        }));
    }
    println!("Relay CLI {}", env!("CARGO_PKG_VERSION"));
    println!("One conversation, every frontier model.");
    println!();
    println!("A headless client for the same encrypted history, model catalog, agent");
    println!("tools, MCP servers, presets, and cross-session memory as the Relay");
    println!("desktop app. It links the shared relay-engine and never embeds GPUI.");
    println!();
    println!("License:    {}", relay_core::LICENSE);
    println!("Repository: {}", relay_core::PROJECT_URL);
    println!();
    println!("Privacy:");
    println!("  · History is stored in a local SQLCipher database.");
    println!("  · API keys are sealed with ChaCha20-Poly1305 in the OS keyring.");
    println!("  · Cloud requests go only to the provider you select.");
    println!("  · Local models and web tools run from your machine.");
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]
    use super::*;
    use crate::error::ErrorKind;
    use crate::settings_state::Change;
    use relay_store::DatabaseKey;

    /// A context over an in-memory store. Keep the runtime alive with it.
    pub(crate) fn test_context() -> (CliContext, tokio::runtime::Runtime) {
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let store = Store::open_in_memory(&DatabaseKey::new([9; 32])).expect("store");
        let settings = store.load_settings().expect("settings");
        let ctx = CliContext::new(store, settings, runtime.handle().clone());
        (ctx, runtime)
    }

    fn stored(ctx: &CliContext) -> AppSettings {
        ctx.store.load_settings().expect("load")
    }

    fn other_model() -> String {
        let default = AppSettings::default().default_model;
        models()
            .iter()
            .map(|spec| spec.slug.to_owned())
            .find(|slug| *slug != default)
            .expect("a second model")
    }

    #[test]
    fn mcp_is_started_only_for_commands_that_can_use_tools() {
        use crate::args::{McpCommand, SessionsCommand, SettingsCommand};
        use crate::chat::ChatOptions;
        let yes = [
            Command::Chat(ChatOptions::default()),
            Command::Prompt(ChatOptions::default(), "hi".to_owned()),
            Command::Mcp(McpCommand::List { json: false }),
            Command::Mcp(McpCommand::Reload),
        ];
        for command in &yes {
            assert!(needs_mcp(command), "{command:?}");
        }
        let no = [
            Command::Sessions(SessionsCommand::List {
                archived: false,
                json: false,
                limit: None,
            }),
            Command::Settings(SettingsCommand::Path),
            Command::Models { json: false },
            Command::Model { slug: None },
            Command::Status { json: false },
            Command::About { json: false },
            Command::Web {
                query: "x".to_owned(),
                json: false,
            },
            Command::Clear,
            Command::Version,
            Command::Help(Vec::new()),
        ];
        for command in &no {
            assert!(!needs_mcp(command), "{command:?}");
        }
    }

    #[test]
    fn settings_set_during_an_overridden_run_persists_only_that_key() {
        let (mut ctx, _runtime) = test_context();
        ctx.apply_changes(
            vec![
                Change::Approval(ToolApproval::All),
                Change::Reasoning(ReasoningEffort::Max),
            ],
            false,
        )
        .expect("override");
        set_setting(&mut ctx, "max_agent_iterations", "9").expect("set");
        let saved = stored(&ctx);
        assert_eq!(saved.max_agent_iterations, 9);
        assert_eq!(saved.tool_approval, AppSettings::default().tool_approval);
        assert_eq!(saved.reasoning, AppSettings::default().reasoning);
        assert_eq!(ctx.settings().tool_approval, ToolApproval::All);
        assert_eq!(ctx.settings().max_agent_iterations, 9);
    }

    #[test]
    fn compaction_trigger_setting_takes_counts_off_and_aliases() {
        let (mut ctx, _runtime) = test_context();
        assert_eq!(ctx.settings().compaction_trigger_tokens, Some(200_000));
        set_setting(&mut ctx, "compaction_trigger_tokens", "120k").expect("count");
        assert_eq!(stored(&ctx).compaction_trigger_tokens, Some(120_000));
        set_setting(&mut ctx, "compact_at", "off").expect("alias and off");
        assert_eq!(stored(&ctx).compaction_trigger_tokens, None);
        set_setting(&mut ctx, "compaction_trigger_tokens", "default").expect("default");
        assert_eq!(stored(&ctx).compaction_trigger_tokens, Some(200_000));
        assert!(set_setting(&mut ctx, "compaction_trigger_tokens", "10").is_err());
        assert_eq!(stored(&ctx).compaction_trigger_tokens, Some(200_000));
    }

    #[test]
    fn interaction_mode_setting_is_removed() {
        let (mut ctx, _runtime) = test_context();
        let error = set_setting(&mut ctx, "interaction_mode", "chat").expect_err("removed");
        assert_eq!(error.kind, ErrorKind::Usage);
        assert!(error.message.contains("use /plan or /build"), "{error:?}");
        assert_eq!(stored(&ctx), AppSettings::default());
    }

    #[test]
    fn explicit_setting_overrides_a_run_override_of_the_same_key() {
        let (mut ctx, _runtime) = test_context();
        ctx.apply_changes(vec![Change::Approval(ToolApproval::All)], false)
            .expect("override");
        set_setting(&mut ctx, "tool_approval", "non-destructive").expect("set");
        assert_eq!(stored(&ctx).tool_approval, ToolApproval::NonDestructive);
        assert_eq!(ctx.settings().tool_approval, ToolApproval::NonDestructive);
    }

    #[test]
    fn save_flag_persists_options() {
        let (mut ctx, _runtime) = test_context();
        ctx.apply_changes(vec![Change::Approval(ToolApproval::All)], true)
            .expect("save");
        assert_eq!(stored(&ctx).tool_approval, ToolApproval::All);
        ctx.apply_changes(vec![Change::Temperature(0.3)], false)
            .expect("override");
        assert!((stored(&ctx).temperature - 0.7).abs() < 1e-9);
        assert!((ctx.settings().temperature - 0.3).abs() < 1e-9);
    }

    #[test]
    fn sessions_model_changes_only_the_conversation() {
        let (mut ctx, _runtime) = test_context();
        let default = ctx.settings().default_model.clone();
        let id = ctx.store.create_conversation(&default).expect("create");
        let slug = other_model();
        sessions(
            &mut ctx,
            SessionsCommand::Model {
                id: id.clone(),
                slug: slug.clone(),
            },
        )
        .expect("sessions model");
        assert_eq!(ctx.store.conversation(&id).expect("conv").model_slug, slug);
        assert_eq!(stored(&ctx).default_model, default);
        assert_eq!(ctx.settings().default_model, default);
    }

    #[test]
    fn sessions_new_does_not_change_the_default_model() {
        let (mut ctx, _runtime) = test_context();
        let default = ctx.settings().default_model.clone();
        sessions(
            &mut ctx,
            SessionsCommand::New {
                model: Some(other_model()),
            },
        )
        .expect("sessions new");
        assert_eq!(stored(&ctx).default_model, default);
    }

    #[test]
    fn model_command_is_the_persistent_way() {
        let (mut ctx, _runtime) = test_context();
        let slug = other_model();
        model(&mut ctx, Some(slug.clone())).expect("model");
        assert_eq!(stored(&ctx).default_model, slug);
    }

    #[test]
    fn lookups_report_not_found() {
        let (mut ctx, _runtime) = test_context();
        let kind = |result: Result<(), CliError>| result.expect_err("fails").kind;
        assert_eq!(
            resolve_session(&ctx.store, "nope").expect_err("fails").kind,
            ErrorKind::NotFound
        );
        assert_eq!(
            kind(sessions(
                &mut ctx,
                SessionsCommand::Show {
                    id: "nope".to_owned(),
                    json: false,
                    thinking: false
                }
            )),
            ErrorKind::NotFound
        );
        assert_eq!(
            kind(model(&mut ctx, Some("no-such-model".to_owned()))),
            ErrorKind::NotFound
        );
        assert_eq!(
            kind(set_setting(&mut ctx, "default_model", "no-such-model")),
            ErrorKind::NotFound
        );
        assert_eq!(
            kind(set_setting(&mut ctx, "active_preset_id", "no-such-preset")),
            ErrorKind::NotFound
        );
        assert_eq!(
            kind(presets(
                &mut ctx,
                PresetsCommand::Use {
                    id: "no-such-preset".to_owned()
                }
            )),
            ErrorKind::NotFound
        );
    }

    #[test]
    fn bad_settings_are_usage_errors() {
        let (mut ctx, _runtime) = test_context();
        for (key, value) in [
            ("temperature", "9"),
            ("tool_approval", "sometimes"),
            ("no_such_key", "1"),
        ] {
            let error = set_setting(&mut ctx, key, value).expect_err("fails");
            assert_eq!(error.kind, ErrorKind::Usage, "{key}");
        }
        assert_eq!(stored(&ctx), AppSettings::default());
    }

    #[test]
    fn reset_clears_overrides() {
        let (mut ctx, _runtime) = test_context();
        ctx.apply_changes(vec![Change::Approval(ToolApproval::All)], false)
            .expect("override");
        settings(&mut ctx, SettingsCommand::Reset { yes: true }).expect("reset");
        assert_eq!(ctx.settings(), &AppSettings::default());
    }
}
