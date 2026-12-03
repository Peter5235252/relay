//! Front-end-neutral pieces of one chat turn.
//!
//! The agent loop itself lives in [`crate::streaming`]. Everything a front end
//! has to do *around* it (folding stream events into the assistant message,
//! deciding whether a turn is worth storing, reading attachments, estimating
//! context usage) is the same for the CLI, the desktop app, and the daemon, so
//! it lives here once:
//!
//! - [`TurnAccumulator`] folds [`StreamEvent`]s into an assistant
//!   [`ChatMessage`] and reports what changed so the caller can render or
//!   broadcast it.
//! - [`attachments`] reads files into message content with one set of rules.
//! - [`context`] estimates tokens and the context meter.
//!
//! Nothing here spawns tasks, awaits, or touches a runtime. Front ends keep
//! their own event loops, approval UI, rendering, and IPC.

pub mod attachments;
pub mod context;

use relay_core::{ChatMessage, ContentBlock, ModelSelection, Provider, ToolCall, Usage};
use relay_providers::StreamEvent;
use relay_store::{AppendOutcome, Store, StoreError};

/// Prefix the engine gives a tool output when the call failed, was denied,
/// or was cancelled (`error: denied by user`, `error: cancelled`, ...).
const TOOL_ERROR_PREFIX: &str = "error:";

/// Whether a tool output reports a failure.
///
/// The engine signals tool failures in-band by prefixing the output with
/// `error:`. Providers never read the stored flag, so this only drives
/// display and diagnostics.
pub fn tool_output_is_error(output: &str) -> bool {
    output.starts_with(TOOL_ERROR_PREFIX)
}

/// What one [`StreamEvent`] changed. Borrows from the event, so a front end
/// can render or broadcast it without cloning.
#[derive(Debug, Clone, PartialEq)]
pub enum TurnUpdate<'a> {
    /// Visible answer text was appended.
    Text(&'a str),
    /// Reasoning text was appended.
    Thinking(&'a str),
    /// Usage was reported. Carries the merged total so far, not the delta.
    Usage(Usage),
    /// The model requested a tool call (a `ToolUse` block was added).
    ToolCall(&'a ToolCall),
    /// A tool finished (a `ToolResult` block was added).
    ToolResult {
        /// Matching tool-call id.
        id: &'a str,
        /// Tool name.
        name: &'a str,
        /// Tool output.
        output: &'a str,
        /// Whether the output reports a failure.
        is_error: bool,
    },
    /// A user-facing notice. It is not part of the stored message.
    Notice(&'a str),
    /// A memory tool changed the memory store. It is not part of the stored
    /// message; front ends show it and offer the undo.
    MemoryChanged {
        /// What happened.
        action: relay_core::MemoryAction,
        /// Id of the memory.
        id: &'a str,
        /// The memory's text on one line.
        summary: &'a str,
        /// Reverses the change (see `memory::apply_undo`).
        undo: &'a relay_core::UndoToken,
    },
    /// The older messages were compacted into a summary. It is not part of
    /// the stored message: front ends show a divider and remember the
    /// summary (the engine already stored it when it had a store).
    Compacted {
        /// Id of the compaction.
        id: &'a str,
        /// Estimated prompt tokens before.
        before_tokens: u64,
        /// Estimated prompt tokens after.
        after_tokens: u64,
        /// Messages the summary replaced in the request.
        summarized_messages: u32,
        /// Whether the trigger fired on its own (`false` for `/compact`).
        automatic: bool,
        /// The summary text.
        summary: &'a str,
        /// The last stored message the summary covers.
        covers_through_message_id: Option<&'a str>,
    },
    /// The stream finished normally. Nothing changed in the message.
    Done {
        /// Provider finish reason, when reported.
        stop_reason: Option<&'a str>,
    },
}

/// How a turn ended, as seen by the front end.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnOutcome {
    /// Provider or transport error reported on the stream's error channel.
    pub error: Option<String>,
    /// Whether the user cancelled the turn.
    pub cancelled: bool,
}

/// Pure state machine that builds the assistant message for one turn.
///
/// Blocks are chronological: a text or reasoning chunk extends the message's
/// last block when it is the same kind, and otherwise starts a new block, so a
/// turn reads `[Thinking, Text, ToolUse, ToolResult, Text]` in the order it
/// happened. Tool calls and results are appended in arrival order. Usage
/// events merge with [`Usage::merge_max`].
#[derive(Debug, Clone)]
pub struct TurnAccumulator {
    provider: Provider,
    message: ChatMessage,
    usage: Option<Usage>,
}

impl TurnAccumulator {
    /// Start a turn for `model_slug`, served by `provider`.
    pub fn new(model_slug: impl Into<String>, provider: Provider) -> Self {
        Self {
            provider,
            message: ChatMessage::assistant(model_slug, Vec::new(), None),
            usage: None,
        }
    }

    /// Start a turn for a resolved model.
    pub fn for_model(model: &ModelSelection) -> Self {
        Self::new(model.slug.clone(), model.provider)
    }

    /// Fold one event into the message and say what changed.
    pub fn apply<'a>(&mut self, event: &'a StreamEvent) -> TurnUpdate<'a> {
        match event {
            StreamEvent::Text(chunk) => {
                self.message.append_text(chunk);
                TurnUpdate::Text(chunk)
            }
            StreamEvent::Thinking(chunk) => {
                self.message.append_thinking(chunk, self.provider.id());
                TurnUpdate::Thinking(chunk)
            }
            StreamEvent::Usage(usage) => {
                let merged = match &mut self.usage {
                    Some(existing) => {
                        existing.merge_max(*usage);
                        *existing
                    }
                    None => {
                        self.usage = Some(*usage);
                        *usage
                    }
                };
                self.message.usage = self.usage;
                TurnUpdate::Usage(merged)
            }
            StreamEvent::ToolCall(call) => {
                self.message.blocks.push(ContentBlock::ToolUse {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    arguments: call.arguments.clone(),
                });
                TurnUpdate::ToolCall(call)
            }
            StreamEvent::ToolResult { id, name, output } => {
                let is_error = tool_output_is_error(output);
                self.message.blocks.push(ContentBlock::ToolResult {
                    id: id.clone(),
                    output: output.clone(),
                    is_error,
                });
                TurnUpdate::ToolResult {
                    id,
                    name,
                    output,
                    is_error,
                }
            }
            StreamEvent::Notice(notice) => TurnUpdate::Notice(notice),
            StreamEvent::MemoryChanged {
                action,
                id,
                summary,
                undo,
            } => TurnUpdate::MemoryChanged {
                action: *action,
                id,
                summary,
                undo,
            },
            StreamEvent::Compacted {
                id,
                before_tokens,
                after_tokens,
                summarized_messages,
                automatic,
                summary,
                covers_through_message_id,
            } => TurnUpdate::Compacted {
                id,
                before_tokens: *before_tokens,
                after_tokens: *after_tokens,
                summarized_messages: *summarized_messages,
                automatic: *automatic,
                summary,
                covers_through_message_id: covers_through_message_id.as_deref(),
            },
            StreamEvent::Done { stop_reason } => TurnUpdate::Done {
                stop_reason: stop_reason.as_deref(),
            },
        }
    }

    /// The message built so far.
    pub fn message(&self) -> &ChatMessage {
        &self.message
    }

    /// All visible text received so far, with a paragraph break between the
    /// parts that were separated by tool calls (see [`ChatMessage::text`]).
    pub fn text(&self) -> String {
        self.message.text()
    }

    /// All reasoning text received so far (see [`ChatMessage::thinking`]).
    pub fn thinking(&self) -> String {
        self.message.thinking()
    }

    /// Usage merged across every report so far.
    pub fn usage(&self) -> Option<Usage> {
        self.usage
    }

    /// End the turn.
    ///
    /// An error is kept only when the turn was not cancelled: a cancelled
    /// stream reports a "cancelled" error that is not worth showing or storing.
    pub fn finish(self, outcome: TurnOutcome) -> FinishedTurn {
        let TurnOutcome { error, cancelled } = outcome;
        let error = if cancelled { None } else { error };
        let mut message = self.message;
        message.error = error.clone();
        let text = message.text();
        let thinking = message.thinking();
        FinishedTurn {
            message,
            text,
            thinking,
            usage: self.usage,
            error,
            cancelled,
        }
    }
}

