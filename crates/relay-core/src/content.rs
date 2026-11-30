//! Canonical conversation messages and typed content blocks.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::Usage;

/// Who authored a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Instructions supplied outside the conversation.
    System,
    /// A human turn.
    User,
    /// A model turn.
    Assistant,
    /// A tool result turn.
    Tool,
}

impl Role {
    /// Stable database representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
        }
    }

    /// Parse a database representation.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "system" => Some(Self::System),
            "user" => Some(Self::User),
            "assistant" => Some(Self::Assistant),
            "tool" => Some(Self::Tool),
            _ => None,
        }
    }

    /// Display label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::User => "You",
            Self::Assistant => "Assistant",
            Self::Tool => "Tool",
        }
    }
}

/// An image attached to a user turn.
///
/// `data` is standard (RFC 4648) base64 without a `data:` prefix; the MIME
/// type travels alongside so providers can rebuild their native payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageAttachment {
    /// MIME type, e.g. `image/png`.
    pub media_type: String,
    /// Base64-encoded image bytes.
    ///
    /// Stored behind an `Arc` so cloning a message (which happens on every
    /// render and request) does not copy the (potentially large) payload.
    pub data: std::sync::Arc<String>,
    /// Original file name, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Pixel width, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    /// Pixel height, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
}

impl ImageAttachment {
    /// Create an attachment from raw bytes and a MIME type.
    pub fn from_bytes(media_type: impl Into<String>, bytes: &[u8], name: Option<String>) -> Self {
        use base64::Engine as _;
        Self {
            media_type: media_type.into(),
            data: std::sync::Arc::new(base64::engine::general_purpose::STANDARD.encode(bytes)),
            name,
            width: None,
            height: None,
        }
    }
}

/// A provider-neutral content block.
///
/// Unknown block types are preserved as [`ContentBlock::Unknown`] so a future
/// Relay release can add block kinds without making old databases unreadable.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    /// Visible answer text.
    Text {
        /// Markdown or plain text.
        text: String,
    },
    /// An attached image. Only user turns carry these; they are never
    /// synthesized by the model.
    Image(ImageAttachment),
    /// A reasoning summary. Never sent back to a provider.
    Thinking {
        /// Human-readable reasoning summary, when the provider exposes one.
        text: String,
        /// Opaque provider signature, retained only for diagnostics.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
        /// Provider that produced the block.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
    },
    /// A tool invocation requested by the model.
    ToolUse {
        /// Provider tool-call id.
        id: String,
        /// Tool name.
        name: String,
        /// JSON arguments.
        #[serde(default)]
        arguments: serde_json::Value,
    },
    /// Result of a tool invocation, sent back to the model.
    ToolResult {
        /// Matching tool-call id.
        id: String,
        /// Text output.
        output: String,
        /// Whether the tool failed.
        #[serde(default)]
        is_error: bool,
    },
    /// A block from a newer Relay version.
    #[serde(other)]
    Unknown,
}

impl ContentBlock {
    /// Create a text block.
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    /// Create a reasoning block.
    pub fn thinking(text: impl Into<String>, provider: impl Into<String>) -> Self {
        Self::Thinking {
            text: text.into(),
            signature: None,
            provider: Some(provider.into()),
        }
    }

    /// Visible text, if this is a text block.
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text { text } => Some(text),
            _ => None,
        }
    }

    /// Reasoning text, if this is a thinking block.
    pub fn as_thinking(&self) -> Option<&str> {
        match self {
            Self::Thinking { text, .. } => Some(text),
            _ => None,
        }
    }

    /// Image attachment, if this is an image block.
    pub fn as_image(&self) -> Option<&ImageAttachment> {
        match self {
            Self::Image(image) => Some(image),
            _ => None,
        }
    }
}

impl ContentBlock {
    /// Create an image block.
    pub fn image(image: ImageAttachment) -> Self {
        Self::Image(image)
    }
}

