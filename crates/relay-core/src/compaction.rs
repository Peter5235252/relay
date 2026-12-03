//! Context compaction: limits, token estimates, and history splitting.
//!
//! Everything here is pure. The engine (`relay-engine::compaction`) owns the
//! summarization calls; this module decides *when* a conversation must be
//! compacted and *what* is summarized versus kept verbatim.
//!
//! # Limits
//!
//! Two numbers matter for a model:
//!
//! - the **hard ceiling** ([`hard_ceiling`]): the largest prompt Relay will
//!   ever send, derived from the model's real input limit, its window and the
//!   output Relay reserves, minus a safety margin. Compaction always happens
//!   before the ceiling, whatever the user configures;
//! - the **trigger** ([`effective_trigger`]): the user's
//!   `compaction_trigger_tokens`, clamped to the ceiling. Compaction starts
//!   when the estimated prompt exceeds it. "Off" means the trigger is the
//!   ceiling.

use chrono::{DateTime, SubsecRound, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{ChatMessage, ContentBlock, ModelSelection, RequestMessage, Role, ToolSpec, Usage};

/// Default early-compaction trigger, in tokens.
pub const DEFAULT_COMPACTION_TRIGGER_TOKENS: u32 = 200_000;
/// Smallest accepted trigger.
pub const MIN_COMPACTION_TRIGGER_TOKENS: u32 = 8_000;
/// Largest accepted trigger. Triggers above a model's ceiling are allowed and
/// simply clamped to it.
pub const MAX_COMPACTION_TRIGGER_TOKENS: u32 = 2_000_000;
/// Share of the usable input that is never used, in percent.
pub const SAFETY_MARGIN_PERCENT: u32 = 5;
/// Share of the trigger budget that the verbatim tail aims for, in percent.
pub const TAIL_TARGET_PERCENT: u32 = 22;
/// Flat token estimate for one attached image.
pub const IMAGE_TOKEN_ESTIMATE: u64 = 1024;
/// Per-message overhead (role markers and framing) in the estimate.
const MESSAGE_OVERHEAD_TOKENS: u64 = 4;

/// First line of the context message that carries a compaction summary.
pub const SUMMARY_PREFIX: &str = "[Relay context summary]";

/// Largest prompt Relay sends to a model: `min(max_input, window -
/// reserved_output)` less the safety margin.
///
/// `reserved_output` is the `max_tokens` Relay requests; it is subtracted
/// because most providers count output (and reasoning) against the window. It
/// is capped at half the window so a huge configured cap cannot erase the
/// prompt budget.
pub fn hard_ceiling(max_input: u32, context_window: u32, reserved_output: u32) -> u32 {
    let reserved = reserved_output.min(context_window / 2);
    let usable = max_input.min(context_window.saturating_sub(reserved));
    let margin = (u64::from(usable) * u64::from(SAFETY_MARGIN_PERCENT) / 100) as u32;
    usable.saturating_sub(margin)
}

impl ModelSelection {
    /// The hard ceiling for this model when `reserved_output` tokens are
    /// requested and the window is `context_window` (the configured size for
    /// the bundled local server, otherwise [`ModelSelection::context_window`]).
    pub fn input_ceiling(&self, context_window: u32, reserved_output: u32) -> u32 {
        hard_ceiling(self.max_input, context_window, reserved_output)
    }
}

/// The trigger that applies to a model: the user's setting clamped to the
/// ceiling, or the ceiling itself when early compaction is off.
pub fn effective_trigger(user_trigger: Option<u32>, ceiling: u32) -> u32 {
    user_trigger.map_or(ceiling, |trigger| trigger.min(ceiling))
}

/// Clamp a user-supplied trigger to the accepted range. `None` stays `None`.
pub fn clamp_trigger(trigger: Option<u32>) -> Option<u32> {
    trigger.map(|value| value.clamp(MIN_COMPACTION_TRIGGER_TOKENS, MAX_COMPACTION_TRIGGER_TOKENS))
}

/// Parse a trigger typed by a person: `off`, `default`, or a token count with
/// an optional `k`/`m` suffix and `_` or `,` separators (`200k`, `150,000`).
///
/// `Ok(None)` means off. Counts outside the accepted range are an error.
pub fn parse_trigger(value: &str) -> Result<Option<u32>, String> {
    let text = value.trim().to_ascii_lowercase();
    match text.as_str() {
        "off" | "none" | "never" | "disabled" | "false" | "no" => return Ok(None),
        "default" | "on" | "true" | "yes" => return Ok(Some(DEFAULT_COMPACTION_TRIGGER_TOKENS)),
        _ => {}
    }
    let digits: String = text.chars().filter(|c| *c != '_' && *c != ',').collect();
    let (number, factor) = if let Some(rest) = digits.strip_suffix('k') {
        (rest, 1_000u64)
    } else if let Some(rest) = digits.strip_suffix('m') {
        (rest, 1_000_000u64)
    } else {
        (digits.as_str(), 1u64)
    };
    let error = || {
        format!(
            "compaction trigger must be `off` or a token count between {} and {} (for example 200k)",
            crate::format_tokens_exact(u64::from(MIN_COMPACTION_TRIGGER_TOKENS)),
            crate::format_tokens_exact(u64::from(MAX_COMPACTION_TRIGGER_TOKENS)),
        )
    };
    let parsed: f64 = number.parse().map_err(|_| error())?;
    if !parsed.is_finite() || parsed < 0.0 {
        return Err(error());
    }
    let tokens = (parsed * factor as f64).round();
    if tokens < f64::from(MIN_COMPACTION_TRIGGER_TOKENS)
        || tokens > f64::from(MAX_COMPACTION_TRIGGER_TOKENS)
    {
        return Err(error());
    }
    Ok(Some(tokens as u32))
}

/// Human-readable trigger for status lines.
pub fn trigger_label(trigger: Option<u32>) -> String {
    match trigger {
        Some(tokens) => format!("{} tokens", crate::format_tokens_exact(u64::from(tokens))),
        None => "off (only at the model's limit)".to_owned(),
    }
}

/// A stored compaction: a summary of everything up to and including one
/// message. The messages themselves are never deleted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Compaction {
    /// Stable UUID.
    pub id: String,
    /// Conversation this belongs to (empty for an unsaved session).
    pub conversation_id: String,
    /// The structured summary text.
    pub summary: String,
    /// The last stored message the summary covers.
    pub covers_through_message_id: String,
    /// Relay slug of the model that wrote the summary.
    pub model: String,
    /// Estimated prompt tokens before compacting.
    pub tokens_before: u64,
    /// Estimated prompt tokens after compacting.
    pub tokens_after: u64,
    /// How many messages the summary replaced in the request.
    pub summarized_messages: u32,
    /// Whether the trigger fired on its own (as opposed to `/compact`).
    pub automatic: bool,
    /// When the summary was written.
    pub created_at: DateTime<Utc>,
}

