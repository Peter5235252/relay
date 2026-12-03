#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

//! Core domain types for Relay.
//!
//! This crate deliberately has no I/O. It owns the canonical conversation
//! format, the model catalog, prompt assembly, and usage accounting so every
//! provider and the UI speak the same language.
//!
//! # Canonical history
//!
//! Conversations are stored as [`ChatMessage`] values with typed
//! [`ContentBlock`]s. Provider-specific fields (for example Anthropic thinking
//! signatures) never become required to render or replay a conversation.
//! Reasoning blocks are display artifacts: Relay strips them when assembling a
//! request, so switching models mid-conversation is always safe.
//!
//! # Costs
//!
//! Prices are public list prices in USD per million tokens, captured on
//! 2026-11-14. [`Pricing::estimate`] is an estimate, not a bill; cached-token
//! accounting and long-context tiers are best effort.

#![forbid(unsafe_code)]

mod compaction;
mod content;
mod conversation;
mod error;
pub mod memory;
mod memory_change;
mod model;
pub mod pipe;
pub mod platform;
mod preset;
mod prompt;
mod settings;
mod system_prompt;
mod tool;
mod usage;
mod workspace;

pub use compaction::{
    Calibration, Compaction, CompactionHistory, DEFAULT_COMPACTION_TRIGGER_TOKENS,
    IMAGE_TOKEN_ESTIMATE, MAX_CALIBRATION, MAX_COMPACTION_TRIGGER_TOKENS,
    MIN_COMPACTION_TRIGGER_TOKENS, Measured, SAFETY_MARGIN_PERCENT, SUMMARY_PREFIX,
    TAIL_TARGET_PERCENT, clamp_trigger, drop_oldest, effective_trigger, entry_tokens,
    estimate_prompt_tokens, estimate_request_message_tokens, estimate_tools_tokens, hard_ceiling,
    history_for_request, is_summary_message, pack_entries, parse_trigger, plan_forced_tail_start,
    plan_tail_start, summary_body, summary_message, tail_target_tokens, transcript_entries,
    trigger_label, truncate_middle,
};
pub use content::{ChatMessage, ContentBlock, ImageAttachment, Role};
pub use conversation::ConversationSummary;
pub use error::{CoreError, Result};
pub use memory::{
    MAX_MEMORY_CHARS, Memory, MemoryKind, MemoryScope, MemorySource, PROMPT_MEMORY_BUDGET_CHARS,
};
pub use memory_change::{MemoryAction, MemoryRecord, MemoryUndo, UndoToken, memory_secret_reason};
pub use model::{
    DEFAULT_MODEL_SLUG, ModelSelection, ModelSpec, Provider, ReasoningKind, find_model, models,
};
pub use platform::{ShellFlavor, default_shell, shell_command, shell_flavor};
pub use preset::{PersonalityPreset, builtin_presets, find_builtin_preset};
pub use prompt::{
    RequestMessage, conversation_markdown, estimate_tokens, fit_history, request_history,
    title_from_prompt,
};
pub use settings::{
    AppSettings, Appearance, ColorPreset, DEFAULT_MAX_AGENT_ITERATIONS, MAX_AGENT_ITERATIONS,
    MIN_AGENT_ITERATIONS, ProviderKeys, ReasoningEffort,
};
pub use system_prompt::{FrontEnd, PromptContext, PromptTool, build_system_prompt};
pub use tool::{
    AgentMode, McpServerConfig, Tool, ToolApproval, ToolCall, ToolResult, ToolSpec,
    is_command_nondestructive, is_memory_tool, is_sensitive_path, memory_tool_specs,
    should_auto_approve, tool_specs,
};
pub use usage::{
    CostEstimate, LongContextPricing, Pricing, TokenRates, Usage, format_tokens,
    format_tokens_exact,
};
pub use workspace::{Workspace, canonicalize_lenient, is_within_root, touches_outside_root};

/// Crate version, useful for the About panel and diagnostics.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Relay's own license (SPDX id), from the workspace package metadata.
pub const LICENSE: &str = env!("CARGO_PKG_LICENSE");

/// The public project URL shown in the app.
pub const PROJECT_URL: &str = "https://github.com/Peter5235252/relay";