/// One canonical message in a conversation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatMessage {
    /// Stable UUID used by the store and UI.
    pub id: String,
    /// Author role.
    pub role: Role,
    /// Ordered content blocks.
    pub blocks: Vec<ContentBlock>,
    /// Relay slug of the model that produced an assistant message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Reported usage for an assistant message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// Error text when a response failed or was interrupted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Creation time in UTC.
    pub created_at: DateTime<Utc>,
}

impl ChatMessage {
    fn new(role: Role, blocks: Vec<ContentBlock>) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            role,
            blocks,
            model: None,
            usage: None,
            error: None,
            created_at: Utc::now(),
        }
    }

    /// A human text message.
    pub fn user(text: impl Into<String>) -> Self {
        Self::new(Role::User, vec![ContentBlock::text(text)])
    }

    /// An assistant message.
    pub fn assistant(
        model: impl Into<String>,
        blocks: Vec<ContentBlock>,
        usage: Option<Usage>,
    ) -> Self {
        let mut message = Self::new(Role::Assistant, blocks);
        message.model = Some(model.into());
        message.usage = usage;
        message
    }

    /// Attach an error to a message.
    pub fn with_error(mut self, error: impl Into<String>) -> Self {
        self.error = Some(error.into());
        self
    }

    /// All visible text, with a blank line between separate text blocks.
    ///
    /// An agent turn stores its text in chronological blocks (text, tool
    /// call, more text), so every place that needs the message as plain text
    /// (search, previews, export, replay, estimates) goes through this one
    /// helper. Blocks that are empty or whitespace-only are skipped.
    pub fn text(&self) -> String {
        join_parts(self.blocks.iter().filter_map(ContentBlock::as_text))
    }

    /// All reasoning text, with a blank line between separate thinking blocks.
    pub fn thinking(&self) -> String {
        join_parts(self.blocks.iter().filter_map(ContentBlock::as_thinking))
    }

    /// Whether the message has no visible content. Thinking-only turns are not
    /// useful to replay, so request assembly skips them.
    pub fn is_empty(&self) -> bool {
        self.text().trim().is_empty() && self.images().is_empty()
    }

    /// Attached images on this message.
    pub fn images(&self) -> Vec<ImageAttachment> {
        self.blocks
            .iter()
            .filter_map(ContentBlock::as_image)
            .cloned()
            .collect()
    }

    /// Build a user message from arbitrary content blocks.
    pub fn user_blocks(blocks: Vec<ContentBlock>) -> Self {
        Self::new(Role::User, blocks)
    }

    /// Append streamed text.
    ///
    /// Extends the last block when it is text; otherwise (no blocks yet, or
    /// the last block is a tool call, a tool result, or reasoning) starts a
    /// new text block, so blocks stay in chronological order.
    pub fn append_text(&mut self, chunk: &str) {
        match self.blocks.last_mut() {
            Some(ContentBlock::Text { text }) => text.push_str(chunk),
            _ => self.blocks.push(ContentBlock::text(chunk)),
        }
    }

    /// Append streamed reasoning, with the same chronological rule as
    /// [`ChatMessage::append_text`].
    pub fn append_thinking(&mut self, chunk: &str, provider: &str) {
        match self.blocks.last_mut() {
            Some(ContentBlock::Thinking { text, .. }) => text.push_str(chunk),
            _ => self.blocks.push(ContentBlock::thinking(chunk, provider)),
        }
    }
}

