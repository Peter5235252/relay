//! Cross-session memory shared by the desktop app, CLI and daemon: choosing
//! what goes into a prompt, and the rolling automatic summary.
//!
//! Relay stores explicit memories and one rolling automatic summary. The
//! summary is produced by a local model only, at most once every ten hours.

use std::time::Duration;

use relay_core::{
    AppSettings, MAX_MEMORY_CHARS, Memory, MemoryAction, MemoryKind, MemoryRecord, MemoryScope,
    MemorySource, MemoryUndo, PROMPT_MEMORY_BUDGET_CHARS, UndoToken, Workspace,
    memory_secret_reason,
};
use relay_store::{MemoryFilter, MemoryPatch, NewMemory, Store};

/// Minimum time between automatic summaries.
pub const SUMMARY_INTERVAL_SECS: i64 = 10 * 60 * 60;

/// The memories to put in the system prompt for `workspace`: global ones plus
/// that workspace's, ranked and capped to the prompt budget. A storage error
/// means no memories rather than a failed turn.
pub fn prompt_memories(store: &Store, workspace: Option<&Workspace>) -> Vec<Memory> {
    store
        .memories_for_prompt(workspace.map(Workspace::root), PROMPT_MEMORY_BUDGET_CHARS)
        .unwrap_or_default()
}

/// Record that `memories` went into a request. Best effort.
pub fn touch_injected(store: &Store, memories: &[Memory]) {
    let ids: Vec<&str> = memories.iter().map(|memory| memory.id.as_str()).collect();
    let _ = store.touch_memories(&ids);
}

/// Whether an automatic summary is due.
pub fn due(settings: &AppSettings) -> bool {
    let now = chrono::Utc::now().timestamp();
    now - settings.last_memory_summary_at >= SUMMARY_INTERVAL_SECS
}

/// Build the text handed to the local summarizer.
pub fn conversation_digest(store: &Store) -> Result<String, String> {
    let conversations = store
        .list_conversations()
        .map_err(|error| error.to_string())?;
    let mut text = String::new();
    for conversation in conversations.iter().take(8) {
        let messages = match store.messages(&conversation.id) {
            Ok(messages) => messages,
            Err(_) => continue,
        };
        text.push_str(&format!("Conversation: {}\n", conversation.title));
        for message in messages.iter().take(30) {
            let content = message.text();
            if content.trim().is_empty() {
                continue;
            }
            text.push_str(&format!(
                "{}: {}\n",
                message.role.as_str(),
                content.chars().take(800).collect::<String>()
            ));
        }
    }
    Ok(text)
}

/// Choose a local endpoint for summarization.
///
/// Preference order: an already-running bundled Nemotron, then a configured
/// OpenAI-compatible endpoint, then Ollama. Cloud providers are never used.
pub fn configured_endpoint(
    settings: &AppSettings,
    bundled_endpoint: Option<&str>,
) -> Option<(String, String)> {
    if let Some(endpoint) = bundled_endpoint.filter(|endpoint| !endpoint.trim().is_empty()) {
        return Some((endpoint.to_owned(), "local-model".to_owned()));
    }
    let local_model = settings.local_model.trim();
    if !local_model.is_empty()
        && crate::bundled::BundledVariant::from_id(local_model).is_none()
        && crate::bundled::BundledVariant::from_model_slug(&format!("local/{local_model}"))
            .is_none()
    {
        return Some((settings.local_base_url.clone(), local_model.to_owned()));
    }
    if !settings.ollama_model.trim().is_empty() {
        return Some((
            settings.ollama_base_url.clone(),
            settings.ollama_model.trim().to_owned(),
        ));
    }
    None
}

/// OpenAI-compatible chat-completions URL for a base endpoint.
pub fn chat_completions_url(base: &str) -> String {
    let base = base.trim().trim_end_matches('/');
    if base.ends_with("/v1") || base.contains("/v1/") {
        format!("{base}/chat/completions")
    } else if base.ends_with(":11434") {
        format!("{base}/v1/chat/completions")
    } else {
        format!("{base}/chat/completions")
    }
}