/// A completed turn, ready to show, report, and store.
#[derive(Debug, Clone, PartialEq)]
pub struct FinishedTurn {
    /// The assistant message (with `usage` and `error` set).
    pub message: ChatMessage,
    /// Visible answer text; parts separated by tool calls are joined with a
    /// blank line.
    pub text: String,
    /// Reasoning text, whether or not the front end displays it.
    pub thinking: String,
    /// Merged usage, when the provider reported any.
    pub usage: Option<Usage>,
    /// The error to show, already suppressed when the turn was cancelled.
    pub error: Option<String>,
    /// Whether the user cancelled the turn.
    pub cancelled: bool,
}

impl FinishedTurn {
    /// Whether the message is worth storing: it has visible text, reasoning,
    /// or an error. A turn that produced nothing (for example cancelled before
    /// the first token, or only tool calls) leaves no empty message behind.
    pub fn should_persist(&self) -> bool {
        !self.text.trim().is_empty() || !self.thinking.trim().is_empty() || self.error.is_some()
    }

    /// List-price cost of the turn, when usage and pricing are both known.
    pub fn cost(&self, model: &ModelSelection) -> Option<f64> {
        self.usage.and_then(|usage| model.estimate_cost(&usage))
    }
}

/// Store the finished turn's message when [`FinishedTurn::should_persist`]
/// says so. Returns the store's outcome when a message was written, `None`
/// when the turn was not worth storing.
pub fn persist_finished_turn(
    store: &Store,
    conversation_id: &str,
    turn: &FinishedTurn,
) -> Result<Option<AppendOutcome>, StoreError> {
    if !turn.should_persist() {
        return Ok(None);
    }
    store
        .append_message(conversation_id, &turn.message)
        .map(Some)
}

#[cfg(test)]
mod tests;