/// Join non-blank parts with a paragraph break. Parts are kept verbatim
/// otherwise, so a single block round-trips exactly.
fn join_parts<'a>(parts: impl Iterator<Item = &'a str>) -> String {
    let mut out = String::new();
    for part in parts.filter(|part| !part.trim().is_empty()) {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(part);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request_history;

    #[test]
    fn text_and_thinking_helpers_extract_only_their_blocks() {
        let mut message = ChatMessage::user("Hello");
        message.append_thinking("first ", "claude");
        message.append_thinking("second", "claude");
        message.append_text(" world");
        // The thinking block sits between, so the text lands in a new block.
        assert_eq!(message.text(), "Hello\n\n world");
        assert_eq!(message.thinking(), "first second");
        assert!(!message.is_empty());
    }

    fn tool_use(id: &str) -> ContentBlock {
        ContentBlock::ToolUse {
            id: id.into(),
            name: "read_file".into(),
            arguments: serde_json::json!({}),
        }
    }

    #[test]
    fn text_of_a_single_block_is_verbatim() {
        let message = ChatMessage::assistant("m", vec![ContentBlock::text("  one\n")], None);
        assert_eq!(message.text(), "  one\n");
    }

    #[test]
    fn text_joins_parts_around_tool_blocks_with_a_paragraph_break() {
        let message = ChatMessage::assistant(
            "m",
            vec![
                ContentBlock::text("Checking."),
                tool_use("c1"),
                ContentBlock::ToolResult {
                    id: "c1".into(),
                    output: "error: nope".into(),
                    is_error: true,
                },
                ContentBlock::text("Not found."),
            ],
            None,
        );
        assert_eq!(message.text(), "Checking.\n\nNot found.");
    }

    #[test]
    fn text_skips_empty_and_blank_blocks() {
        let message = ChatMessage::assistant(
            "m",
            vec![
                ContentBlock::text(""),
                ContentBlock::text("a"),
                ContentBlock::text("  \n"),
                tool_use("c1"),
                ContentBlock::text("b"),
            ],
            None,
        );
        assert_eq!(message.text(), "a\n\nb");
        let blank = ChatMessage::assistant("m", vec![ContentBlock::text(" ")], None);
        assert_eq!(blank.text(), "");
    }

    #[test]
    fn appends_follow_chronological_block_order() {
        let mut message = ChatMessage::assistant("m", Vec::new(), None);
        message.append_text("a");
        message.append_text("b");
        message.blocks.push(tool_use("c1"));
        message.append_text("c");
        message.append_thinking("t", "claude");
        message.append_thinking("u", "claude");
        message.append_text("d");
        assert_eq!(message.blocks.len(), 5);
        assert_eq!(message.text(), "ab\n\nc\n\nd");
        assert_eq!(message.thinking(), "tu");
    }

    #[test]
    fn empty_assistant_message_is_detected() {
        let message = ChatMessage::assistant("claude-sonnet-5-5", Vec::new(), None);
        assert!(message.is_empty());
    }

    #[test]
    fn unknown_blocks_deserialize_without_losing_the_message() {
        let json = r#"{
            "id":"m1","role":"assistant","blocks":[{"type":"future_block","data":1}],
            "created_at":"2026-11-14T00:00:00Z"
        }"#;
        let message: ChatMessage = serde_json::from_str(json).expect("valid message");
        assert_eq!(message.blocks, vec![ContentBlock::Unknown]);
        assert!(message.text().is_empty());
    }

    #[test]
    fn content_round_trips_through_json() {
        let mut message = ChatMessage::user("hi");
        message.append_thinking("thinking", "gemini");
        let json = serde_json::to_string(&message).expect("serialize");
        let parsed: ChatMessage = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(parsed, message);
    }

    #[test]
    fn image_blocks_round_trip_and_survive_request_history() {
        let image = ImageAttachment {
            media_type: "image/png".to_owned(),
            data: std::sync::Arc::new("AAAA".to_owned()),
            name: Some("x.png".to_owned()),
            width: None,
            height: None,
        };
        let message = ChatMessage::user_blocks(vec![ContentBlock::image(image.clone())]);
        assert!(!message.is_empty());
        assert_eq!(message.images(), vec![image]);
        let json = serde_json::to_string(&message).expect("serialize");
        let parsed: ChatMessage = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(parsed.images().len(), 1);
        let history = request_history(&[message]);
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].images.len(), 1);
    }
}