/// Generate a rolling summary if one is due, or when `force` is set.
///
/// Returns the new summary when one was written. Empty history still advances
/// the timestamp so Relay does not retry on every launch.
pub async fn maybe_summarize(
    store: &Store,
    endpoint: Option<&str>,
    model: &str,
    force: bool,
) -> Result<Option<String>, String> {
    let mut settings = store.load_settings().map_err(|error| error.to_string())?;
    if !force && !due(&settings) {
        return Ok(None);
    }
    let Some(endpoint) = endpoint.filter(|endpoint| !endpoint.trim().is_empty()) else {
        return Err("no local model endpoint is configured for memory summaries".to_owned());
    };

    let digest = conversation_digest(store)?;
    if digest.trim().is_empty() {
        settings.last_memory_summary_at = chrono::Utc::now().timestamp();
        store
            .save_settings(&settings)
            .map_err(|error| error.to_string())?;
        return Ok(None);
    }

    let prompt = format!(
        "Summarize the following conversation history into a concise cross-session memory \
         of user preferences, facts, and ongoing tasks. Output only the summary, no preamble.\n\n{digest}"
    );
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(180))
        .build()
        .map_err(|error| error.to_string())?;
    let body = serde_json::json!({
        "model": if model.trim().is_empty() { "local-model" } else { model.trim() },
        "messages": [{"role": "user", "content": prompt}],
        "max_tokens": 512,
    });
    let response = client
        .post(chat_completions_url(endpoint))
        .json(&body)
        .send()
        .await
        .map_err(|error| format!("memory summary request failed: {error}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "memory summary endpoint returned {}",
            response.status()
        ));
    }
    let json: serde_json::Value = response
        .json()
        .await
        .map_err(|error| format!("memory summary response was not JSON: {error}"))?;
    let summary = json
        .get("choices")
        .and_then(|choices| choices.get(0))
        .and_then(|choice| choice.get("message"))
        .and_then(|message| message.get("content"))
        .and_then(|content| content.as_str())
        .map(str::trim)
        .filter(|summary| !summary.is_empty())
        .ok_or_else(|| "memory summary endpoint returned no text".to_owned())?;

    // The summary replaces the previous one rather than piling up.
    if let Ok(memories) = store.list_memories(&MemoryFilter::global()) {
        for memory in memories {
            if memory.source == MemorySource::Reflection {
                let _ = store.delete_memory(&memory.id);
            }
        }
    }
    store
        .add_memory(NewMemory {
            content: summary.to_owned(),
            scope: MemoryScope::Global,
            kind: MemoryKind::Note,
            source: MemorySource::Reflection,
            pinned: false,
        })
        .map_err(|error| error.to_string())?;
    settings.last_memory_summary_at = chrono::Utc::now().timestamp();
    store
        .save_settings(&settings)
        .map_err(|error| error.to_string())?;
    Ok(Some(summary.to_owned()))
}

/// Longest summary carried by a memory-change notice, in characters.
const SUMMARY_CHARS: usize = 120;
/// Default and maximum number of results from `memory_search`.
const DEFAULT_SEARCH_LIMIT: usize = 20;
const MAX_SEARCH_LIMIT: usize = 50;

/// What a memory tool did to the store, for front ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryChange {
    /// What happened.
    pub action: MemoryAction,
    /// The memory's id.
    pub id: String,
    /// The memory's text on one line, shortened.
    pub summary: String,
    /// Reverses the change.
    pub undo: UndoToken,
}

/// The result of running one memory tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryToolOutput {
    /// Short text returned to the model.
    pub output: String,
    /// The change to report, for tools that write.
    pub change: Option<MemoryChange>,
}

impl MemoryToolOutput {
    fn read(output: String) -> Self {
        Self {
            output,
            change: None,
        }
    }
}

/// One-line notice for a change, shared by every front end.
pub fn change_notice(action: MemoryAction, summary: &str, undo: &UndoToken) -> String {
    if action == MemoryAction::Saved && undo.undo() == Ok(MemoryUndo::Noop) {
        format!("memory already saved: \"{summary}\"")
    } else {
        format!("memory {}: \"{summary}\"", action.as_str())
    }
}

fn one_line(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > SUMMARY_CHARS {
        let mut short: String = flat.chars().take(SUMMARY_CHARS).collect();
        short.push_str("...");
        short
    } else {
        flat
    }
}

fn change(action: MemoryAction, memory: &Memory, undo: &MemoryUndo) -> MemoryChange {
    MemoryChange {
        action,
        id: memory.id.clone(),
        summary: one_line(&memory.content),
        undo: UndoToken::new(undo),
    }
}