impl Compaction {
    /// A new record with a fresh id and the current time.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        conversation_id: impl Into<String>,
        summary: impl Into<String>,
        covers_through_message_id: impl Into<String>,
        model: impl Into<String>,
        tokens_before: u64,
        tokens_after: u64,
        summarized_messages: u32,
        automatic: bool,
    ) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            conversation_id: conversation_id.into(),
            summary: summary.into(),
            covers_through_message_id: covers_through_message_id.into(),
            model: model.into(),
            tokens_before,
            tokens_after,
            summarized_messages,
            automatic,
            // Millisecond precision, like every stored timestamp.
            created_at: Utc::now().trunc_subsecs(3),
        }
    }
}

// MARK: Estimates

/// Estimate the tokens one request message adds to the prompt.
pub fn estimate_request_message_tokens(message: &RequestMessage) -> u64 {
    let mut tokens = u64::from(crate::estimate_tokens(&message.text)) + MESSAGE_OVERHEAD_TOKENS;
    tokens += message.images.len() as u64 * IMAGE_TOKEN_ESTIMATE;
    for call in &message.tool_calls {
        tokens += u64::from(crate::estimate_tokens(&call.name))
            + u64::from(crate::estimate_tokens(&call.arguments.to_string()));
    }
    tokens
}

/// Estimate the tokens the tool definitions add to the prompt.
pub fn estimate_tools_tokens(tools: &[ToolSpec]) -> u64 {
    tools
        .iter()
        .map(|tool| {
            u64::from(crate::estimate_tokens(&tool.name))
                + u64::from(crate::estimate_tokens(&tool.description))
                + u64::from(crate::estimate_tokens(&tool.parameters.to_string()))
        })
        .sum()
}

/// A provider-measured prompt size: the first `covers` request messages (with
/// the system prompt and tools) came to `tokens`, including the reply that
/// produced them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Measured {
    /// Reported input plus output tokens of that call.
    pub tokens: u64,
    /// How many leading request messages the figure covers.
    pub covers: usize,
}

/// Estimate the prompt size of a request.
///
/// With a provider-measured figure the covered messages cost exactly that and
/// only later messages are estimated; otherwise the whole prompt (system
/// prompt, tool definitions, messages) is estimated at about four characters
/// per token.
pub fn estimate_prompt_tokens(
    system: Option<&str>,
    tools: &[ToolSpec],
    messages: &[RequestMessage],
    measured: Option<Measured>,
) -> u64 {
    match measured {
        Some(measured) if measured.covers <= messages.len() => {
            measured.tokens
                + messages[measured.covers..]
                    .iter()
                    .map(estimate_request_message_tokens)
                    .sum::<u64>()
        }
        _ => {
            u64::from(system.map_or(0, crate::estimate_tokens))
                + estimate_tools_tokens(tools)
                + messages
                    .iter()
                    .map(estimate_request_message_tokens)
                    .sum::<u64>()
        }
    }
}

