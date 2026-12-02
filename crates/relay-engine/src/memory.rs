//! Cross-session memory shared by the desktop app, CLI and daemon: choosing
//! what goes into a prompt, and the rolling automatic summary.
//!
//! Relay stores explicit memories and one rolling automatic summary. The
//! summary is produced by a local model only, at most once every ten hours.

use std::time::Duration;

use relay_core::{
    AppSettings, Memory, MemoryKind, MemoryScope, MemorySource, PROMPT_MEMORY_BUDGET_CHARS,
    Workspace,
};
use relay_store::{MemoryFilter, NewMemory, Store};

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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::{chat_completions_url, prompt_memories, touch_injected};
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
