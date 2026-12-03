#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

//! Streaming model providers for Relay.
//!
//! Every provider is adapted to the same event stream:
//! [`StreamEvent::Text`], [`StreamEvent::Thinking`], [`StreamEvent::Usage`],
//! and [`StreamEvent::Done`]. Requests are always built from canonical history,
//! so no provider-specific state is required to switch models mid-conversation.
//!
//! All requests are cancellable through a [`CancellationToken`]. API keys are
//! held in [`ApiKey`], which zeroizes its buffer on drop and redacts itself from
//! `Debug` output. Keys are only ever sent in headers, never query strings.

#![forbid(unsafe_code)]

mod anthropic;
mod error;
mod gemini;
mod http;
mod local;
mod ndjson;
pub mod network;
mod ollama;
mod openai;
mod request;
mod sse;

use std::time::Duration;

use reqwest::Client;
use smol::channel::Sender;
use tokio_util::sync::CancellationToken;

pub use crate::error::ProviderError;
pub use crate::request::{ApiKey, ChatRequest};
pub use relay_core::{
    MemoryAction, ModelSelection, Provider, ReasoningEffort, RequestMessage, Role, ToolCall,
    UndoToken, Usage,
};

/// The base URL of the Gemini Developer API.
pub const GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com";
/// The base URL of the Anthropic Messages API.
pub const ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";
/// The base URL of the OpenAI API.
pub const OPENAI_BASE_URL: &str = "https://api.openai.com";
/// The default local Ollama endpoint.
pub const OLLAMA_BASE_URL: &str = "http://localhost:11434";

/// One event in a streamed model response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamEvent {
    /// Visible answer text.
    Text(String),
    /// A human-readable reasoning summary.
    Thinking(String),
    /// Token usage, normally sent once at the end of the response.
    Usage(Usage),
    /// The model requested a tool call.
    ToolCall(ToolCall),
    /// Result of executing a tool call (emitted by the UI bridge).
    ToolResult {
        id: String,
        name: String,
        output: String,
    },
    /// A user-facing notice from the agent loop (for example, that it stopped
    /// after reaching the iteration limit). Not part of the model's output.
    Notice(String),
    /// A memory tool changed the memory store (emitted by the agent loop, not
    /// by providers). Front ends show it and offer to undo it.
    MemoryChanged {
        /// What happened.
        action: MemoryAction,
        /// Id of the memory that was saved, updated or forgotten.
        id: String,
        /// The memory's text, shortened to one line.
        summary: String,
        /// Reverses the change; a save that matched an existing memory carries
        /// a no-op token (see [`relay_core::MemoryUndo::Noop`]).
        undo: UndoToken,
    },
    /// The agent loop compacted the conversation's older messages into a
    /// summary (emitted by the loop or by a manual compaction, never by
    /// providers). Front ends show a divider and remember the summary.
    Compacted {
        /// Id of the compaction (the stored row's id when it was persisted).
        id: String,
        /// Estimated prompt tokens before compacting.
        before_tokens: u64,
        /// Estimated prompt tokens after compacting.
        after_tokens: u64,
        /// How many request messages the summary replaced.
        summarized_messages: u32,
        /// Whether the trigger fired on its own (`false` for `/compact`).
        automatic: bool,
        /// The summary text.
        summary: String,
        /// The last stored message the summary covers, when the covered
        /// messages include stored ones.
        covers_through_message_id: Option<String>,
    },
    /// The response finished normally.
    Done {
        /// Provider-specific finish reason, when reported.
        stop_reason: Option<String>,
    },
}

/// A reusable HTTP client for every provider.
#[derive(Clone)]
pub struct ProviderClient {
    http: Client,
}

impl std::fmt::Debug for ProviderClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderClient").finish_non_exhaustive()
    }
}