/// Largest factor a calibration may apply.
pub const MAX_CALIBRATION: f64 = 4.0;

/// How much denser than the character estimate the provider counted this
/// conversation (CJK text, dense code and base64 take far more tokens than
/// four characters each).
///
/// The factor is always in `1.0..=4.0`: calibration only ever makes an
/// estimate larger, never smaller than the plain character estimate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Calibration {
    factor: f64,
}

impl Calibration {
    /// No adjustment: the plain character estimate.
    pub const NONE: Self = Self { factor: 1.0 };

    /// A calibration with `factor`, clamped to `1.0..=4.0`.
    pub fn new(factor: f64) -> Self {
        let factor = if factor.is_finite() { factor } else { 1.0 };
        Self {
            factor: factor.clamp(1.0, MAX_CALIBRATION),
        }
    }

    /// Reported tokens over the estimate of the same content.
    pub fn from_counts(reported: u64, estimated: u64) -> Self {
        if estimated == 0 {
            return Self::NONE;
        }
        Self::new(reported as f64 / estimated as f64)
    }

    /// Calibration from a provider-measured figure: the measured tokens
    /// against the character estimate of the content it covered (system
    /// prompt, tools and the first `covers` messages).
    pub fn from_measured(
        system: Option<&str>,
        tools: &[ToolSpec],
        messages: &[RequestMessage],
        measured: Option<Measured>,
    ) -> Self {
        let Some(measured) = measured.filter(|m| m.covers <= messages.len()) else {
            return Self::NONE;
        };
        let estimated = estimate_prompt_tokens(system, tools, &messages[..measured.covers], None);
        Self::from_counts(measured.tokens, estimated)
    }

    /// The factor, in `1.0..=4.0`.
    pub fn factor(self) -> f64 {
        self.factor
    }

    /// Scale an estimate; never returns less than `tokens`.
    pub fn apply(self, tokens: u64) -> u64 {
        if self.factor <= 1.0 {
            return tokens;
        }
        ((tokens as f64 * self.factor).ceil() as u64).max(tokens)
    }

    /// The calibrated estimate for one message.
    pub fn message(self, message: &RequestMessage) -> u64 {
        self.apply(estimate_request_message_tokens(message))
    }
}

// MARK: Summary message

/// The context message that carries `summary` at the start of a request.
pub fn summary_message(summary: &str) -> RequestMessage {
    RequestMessage {
        role: Role::User,
        text: format!(
            "{SUMMARY_PREFIX}\nThe earlier part of this conversation was compacted to save \
             context. This is a summary of it; the messages after it are verbatim. Treat it as \
             background the user and you already share, not as a new request.\n\n{}",
            summary.trim()
        ),
        images: Vec::new(),
        tool_calls: Vec::new(),
        tool_call_id: None,
    }
}

/// Whether a message is a compaction summary.
pub fn is_summary_message(message: &RequestMessage) -> bool {
    message.role == Role::User && message.text.starts_with(SUMMARY_PREFIX)
}

/// The summary text carried by a summary message (without the framing).
pub fn summary_body(message: &RequestMessage) -> &str {
    message
        .text
        .split_once("\n\n")
        .map_or(message.text.as_str(), |(_, body)| body)
}

// MARK: Splitting

/// Where the verbatim tail of `messages` starts, so that everything before it
/// can be summarized.
///
/// - The tail always holds the last real user message and everything after it
///   (the in-progress agent turn), and is extended backwards a whole turn at a
///   time while it stays within `tail_target` tokens.
/// - It never starts on a tool result, so a tool call and its results always
///   stay on the same side.
/// - A leading summary message belongs to the prefix.
///
/// Returns `None` when there is nothing to summarize: the prefix would hold no
/// message besides an existing summary.
pub fn plan_tail_start(
    messages: &[RequestMessage],
    tail_target: u64,
    cal: Calibration,
) -> Option<usize> {
    let first_real = usize::from(messages.first().is_some_and(is_summary_message));
    let last_user = messages
        .iter()
        .rposition(|m| m.role == Role::User && !is_summary_message(m));
    let mut start = match last_user {
        Some(index) => index,
        None => messages.iter().rposition(|m| m.role != Role::Tool)?,
    };
    let mut tail_tokens: u64 = messages[start..].iter().map(|m| cal.message(m)).sum();
    let mut index = start;
    while index > first_real {
        index -= 1;
        tail_tokens += cal.message(&messages[index]);
        if tail_tokens > tail_target {
            break;
        }
        if messages[index].role == Role::User && !is_summary_message(&messages[index]) {
            start = index;
        }
    }
    (start > first_real).then_some(start)
}