/// Check text the model wants to store: not empty, not too long, no secrets.
fn checked_content(args: &serde_json::Value, key: &str) -> Result<Option<String>, String> {
    let Some(value) = args.get(key) else {
        return Ok(None);
    };
    let text = value
        .as_str()
        .ok_or_else(|| format!("`{key}` must be a string"))?
        .trim();
    if text.is_empty() {
        return Err(format!("`{key}` cannot be empty"));
    }
    let chars = text.chars().count();
    if chars > MAX_MEMORY_CHARS {
        return Err(format!(
            "memory is too long ({chars} characters; the limit is {MAX_MEMORY_CHARS}); shorten it to the key fact"
        ));
    }
    if let Some(reason) = memory_secret_reason(text) {
        return Err(format!(
            "not stored: the text looks like it contains {reason}. Memories are shown in future prompts, so restate the fact without the secret"
        ));
    }
    Ok(Some(text.to_owned()))
}

fn arg_str<'a>(args: &'a serde_json::Value, key: &str) -> Result<Option<&'a str>, String> {
    match args.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(value) => value
            .as_str()
            .map(Some)
            .ok_or_else(|| format!("`{key}` must be a string")),
    }
}

fn arg_bool(args: &serde_json::Value, key: &str) -> Result<Option<bool>, String> {
    match args.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(value) => value
            .as_bool()
            .map(Some)
            .ok_or_else(|| format!("`{key}` must be true or false")),
    }
}

fn arg_kind(args: &serde_json::Value) -> Result<Option<MemoryKind>, String> {
    arg_str(args, "kind")?
        .map(str::parse::<MemoryKind>)
        .transpose()
}

fn workspace_scope(workspace: Option<&Workspace>) -> Option<MemoryScope> {
    workspace.map(|workspace| MemoryScope::workspace(workspace.root()))
}

/// Memories the agent may see and change: global ones plus this workspace's.
fn visible(memory: &Memory, workspace: Option<&Workspace>) -> bool {
    memory.scope == MemoryScope::Global
        || workspace_scope(workspace).is_some_and(|scope| memory.scope == scope)
}

fn find_visible(store: &Store, workspace: Option<&Workspace>, id: &str) -> Result<Memory, String> {
    let id = id.trim();
    store
        .get_memory(id)
        .map_err(|error| error.to_string())?
        .filter(|memory| visible(memory, workspace))
        .ok_or_else(|| format!("no memory with id {id}; use memory_search to find ids"))
}

/// Run one memory tool against `store` for a session in `workspace`.
///
/// `Err` is a message for the model (the caller prefixes `error: `).
pub fn run_memory_tool(
    store: &Store,
    workspace: Option<&Workspace>,
    name: &str,
    args: &serde_json::Value,
) -> Result<MemoryToolOutput, String> {
    match name {
        "memory_save" => save(store, workspace, args),
        "memory_update" => update(store, workspace, args),
        "memory_forget" => forget(store, workspace, args),
        "memory_search" => search(store, workspace, args),
        other => Err(format!("unknown memory tool {other}")),
    }
}

fn save(
    store: &Store,
    workspace: Option<&Workspace>,
    args: &serde_json::Value,
) -> Result<MemoryToolOutput, String> {
    let content =
        checked_content(args, "content")?.ok_or_else(|| "missing `content`".to_owned())?;
    let kind = arg_kind(args)?.unwrap_or_default();
    let pinned = arg_bool(args, "pinned")?.unwrap_or(false);
    let scope = match arg_str(args, "scope")? {
        None => workspace_scope(workspace).unwrap_or(MemoryScope::Global),
        Some("global") => MemoryScope::Global,
        Some("workspace") => workspace_scope(workspace).ok_or_else(|| {
            "no workspace is open, so there is no workspace scope; use scope \"global\"".to_owned()
        })?,
        Some(other) => {
            return Err(format!(
                "unknown scope \"{other}\" (use \"global\" or \"workspace\")"
            ));
        }
    };
    let same_text =
        |memory: &Memory| memory.content.trim().to_lowercase() == content.to_lowercase();
    let existing = store
        .list_memories(&MemoryFilter {
            scope: Some(scope.clone()),
            include_global: false,
            query: None,
        })
        .map_err(|error| error.to_string())?
        .into_iter()
        .find(same_text);
    if let Some(memory) = existing {
        return Ok(MemoryToolOutput {
            output: format!(
                "Already remembered as memory {}; nothing changed.",
                memory.id
            ),
            change: Some(change(MemoryAction::Saved, &memory, &MemoryUndo::Noop)),
        });
    }
    let memory = store
        .add_memory(NewMemory {
            content,
            scope,
            kind,
            source: MemorySource::Agent,
            pinned,
        })
        .map_err(|error| error.to_string())?;
    let undo = MemoryUndo::Delete {
        id: memory.id.clone(),
    };
    Ok(MemoryToolOutput {
        output: format!("Saved memory {}.", memory.id),
        change: Some(change(MemoryAction::Saved, &memory, &undo)),
    })
}