impl ProviderClient {
    /// Create a client with conservative connection and idle-stream timeouts.
    pub fn new() -> Result<Self, ProviderError> {
        let http = Client::builder()
            .user_agent(concat!("Relay/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(20))
            .build()
            .map_err(|error| ProviderError::Client(error.to_string()))?;
        Ok(Self { http })
    }

    /// Stream one model response, sending events to `events`.
    ///
    /// Errors are returned once; events already sent remain valid partial
    /// output. A closed receiver is treated as cancellation.
    pub async fn stream(
        &self,
        request: &mut ChatRequest,
        events: &Sender<StreamEvent>,
        cancel: &CancellationToken,
    ) -> Result<Option<String>, ProviderError> {
        match request.model.provider {
            Provider::Gemini => gemini::stream(&self.http, request, events, cancel).await,
            Provider::Anthropic => anthropic::stream(&self.http, request, events, cancel)
                .await
                .map(|_| None),
            Provider::OpenAi => openai::stream(&self.http, request, events, cancel)
                .await
                .map(|_| None),
            Provider::Ollama => ollama::stream(&self.http, request, events, cancel)
                .await
                .map(|_| None),
            Provider::OpenAiCompatible => local::stream(&self.http, request, events, cancel)
                .await
                .map(|_| None),
        }
    }

    /// List model names installed in a local Ollama instance.
    pub async fn list_ollama_models(&self, endpoint: &str) -> Result<Vec<String>, ProviderError> {
        ollama::list_models(&self.http, endpoint).await
    }

    /// List model identifiers exposed by an OpenAI-compatible endpoint.
    pub async fn list_local_models(
        &self,
        endpoint: &str,
        api_key: Option<&ApiKey>,
    ) -> Result<Vec<String>, ProviderError> {
        local::list_models(&self.http, endpoint, api_key).await
    }
}

/// Convenience helper used by providers and tests.
pub(crate) async fn emit(
    events: &Sender<StreamEvent>,
    event: StreamEvent,
) -> Result<(), ProviderError> {
    events
        .send(event)
        .await
        .map_err(|_| ProviderError::Cancelled)
}

#[cfg(test)]
mod multi_part_history_tests {
    use relay_core::{
        ChatMessage, ContentBlock, ModelSelection, Role, find_model, request_history,
    };
    use serde_json::Value;

    use crate::{ChatRequest, anthropic, gemini, local, ollama, openai};

    const JOINED: &str = "I'll check that file first.\n\nThe file doesn't exist.";

    /// A user turn, then an assistant turn the way an agent run stores it:
    /// text, tool call, tool result, more text. Then a follow-up.
    fn history() -> Vec<relay_core::RequestMessage> {
        let assistant = ChatMessage::assistant(
            "m",
            vec![
                ContentBlock::text("I'll check that file first."),
                ContentBlock::ToolUse {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: serde_json::json!({"path": "a.txt"}),
                },
                ContentBlock::ToolResult {
                    id: "c1".into(),
                    output: "error: no such file".into(),
                    is_error: true,
                },
                ContentBlock::text("The file doesn't exist."),
            ],
            None,
        );
        let turns = request_history(&[
            ChatMessage::user("Is there an a.txt?"),
            assistant,
            ChatMessage::user("Thanks"),
        ]);
        assert_eq!(turns.len(), 3);
        assert_eq!(turns[1].role, Role::Assistant);
        assert_eq!(turns[1].text, JOINED);
        // Stored tool blocks are never replayed as provider tool calls.
        assert!(turns.iter().all(|turn| turn.tool_calls.is_empty()));
        assert!(turns.iter().all(|turn| turn.tool_call_id.is_none()));
        turns
    }

    /// How many times the joined assistant text appears in the body, and
    /// whether the body contains any tool-call shapes.
    fn occurrences(body: &Value) -> usize {
        body.to_string().matches("check that file first.").count()
    }

    fn assert_valid(body: &Value) {
        assert_eq!(occurrences(body), 1, "assistant text sent once: {body}");
        let text = body.to_string();
        // The paragraph break survives as an escaped newline pair.
        assert!(text.contains("first.\\n\\nThe file"), "{body}");
        assert!(!text.contains("function_call"), "no tool replay: {body}");
        assert!(!text.contains("tool_calls"), "no tool replay: {body}");
        assert!(!text.contains("tool_use"), "no tool replay: {body}");
    }

    #[test]
    fn anthropic_sends_one_text_part() {
        let model = ModelSelection::from_spec(find_model("claude-sonnet-5-5").expect("model"));
        let body = anthropic::body(&ChatRequest::new(model, history()));
        assert_valid(&body);
        let messages = body["messages"].as_array().expect("messages");
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["content"][0]["type"], "text");
        assert_eq!(messages[1]["content"][0]["text"], JOINED);
        assert_eq!(messages[1]["content"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn openai_sends_one_assistant_item() {
        let model = ModelSelection::from_spec(find_model("gpt-6.2-sol").expect("model"));
        let body = openai::body(&ChatRequest::new(model, history()));
        assert_valid(&body);
        let items = body["input"].as_array().expect("input");
        let assistant: Vec<_> = items.iter().filter(|i| i["role"] == "assistant").collect();
        assert_eq!(assistant.len(), 1);
        assert_eq!(assistant[0]["content"], JOINED);
    }

    #[test]
    fn gemini_sends_one_model_turn() {
        let model = ModelSelection::from_spec(find_model("gemini-4-argon").expect("model"));
        let body = gemini::body(&ChatRequest::new(model, history()));
        assert_valid(&body);
    }

    #[test]
    fn ollama_sends_one_assistant_message() {
        let body = ollama::body(&ChatRequest::new(
            ModelSelection::ollama("qwen3:8b"),
            history(),
        ));
        assert_valid(&body);
        let messages = body["messages"].as_array().expect("messages");
        let assistant: Vec<_> = messages
            .iter()
            .filter(|m| m["role"] == "assistant")
            .collect();
        assert_eq!(assistant.len(), 1);
        assert_eq!(assistant[0]["content"], JOINED);
    }

    #[test]
    fn local_sends_one_assistant_message() {
        let body = local::body(&ChatRequest::new(
            ModelSelection::openai_compatible("qwen3-coder-30b"),
            history(),
        ));
        assert_valid(&body);
        let messages = body["messages"].as_array().expect("messages");
        let assistant: Vec<_> = messages
            .iter()
            .filter(|m| m["role"] == "assistant")
            .collect();
        assert_eq!(assistant.len(), 1);
        assert_eq!(assistant[0]["content"], JOINED);
    }
}