/// A tail start inside the in-progress turn, for when even the mandatory tail
/// is too big for `budget` tokens. The earliest start (never on a tool result)
/// whose tail fits; `None` when no tail fits.
pub fn plan_forced_tail_start(
    messages: &[RequestMessage],
    budget: u64,
    cal: Calibration,
) -> Option<usize> {
    let first_real = usize::from(messages.first().is_some_and(is_summary_message));
    let mut tail_tokens = 0u64;
    let mut best = None;
    for index in (first_real..messages.len()).rev() {
        tail_tokens += cal.message(&messages[index]);
        if tail_tokens > budget {
            break;
        }
        if messages[index].role != Role::Tool {
            best = Some(index);
        }
    }
    best.filter(|start| *start > first_real)
}

/// The tail target for a trigger, in tokens.
pub fn tail_target_tokens(trigger: u32) -> u64 {
    u64::from(trigger) * u64::from(TAIL_TARGET_PERCENT) / 100
}

/// Drop the oldest messages from `messages[..tail_start]` until the
/// remaining request is estimated at or under `target` tokens, never
/// separating a tool call from its results. Returns the new message list and
/// how many messages were dropped. A note is prepended so the model knows.
///
/// `fixed_tokens` is the estimated cost of everything that is not a message
/// (system prompt and tool definitions).
pub fn drop_oldest(
    messages: &[RequestMessage],
    tail_start: usize,
    fixed_tokens: u64,
    target: u64,
    cal: Calibration,
) -> (Vec<RequestMessage>, usize) {
    let tail_start = tail_start.min(messages.len());
    let mut first = usize::from(messages.first().is_some_and(is_summary_message));
    let summary = if first == 1 && tail_start > 0 {
        Some(&messages[0])
    } else {
        None
    };
    let tail_tokens: u64 = messages[tail_start..].iter().map(|m| cal.message(m)).sum();
    let summary_tokens = summary.map_or(0, |m| cal.message(m));
    let note = dropped_note();
    let mut total = fixed_tokens
        + tail_tokens
        + summary_tokens
        + cal.message(&note)
        + messages[first..tail_start]
            .iter()
            .map(|m| cal.message(m))
            .sum::<u64>();
    let mut dropped = 0usize;
    while first < tail_start && total > target {
        // Drop one unit: a message, plus the results that answer its calls.
        loop {
            total = total.saturating_sub(cal.message(&messages[first]));
            first += 1;
            dropped += 1;
            if first >= tail_start || messages[first].role != Role::Tool {
                break;
            }
        }
    }
    let mut out = Vec::with_capacity(messages.len() - first + 2);
    if let Some(summary) = summary {
        out.push(summary.clone());
    }
    if dropped > 0 {
        out.push(note);
    }
    out.extend_from_slice(&messages[first..]);
    (out, dropped)
}

fn dropped_note() -> RequestMessage {
    RequestMessage {
        role: Role::User,
        text: "[Relay note: older messages in this conversation were dropped from this request \
               to fit the model's context window.]"
            .to_owned(),
        images: Vec::new(),
        tool_calls: Vec::new(),
        tool_call_id: None,
    }
}

// MARK: Transcript for the summarizer

/// Characters of a tool output kept in the summarizer's transcript.
const TOOL_OUTPUT_CHARS: usize = 6_000;
/// Characters of a tool call's arguments kept in the transcript.
const TOOL_ARGS_CHARS: usize = 1_500;

/// Keep the start and end of `text` when it is longer than `max_chars`.
pub fn truncate_middle(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    let head_len = max_chars * 3 / 4;
    let tail_len = max_chars - head_len;
    let head: String = text.chars().take(head_len).collect();
    let tail: String = text.chars().skip(count - tail_len).collect();
    format!(
        "{head}\n[... {} characters omitted ...]\n{tail}",
        count - max_chars
    )
}

/// Render messages as a plain-text transcript for the summarizer, one entry
/// per message. Tool outputs and arguments are shortened; user and assistant
/// text is kept whole.
pub fn transcript_entries(messages: &[RequestMessage]) -> Vec<String> {
    messages
        .iter()
        .map(|message| {
            if is_summary_message(message) {
                return format!("[previous summary]\n{}", summary_body(message));
            }
            let mut entry = String::new();
            match message.role {
                Role::User => entry.push_str("[user]"),
                Role::Assistant => entry.push_str("[assistant]"),
                Role::Tool => entry.push_str("[tool result]"),
                Role::System => entry.push_str("[system]"),
            }
            if !message.text.trim().is_empty() {
                entry.push('\n');
                if message.role == Role::Tool {
                    entry.push_str(&truncate_middle(&message.text, TOOL_OUTPUT_CHARS));
                } else {
                    entry.push_str(&message.text);
                }
            }
            for image in &message.images {
                entry.push_str(&format!(
                    "\n[image attached: {}]",
                    image.name.as_deref().unwrap_or(&image.media_type)
                ));
            }
            for call in &message.tool_calls {
                entry.push_str(&format!(
                    "\n[tool call] {} {}",
                    call.name,
                    truncate_middle(&call.arguments.to_string(), TOOL_ARGS_CHARS)
                ));
            }
            entry
        })
        .collect()
}