fn update(
    store: &Store,
    workspace: Option<&Workspace>,
    args: &serde_json::Value,
) -> Result<MemoryToolOutput, String> {
    let id = arg_str(args, "id")?.ok_or_else(|| "missing `id`".to_owned())?;
    let content = checked_content(args, "content")?;
    let kind = arg_kind(args)?;
    let pinned = arg_bool(args, "pinned")?;
    if content.is_none() && kind.is_none() && pinned.is_none() {
        return Err("pass at least one of `content`, `kind` or `pinned` to change".to_owned());
    }
    let before = find_visible(store, workspace, id)?;
    let after = store
        .update_memory(
            &before.id,
            MemoryPatch {
                content,
                scope: None,
                kind,
                pinned,
            },
        )
        .map_err(|error| error.to_string())?;
    let undo = MemoryUndo::Restore {
        memory: MemoryRecord::from(&before),
    };
    Ok(MemoryToolOutput {
        output: format!("Updated memory {}.", after.id),
        change: Some(change(MemoryAction::Updated, &after, &undo)),
    })
}

fn forget(
    store: &Store,
    workspace: Option<&Workspace>,
    args: &serde_json::Value,
) -> Result<MemoryToolOutput, String> {
    let id = arg_str(args, "id")?.ok_or_else(|| "missing `id`".to_owned())?;
    let before = find_visible(store, workspace, id)?;
    store
        .delete_memory(&before.id)
        .map_err(|error| error.to_string())?;
    let undo = MemoryUndo::Reinsert {
        memory: MemoryRecord::from(&before),
    };
    Ok(MemoryToolOutput {
        output: format!("Forgot memory {}.", before.id),
        change: Some(change(MemoryAction::Forgotten, &before, &undo)),
    })
}

fn search(
    store: &Store,
    workspace: Option<&Workspace>,
    args: &serde_json::Value,
) -> Result<MemoryToolOutput, String> {
    let query = arg_str(args, "query")?.map(str::to_owned);
    let limit = match args.get("limit") {
        None | Some(serde_json::Value::Null) => DEFAULT_SEARCH_LIMIT,
        Some(value) => value
            .as_u64()
            .ok_or_else(|| "`limit` must be a positive integer".to_owned())
            .map(|limit| usize::try_from(limit).unwrap_or(MAX_SEARCH_LIMIT))?
            .clamp(1, MAX_SEARCH_LIMIT),
    };
    let filter = match workspace_scope(workspace) {
        Some(scope) => MemoryFilter {
            scope: Some(scope),
            include_global: true,
            query,
        },
        None => MemoryFilter {
            query,
            ..MemoryFilter::global()
        },
    };
    let found = store
        .list_memories(&filter)
        .map_err(|error| error.to_string())?;
    if found.is_empty() {
        return Ok(MemoryToolOutput::read("No matching memories.".to_owned()));
    }
    let total = found.len();
    let mut out = format!("{total} matching memories");
    if total > limit {
        out.push_str(&format!(" (showing {limit})"));
    }
    out.push_str(":\n");
    for memory in found.iter().take(limit) {
        let pinned = if memory.pinned { ", pinned" } else { "" };
        out.push_str(&format!(
            "- id={} [{}, {}{pinned}] {}\n",
            memory.id,
            memory.kind.as_str(),
            if memory.scope == MemoryScope::Global {
                "global"
            } else {
                "workspace"
            },
            memory.content.trim().replace('\n', " ")
        ));
    }
    Ok(MemoryToolOutput::read(out.trim_end().to_owned()))
}

