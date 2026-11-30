//! Token estimates and the context meter.

use relay_core::{ChatMessage, ContentBlock, Usage, estimate_tokens};

/// Rough token cost charged for each image on a message.
pub const IMAGE_TOKEN_ESTIMATE: u64 = 1024;

/// Estimate the tokens one message adds to the context window.
pub fn estimate_message_tokens(message: &ChatMessage) -> u64 {
    let mut tokens = u64::from(estimate_tokens(&message.text())) + 4;
    for block in &message.blocks {
        match block {
            ContentBlock::ToolUse { arguments, .. } => {
                tokens += u64::from(estimate_tokens(&arguments.to_string()));
            }
            ContentBlock::ToolResult { output, .. } => {
                tokens += u64::from(estimate_tokens(output));
            }
            ContentBlock::Image(_) => tokens += IMAGE_TOKEN_ESTIMATE,
            _ => {}
        }
    }
    tokens
}

/// How full the context window is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ContextUsage {
    /// Tokens in use.
    pub used: u64,
    /// The model's context window, in tokens.
    pub window: u32,
    /// `used` as a percentage of `window` (0 when the window is unknown).
    pub percent: f64,
    /// Whether `used` is a pure estimate, because no message has reported
    /// usage yet.
    pub estimated: bool,
}

/// Compute the context meter for a conversation.
///
/// A provider's usage describes the prompt as it was for that reply, so the
/// meter starts from the last reported usage (input plus output) and adds an
/// estimate for every message after it. With no reported usage at all, the
/// whole conversation is estimated. Pass the stored messages chained with a
/// turn that has not been stored yet to include it.
pub fn context_usage<'a>(
    messages: impl IntoIterator<Item = &'a ChatMessage>,
    window: u32,
) -> ContextUsage {
    let mut reported: Option<Usage> = None;
    let mut estimate_since_report = 0u64;
    let mut estimate_total = 0u64;
    for message in messages {
        let estimate = estimate_message_tokens(message);
        estimate_total += estimate;
        match message.usage {
            Some(usage) => {
                reported = Some(usage);
                estimate_since_report = 0;
            }
            None => estimate_since_report += estimate,
        }
    }
    let (used, estimated) = match reported {
        Some(usage) => (usage.total_tokens() + estimate_since_report, false),
        None => (estimate_total, true),
    };
    let percent = if window > 0 {
        used as f64 / f64::from(window) * 100.0
    } else {
        0.0
    };
    ContextUsage {
        used,
        window,
        percent,
        estimated,
    }
}

/// Token totals across a conversation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionTokens {
    /// Reported input tokens, summed over every reply.
    pub input: u64,
    /// Reported output tokens, summed over every reply.
    pub output: u64,
    /// Estimated tokens in the whole conversation.
    pub estimated: u64,
}

impl SessionTokens {
    /// Whether any reply reported usage.
    pub fn has_reported(&self) -> bool {
        self.input + self.output > 0
    }

    /// Reported tokens when there are any, otherwise the estimate.
    pub fn total(&self) -> u64 {
        if self.has_reported() {
            self.input + self.output
        } else {
            self.estimated
        }
    }
}

/// Sum a conversation's token usage.
pub fn session_tokens<'a>(messages: impl IntoIterator<Item = &'a ChatMessage>) -> SessionTokens {
    let mut totals = SessionTokens::default();
    for message in messages {
        totals.estimated += estimate_message_tokens(message);
        if let Some(usage) = message.usage {
            totals.input += u64::from(usage.input_tokens);
            totals.output += u64::from(usage.output_tokens);
        }
    }
    totals
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use relay_core::ImageAttachment;

    fn assistant(text: &str, usage: Option<Usage>) -> ChatMessage {
        ChatMessage::assistant("m", vec![ContentBlock::text(text)], usage)
    }

    #[test]
    fn images_cost_a_flat_amount() {
        let plain = ChatMessage::user("hi");
        let with_image = ChatMessage::user_blocks(vec![
            ContentBlock::text("hi"),
            ContentBlock::image(ImageAttachment::from_bytes("image/png", b"x", None)),
        ]);
        assert_eq!(
            estimate_message_tokens(&with_image) - estimate_message_tokens(&plain),
            IMAGE_TOKEN_ESTIMATE
        );
    }

    #[test]
    fn tool_blocks_count_toward_the_estimate() {
        let mut message = assistant("ok", None);
        let base = estimate_message_tokens(&message);
        message.blocks.push(ContentBlock::ToolUse {
            id: "1".into(),
            name: "read_file".into(),
            arguments: serde_json::json!({"path": "a/very/long/path/to/some/file.rs"}),
        });
        message.blocks.push(ContentBlock::ToolResult {
            id: "1".into(),
            output: "x".repeat(400),
            is_error: false,
        });
        assert!(estimate_message_tokens(&message) > base + 90);
    }

    #[test]
    fn no_usage_yet_is_a_pure_estimate() {
        let messages = [ChatMessage::user("hello there"), assistant("hi", None)];
        let expected: u64 = messages.iter().map(estimate_message_tokens).sum();
        let meter = context_usage(&messages, 1000);
        assert!(meter.estimated);
        assert_eq!(meter.used, expected);
        assert!((meter.percent - expected as f64 / 10.0).abs() < 1e-9);
    }

    #[test]
    fn reported_usage_plus_estimate_for_later_messages() {
        let usage = Usage::new(100, 50, 0, 0);
        let later = ChatMessage::user("a follow up question");
        let messages = [
            ChatMessage::user("first"),
            assistant("answer", Some(usage)),
            later.clone(),
        ];
        let meter = context_usage(&messages, 2000);
        assert!(!meter.estimated);
        assert_eq!(meter.used, 150 + estimate_message_tokens(&later));
    }

    #[test]
    fn the_last_reported_usage_wins() {
        let messages = [
            assistant("one", Some(Usage::new(10, 5, 0, 0))),
            assistant("two", Some(Usage::new(200, 20, 0, 0))),
        ];
        assert_eq!(context_usage(&messages, 1000).used, 220);
    }

    #[test]
    fn unstored_turn_can_be_chained_on() {
        let stored = [ChatMessage::user("question")];
        let finished = assistant("answer", Some(Usage::new(30, 10, 0, 0)));
        let meter = context_usage(stored.iter().chain(std::iter::once(&finished)), 400);
        assert_eq!(meter.used, 40);
        assert!((meter.percent - 10.0).abs() < 1e-9);
    }

    #[test]
    fn unknown_window_gives_zero_percent() {
        let meter = context_usage(&[ChatMessage::user("x")], 0);
        assert_eq!(meter.percent, 0.0);
        assert_eq!(context_usage(&[], 100).used, 0);
    }

    #[test]
    fn session_tokens_prefer_reported_usage() {
        let messages = [
            ChatMessage::user("q"),
            assistant("a", Some(Usage::new(10, 5, 0, 0))),
            assistant("b", Some(Usage::new(20, 7, 0, 0))),
        ];
        let tokens = session_tokens(&messages);
        assert_eq!((tokens.input, tokens.output), (30, 12));
        assert!(tokens.has_reported());
        assert_eq!(tokens.total(), 42);

        let unreported = session_tokens(&[ChatMessage::user("q")]);
        assert!(!unreported.has_reported());
        assert_eq!(unreported.total(), unreported.estimated);
        assert!(unreported.estimated > 0);
    }
}