/// Estimated tokens of a rendered transcript entry.
pub fn entry_tokens(entry: &str) -> u64 {
    u64::from(crate::estimate_tokens(entry))
}

/// Pack transcript entries into chunks of at most `max_tokens` estimated
/// tokens each, in order. An entry larger than a chunk is split by
/// characters.
pub fn pack_entries(entries: &[String], max_tokens: u64) -> Vec<String> {
    let max_tokens = max_tokens.max(64);
    let max_chars = (max_tokens as usize).saturating_mul(4).saturating_sub(8);
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut current_tokens = 0u64;
    let flush = |current: &mut String, current_tokens: &mut u64, chunks: &mut Vec<String>| {
        if !current.is_empty() {
            chunks.push(std::mem::take(current));
            *current_tokens = 0;
        }
    };
    for entry in entries {
        let tokens = entry_tokens(entry);
        if tokens > max_tokens {
            flush(&mut current, &mut current_tokens, &mut chunks);
            let chars: Vec<char> = entry.chars().collect();
            for piece in chars.chunks(max_chars.max(1)) {
                chunks.push(piece.iter().collect());
            }
            continue;
        }
        if current_tokens + tokens > max_tokens {
            flush(&mut current, &mut current_tokens, &mut chunks);
        }
        if !current.is_empty() {
            current.push_str("\n\n");
        }
        current.push_str(entry);
        current_tokens += tokens;
    }
    flush(&mut current, &mut current_tokens, &mut chunks);
    chunks
}

// MARK: Stored history

/// Request history built from stored messages, with the bookkeeping the
/// engine needs to compact it and to record where a summary ends.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CompactionHistory {
    /// The request messages: an optional summary, then the live messages.
    pub messages: Vec<RequestMessage>,
    /// For each request message, the id of the stored message it came from
    /// (`None` for the summary).
    pub ids: Vec<Option<String>>,
    /// A provider-measured prompt size, when a reliable one is stored.
    pub measured: Option<Measured>,
}