/// Reverse one memory change. Returns a short description of what was done.
///
/// Undoing is strict about the current state so it never overwrites newer
/// edits blindly: restoring an edit needs the memory to still exist, and
/// re-inserting a deleted memory needs its id to be free.
pub fn apply_undo(store: &Store, token: &UndoToken) -> Result<String, String> {
    match token.undo()? {
        MemoryUndo::Noop => Ok("Nothing to undo.".to_owned()),
        MemoryUndo::Delete { id } => {
            if store
                .get_memory(&id)
                .map_err(|error| error.to_string())?
                .is_none()
            {
                return Ok("That memory is already gone.".to_owned());
            }
            store
                .delete_memory(&id)
                .map_err(|error| error.to_string())?;
            Ok("Removed the saved memory.".to_owned())
        }
        MemoryUndo::Restore { memory } => {
            let memory = Memory::try_from(memory)?;
            if store
                .get_memory(&memory.id)
                .map_err(|error| error.to_string())?
                .is_none()
            {
                return Err("that memory no longer exists, so its edit cannot be undone".to_owned());
            }
            store
                .restore_memory(&memory)
                .map_err(|error| error.to_string())?;
            Ok("Restored the memory's previous text.".to_owned())
        }
        MemoryUndo::Reinsert { memory } => {
            let memory = Memory::try_from(memory)?;
            if store
                .get_memory(&memory.id)
                .map_err(|error| error.to_string())?
                .is_some()
            {
                return Err("that memory already exists".to_owned());
            }
            store
                .restore_memory(&memory)
                .map_err(|error| error.to_string())?;
            Ok("Brought the forgotten memory back.".to_owned())
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::{
        apply_undo, chat_completions_url, prompt_memories, run_memory_tool, touch_injected,
    };
    use relay_core::{MemoryScope, Workspace};
    use relay_store::{DatabaseKey, NewMemory, Store};

    #[test]
    fn prompt_memories_follow_the_workspace_and_touch_marks_use() {
        let store = Store::open_in_memory(&DatabaseKey::new([1; 32])).unwrap();
        let dir = std::env::temp_dir();
        let workspace = Workspace::new(&dir).unwrap();
        store.add_memory(NewMemory::new("global")).unwrap();
        store
            .add_memory(NewMemory {
                scope: MemoryScope::workspace(workspace.root()),
                ..NewMemory::new("local")
            })
            .unwrap();
        assert_eq!(prompt_memories(&store, None).len(), 1);
        let both = prompt_memories(&store, Some(&workspace));
        assert_eq!(both.len(), 2);
        assert!(both.iter().all(|m| m.last_used_at.is_none()));
        touch_injected(&store, &both);
        assert!(
            prompt_memories(&store, None)
                .iter()
                .all(|m| m.last_used_at.is_some())
        );
    }

    #[test]
    fn undo_refuses_when_the_state_moved_on() {
        let store = Store::open_in_memory(&DatabaseKey::new([2; 32])).unwrap();
        let saved = |text: &str| {
            run_memory_tool(
                &store,
                None,
                "memory_save",
                &serde_json::json!({"content": text}),
            )
            .unwrap()
            .change
            .unwrap()
        };
        let first = saved("likes tea");
        let id = first.id.clone();
        let edit = run_memory_tool(
            &store,
            None,
            "memory_update",
            &serde_json::json!({"id": id, "content": "likes coffee"}),
        )
        .unwrap()
        .change
        .unwrap();
        // Deleting the memory makes the edit's undo unsafe; undoing the save
        // is then a harmless no-op.
        store.delete_memory(&id).unwrap();
        assert!(apply_undo(&store, &edit.undo).is_err());
        assert!(store.get_memory(&id).unwrap().is_none());
        assert!(
            apply_undo(&store, &first.undo)
                .unwrap()
                .contains("already gone")
        );
    }

    #[test]
    fn builds_openai_compatible_urls() {
        assert_eq!(
            chat_completions_url("http://127.0.0.1:11435/v1"),
            "http://127.0.0.1:11435/v1/chat/completions"
        );
        assert_eq!(
            chat_completions_url("http://localhost:11434"),
            "http://localhost:11434/v1/chat/completions"
        );
        assert_eq!(
            chat_completions_url("http://localhost:8000/v1/"),
            "http://localhost:8000/v1/chat/completions"
        );
    }
}