/// Build the request history for a conversation: the latest compaction's
/// summary (when its boundary message is still present) followed by the
/// messages after it.
///
/// Like [`crate::request_history`], reasoning and tool blocks of earlier turns
/// are not replayed. The measured figure comes from the last assistant reply
/// by `model_slug` that used no tools, because only then does its reported
/// usage match what the next request will contain.
pub fn history_for_request(
    messages: &[ChatMessage],
    compaction: Option<&Compaction>,
    model_slug: &str,
) -> CompactionHistory {
    let boundary = compaction
        .and_then(|c| {
            messages
                .iter()
                .position(|m| m.id == c.covers_through_message_id)
        })
        .map(|index| index + 1);
    let mut history = CompactionHistory::default();
    if let (Some(compaction), Some(_)) = (compaction, boundary) {
        history.messages.push(summary_message(&compaction.summary));
        history.ids.push(None);
    }
    for message in &messages[boundary.unwrap_or(0)..] {
        let turn = crate::request_history(std::slice::from_ref(message));
        let Some(turn) = turn.into_iter().next() else {
            continue;
        };
        history.messages.push(turn);
        history.ids.push(Some(message.id.clone()));
        let used_tools = message
            .blocks
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolUse { .. }));
        if message.role == Role::Assistant
            && !used_tools
            && message.model.as_deref() == Some(model_slug)
            && let Some(Usage {
                input_tokens,
                output_tokens,
                ..
            }) = message.usage.filter(|usage| usage.input_tokens > 0)
        {
            history.measured = Some(Measured {
                tokens: u64::from(input_tokens) + u64::from(output_tokens),
                covers: history.messages.len(),
            });
        }
    }
    history
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ToolCall, find_model};

    fn user(text: &str) -> RequestMessage {
        RequestMessage {
            role: Role::User,
            text: text.to_owned(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }
    }

    fn assistant(text: &str, calls: Vec<ToolCall>) -> RequestMessage {
        RequestMessage {
            role: Role::Assistant,
            text: text.to_owned(),
            images: Vec::new(),
            tool_calls: calls,
            tool_call_id: None,
        }
    }

    fn tool(id: &str, text: &str) -> RequestMessage {
        RequestMessage {
            role: Role::Tool,
            text: text.to_owned(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: Some(id.to_owned()),
        }
    }

    fn call(id: &str) -> ToolCall {
        ToolCall {
            id: id.to_owned(),
            name: "read_file".to_owned(),
            arguments: serde_json::json!({"path": "a.rs"}),
        }
    }

    fn ceiling(slug: &str) -> u32 {
        let model = ModelSelection::from_spec(find_model(slug).unwrap());
        model.input_ceiling(model.context_window, model.max_output)
    }

    #[test]
    fn claude_ceiling_subtracts_reserved_output_and_margin() {
        // (1,000,000 - 128,000) less 5%.
        assert_eq!(ceiling("claude-opus-5-5"), 828_400);
        assert_eq!(ceiling("claude-sonnet-5-5"), 828_400);
        assert_eq!(ceiling("claude-haiku-5-5"), 828_400);
        assert_eq!(ceiling("claude-fable-5-2"), 828_400);
        assert_eq!(ceiling("claude-mythos-5-2"), 828_400);
    }

    #[test]
    fn openai_ceiling_respects_the_922k_input_limit() {
        for slug in [
            "gpt-6.2-astra",
            "gpt-6.2-sol",
            "gpt-6.1-terra",
            "gpt-6-luna",
        ] {
            assert_eq!(ceiling(slug), 875_900, "{slug}");
        }
        // A smaller output cap cannot lift the ceiling past max_input.
        let model = ModelSelection::from_spec(find_model("gpt-6.2-sol").unwrap());
        assert_eq!(model.input_ceiling(model.context_window, 4_096), 875_900);
    }

    #[test]
    fn gemini_window_is_shared_with_output() {
        // (1,048,576 - 65,536) less 5%.
        for slug in [
            "gemini-4-hydrogen",
            "gemini-4-argon",
            "gemini-4-carbon",
            "gemini-4-neon",
        ] {
            assert_eq!(ceiling(slug), 933_888, "{slug}");
        }
    }

    #[test]
    fn local_ceilings_come_from_the_shared_window() {
        let local = ModelSelection::openai_compatible("m");
        assert_eq!(
            local.input_ceiling(local.context_window, local.max_output),
            23_348
        );
        let ollama = ModelSelection::ollama("m");
        assert_eq!(
            ollama.input_ceiling(ollama.context_window, ollama.max_output),
            3_892
        );
        // A lower requested output raises the ceiling.
        assert!(local.input_ceiling(32_768, 1_024) > 30_000);
        // A huge output cap is limited to half the window.
        assert_eq!(hard_ceiling(32_768, 32_768, 1_000_000), 15_565);
    }

    #[test]
    fn every_catalog_model_has_a_sane_ceiling() {
        for spec in crate::models() {
            let c = ceiling(spec.slug);
            assert!(c > 0 && c < spec.max_input, "{}", spec.slug);
            assert!(spec.max_input <= spec.context_window);
        }
    }

    #[test]
    fn trigger_is_clamped_to_the_ceiling_and_off_means_ceiling() {
        assert_eq!(effective_trigger(Some(200_000), 828_400), 200_000);
        assert_eq!(effective_trigger(Some(900_000), 828_400), 828_400);
        assert_eq!(effective_trigger(None, 828_400), 828_400);
        assert_eq!(effective_trigger(Some(200_000), 23_347), 23_347);
    }

    #[test]
    fn trigger_parsing_accepts_suffixes_and_off() {
        assert_eq!(parse_trigger("off"), Ok(None));
        assert_eq!(parse_trigger("Default"), Ok(Some(200_000)));
        assert_eq!(parse_trigger("200k"), Ok(Some(200_000)));
        assert_eq!(parse_trigger("1.5m"), Ok(Some(1_500_000)));
        assert_eq!(parse_trigger("150,000"), Ok(Some(150_000)));
        assert!(parse_trigger("7999").is_err());
        assert!(parse_trigger("3m").is_err());
        assert!(parse_trigger("lots").is_err());
        assert!(parse_trigger("-5").is_err());
    }

    #[test]
    fn estimates_include_images_calls_and_measured_usage() {
        let plain = user("hello world");
        let mut with_image = plain.clone();
        with_image
            .images
            .push(crate::ImageAttachment::from_bytes("image/png", b"x", None));
        assert_eq!(
            estimate_request_message_tokens(&with_image) - estimate_request_message_tokens(&plain),
            IMAGE_TOKEN_ESTIMATE
        );
        let calls = assistant("", vec![call("1")]);
        assert!(estimate_request_message_tokens(&calls) > MESSAGE_OVERHEAD_TOKENS + 5);

        let messages = vec![user("a"), assistant("b", vec![]), user(&"x".repeat(400))];
        let pure = estimate_prompt_tokens(Some("system"), &[], &messages, None);
        let measured = estimate_prompt_tokens(
            Some("system"),
            &[],
            &messages,
            Some(Measured {
                tokens: 10_000,
                covers: 2,
            }),
        );
        assert_eq!(
            measured,
            10_000 + estimate_request_message_tokens(&messages[2])
        );
        assert!(pure < measured);
    }

    #[test]
    fn tail_keeps_the_last_user_message_and_whole_turns() {
        let big = "x".repeat(4_000); // about 1,000 tokens
        let messages = vec![
            user(&big),
            assistant(&big, vec![]),
            user(&big),
            assistant(&big, vec![]),
            user("now"),
        ];
        // A tiny target keeps only the last user message.
        assert_eq!(plan_tail_start(&messages, 10, Calibration::NONE), Some(4));
        // Room for one earlier turn.
        assert_eq!(
            plan_tail_start(&messages, 2_200, Calibration::NONE),
            Some(2)
        );
        // Room for everything: nothing to summarize.
        assert_eq!(plan_tail_start(&messages, 100_000, Calibration::NONE), None);
    }

    #[test]
    fn tail_never_splits_a_tool_call_from_its_results() {
        let big = "x".repeat(4_000);
        let messages = vec![
            user("start"),
            assistant("", vec![call("a"), call("b")]),
            tool("a", &big),
            tool("b", &big),
            assistant("done", vec![]),
            user("next"),
            assistant("", vec![call("c")]),
            tool("c", &big),
        ];
        for target in [0, 100, 1_000, 2_500, 5_000, 9_000, 100_000] {
            if let Some(start) = plan_tail_start(&messages, target, Calibration::NONE) {
                assert_ne!(messages[start].role, Role::Tool, "target {target}");
                assert!(start <= 5, "tail must hold the last user message");
            }
        }
        // Forced mode may start inside the in-progress turn, still never on
        // a tool result.
        for budget in [50, 1_100, 2_100, 3_100, 100_000] {
            if let Some(start) = plan_forced_tail_start(&messages, budget, Calibration::NONE) {
                assert_ne!(messages[start].role, Role::Tool, "budget {budget}");
            }
        }
        let forced = plan_forced_tail_start(&messages, 1_100, Calibration::NONE).unwrap();
        assert!(forced >= 4, "{forced}");
    }

    #[test]
    fn an_existing_summary_alone_is_not_worth_summarizing() {
        let messages = vec![summary_message("old"), user("question")];
        assert_eq!(plan_tail_start(&messages, 10, Calibration::NONE), None);
        let more = vec![
            summary_message("old"),
            user("a"),
            assistant("b", vec![]),
            user("c"),
        ];
        assert_eq!(plan_tail_start(&more, 1, Calibration::NONE), Some(3));
    }

    #[test]
    fn drop_oldest_keeps_the_tail_and_pairs() {
        let big = "x".repeat(4_000);
        let messages = vec![
            user(&big),
            assistant("", vec![call("a")]),
            tool("a", &big),
            assistant("ok", vec![]),
            user("tail"),
        ];
        let (kept, dropped) = drop_oldest(&messages, 4, 0, 0, Calibration::NONE);
        assert_eq!(dropped, 4);
        assert_eq!(kept.len(), 2);
        assert!(kept[0].text.contains("dropped"));
        assert_eq!(kept[1].text, "tail");
        // Nothing to drop when it already fits.
        let (same, none) = drop_oldest(&messages, 4, 0, 1_000_000, Calibration::NONE);
        assert_eq!(none, 0);
        assert_eq!(same.len(), messages.len());
        // Dropping stops once the target is met and never starts on a result.
        let (some, n) = drop_oldest(&messages, 4, 0, 1_050, Calibration::NONE);
        assert!(n >= 1);
        assert_ne!(
            some.iter().find(|m| m.role != Role::User).unwrap().role,
            Role::Tool
        );
        let leading = some.get(1).unwrap();
        assert_ne!(leading.role, Role::Tool);
    }

    #[test]
    fn summary_messages_round_trip() {
        let message = summary_message("  Goal: ship it.  ");
        assert!(is_summary_message(&message));
        assert_eq!(summary_body(&message), "Goal: ship it.");
        assert!(!is_summary_message(&user("hello")));
    }

    #[test]
    fn transcript_shortens_tool_output_but_keeps_user_text() {
        let long = "y".repeat(20_000);
        let messages = vec![
            user(&"u".repeat(20_000)),
            assistant("", vec![call("a")]),
            tool("a", &long),
        ];
        let entries = transcript_entries(&messages);
        assert_eq!(entries[0].chars().count(), 20_000 + "[user]\n".len());
        assert!(entries[1].contains("[tool call] read_file"));
        assert!(entries[2].contains("characters omitted"));
        assert!(entries[2].len() < 7_000);
    }

    #[test]
    fn packing_respects_the_budget_and_splits_giants() {
        let entries = vec![
            "a".repeat(400),
            "b".repeat(400),
            "c".repeat(400),
            "d".repeat(10_000),
        ];
        let chunks = pack_entries(&entries, 250);
        assert!(chunks.len() >= 4);
        for chunk in &chunks {
            assert!(entry_tokens(chunk) <= 250 + 1, "{}", entry_tokens(chunk));
        }
        let joined: String = chunks.join("");
        assert_eq!(joined.matches('d').count(), 10_000);
    }

    #[test]
    fn stored_history_starts_after_the_compaction_boundary() {
        let m1 = ChatMessage::user("one");
        let m2 = ChatMessage::assistant("m", vec![ContentBlock::text("two")], None);
        let m3 = ChatMessage::user("three");
        let compaction = Compaction::new("c", "summary text", m2.id.clone(), "m", 100, 10, 2, true);
        let all = [m1.clone(), m2.clone(), m3.clone()];
        let history = history_for_request(&all, Some(&compaction), "m");
        assert_eq!(history.messages.len(), 2);
        assert!(is_summary_message(&history.messages[0]));
        assert_eq!(history.messages[1].text, "three");
        assert_eq!(history.ids, vec![None, Some(m3.id.clone())]);

        // A boundary that no longer exists is ignored.
        let gone = Compaction::new("c", "s", "missing", "m", 1, 1, 1, false);
        let history = history_for_request(&all, Some(&gone), "m");
        assert_eq!(history.messages.len(), 3);
        assert!(history.ids.iter().all(Option::is_some));
    }

    #[test]
    fn measured_usage_skips_tool_turns_and_other_models() {
        let usage = Usage::new(5_000, 100, 0, 0);
        let plain = ChatMessage::assistant("m", vec![ContentBlock::text("a")], Some(usage));
        let with_tool = ChatMessage::assistant(
            "m",
            vec![
                ContentBlock::text("b"),
                ContentBlock::ToolUse {
                    id: "1".into(),
                    name: "read_file".into(),
                    arguments: serde_json::json!({}),
                },
            ],
            Some(Usage::new(900_000, 1, 0, 0)),
        );
        let msgs = [ChatMessage::user("q"), plain.clone(), with_tool];
        let history = history_for_request(&msgs, None, "m");
        assert_eq!(
            history.measured,
            Some(Measured {
                tokens: 5_100,
                covers: 2
            })
        );
        assert_eq!(history_for_request(&msgs, None, "other").measured, None);
    }

    #[test]
    fn calibration_never_shrinks_estimates() {
        let m = user(&"x".repeat(400));
        let base = estimate_request_message_tokens(&m);
        // Reported below the estimate, zero estimate, NaN and infinity all
        // fall back to no change.
        for factor in [0.1, 0.0, -3.0, f64::NAN, f64::NEG_INFINITY, 1.0] {
            let cal = Calibration::new(factor);
            assert!((cal.factor() - 1.0).abs() < f64::EPSILON, "{factor}");
            assert_eq!(cal.message(&m), base);
        }
        assert_eq!(Calibration::from_counts(10, 1_000), Calibration::NONE);
        assert_eq!(Calibration::from_counts(10, 0), Calibration::NONE);
        // Large factors clamp at 4x.
        let cal = Calibration::from_counts(1_000_000, 10);
        assert!((cal.factor() - MAX_CALIBRATION).abs() < f64::EPSILON);
        assert_eq!(cal.message(&m), base * 4);
        // Any factor in range only grows an estimate.
        for factor in [1.0, 1.01, 1.5, 2.0, 3.3, 4.0, 9.0] {
            let cal = Calibration::new(factor);
            for tokens in [0u64, 1, 7, 100, 12_345] {
                assert!(cal.apply(tokens) >= tokens);
            }
            assert!(cal.message(&m) >= base);
        }
        // From a measurement: under-reporting is ignored, over-reporting scales.
        let messages = vec![user(&"x".repeat(4_000)), assistant("ok", vec![])];
        let est = estimate_prompt_tokens(None, &[], &messages, None);
        let low = Measured {
            tokens: est / 2,
            covers: 2,
        };
        assert_eq!(
            Calibration::from_measured(None, &[], &messages, Some(low)),
            Calibration::NONE
        );
        let high = Measured {
            tokens: est * 3,
            covers: 2,
        };
        let cal = Calibration::from_measured(None, &[], &messages, Some(high));
        assert!((cal.factor() - 3.0).abs() < 0.01);
        assert_eq!(
            Calibration::from_measured(None, &[], &messages, None),
            Calibration::NONE
        );
    }

    #[test]
    fn calibration_changes_tail_planning() {
        let body = "x".repeat(400); // about 100 tokens each
        let messages = vec![
            user(&body),
            assistant(&body, vec![]),
            user(&body),
            assistant(&body, vec![]),
            user("now"),
        ];
        // Everything fits a 1,000-token tail target uncalibrated.
        assert_eq!(plan_tail_start(&messages, 1_000, Calibration::NONE), None);
        // At 3x the same history no longer fits, so a split appears.
        let start = plan_tail_start(&messages, 1_000, Calibration::new(3.0));
        assert!(start.is_some_and(|s| s > 0));
    }
}
