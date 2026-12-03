//! Automatic and manual context compaction.
//!
//! Before every model call (including between the iterations of the agent
//! loop) [`ensure_room`] estimates the prompt. When it exceeds the trigger,
//! the older part of the request is summarized by the conversation's current
//! model and replaced by one labeled context message; the recent tail stays
//! verbatim. Compaction is client-side and provider-agnostic: it only needs a
//! [`TurnProvider`] to stream a tool-free summarization request.
//!
//! Nothing is deleted. A compaction is stored next to the conversation (see
//! `relay_store::Store::add_compaction`) and only changes what the *next*
//! request is built from; the full transcript stays in the message table.
//!
//! Failure never ends the user's turn on its own: when summarization fails
//! the oldest messages are dropped from the request down to the trigger and a
//! notice says so. A turn only fails when even the verbatim tail cannot fit
//! under the model's hard ceiling.

use relay_core::{
    AppSettings, Calibration, Compaction, CompactionHistory, Measured, ReasoningEffort,
    RequestMessage, Role, drop_oldest, effective_trigger, estimate_prompt_tokens, estimate_tokens,
    estimate_tools_tokens, is_summary_message, pack_entries, plan_forced_tail_start,
    plan_tail_start, summary_message, tail_target_tokens, transcript_entries, truncate_middle,
};
use relay_providers::{ChatRequest, ProviderError, StreamEvent};
use relay_store::Store;
use smol::channel::{Sender, unbounded};
use tokio_util::sync::CancellationToken;

use crate::streaming::TurnProvider;

/// System prompt of the summarization request.
pub const SUMMARIZER_SYSTEM: &str = "\
You compact long conversations for an AI assistant so it can keep working after the older \
messages are removed from its context. Write a faithful, dense summary of the transcript you \
are given. Do not answer or continue the conversation, do not add advice, and do not invent \
anything.

Use this structure, omit sections that would be empty, and keep bullets short:

## User goals
What the user is trying to achieve, in order of importance.

## Decisions and preferences
Choices made, constraints, and preferences the user stated (quote explicit instructions).

## Files and paths
Each file or directory touched: path, what was done to it, and its current state.

## Commands and outcomes
Commands or tool calls that matter and what they showed (including important errors).

## Open tasks and next steps
What is unfinished and what should happen next.

## Key facts and identifiers
Names, versions, URLs, numbers, ids, and other details that may be needed again.

Preserve exact paths, identifiers, commands, numbers, and error text. If the transcript starts \
with a [previous summary], carry forward everything in it that is still relevant; drop a fact \
only when later messages replaced it. Write in the language of the conversation. Output only the \
summary.";

/// System prompt used to merge partial summaries of one long conversation.
pub const MERGE_SYSTEM: &str = "\
You merge partial summaries of consecutive parts of one conversation, given in order, into a \
single summary. Keep the structure (User goals, Decisions and preferences, Files and paths, \
Commands and outcomes, Open tasks and next steps, Key facts and identifiers), remove duplicates, \
let later parts override earlier ones where they conflict, and preserve exact paths, \
identifiers, commands, numbers, and error text. Do not add anything that is not in the partial \
summaries. Output only the merged summary.";

/// Largest transcript chunk sent to one summarization call, in tokens.
const MAX_CHUNK_TOKENS: u64 = 150_000;
/// Smallest chunk worth sending; below this the window is too small to
/// summarize in.
const MIN_CHUNK_TOKENS: u64 = 256;
/// Most merge rounds before the partial summaries are force-joined.
const MAX_MERGE_ROUNDS: usize = 6;

/// What the compactor needs besides the request.
#[derive(Debug, Clone, Default)]
pub struct CompactionOptions {
    /// The user's early-compaction trigger; `None` compacts only at the
    /// model's hard ceiling.
    pub trigger: Option<u32>,
    /// For each initial request message, the id of the stored message it
    /// came from. Used to record where a summary ends.
    pub ids: Vec<Option<String>>,
    /// A provider-measured prompt size for the initial request, when known.
    pub measured: Option<Measured>,
    /// Where to store compactions: a store and a conversation id. `None` for
    /// unsaved sessions and sub-agents (they still compact in memory).
    pub store: Option<(Store, String)>,
}

impl CompactionOptions {
    /// Options carrying the user's trigger.
    pub fn from_settings(settings: &AppSettings) -> Self {
        Self {
            trigger: settings.compaction_trigger_tokens,
            ..Self::default()
        }
    }

    /// Use the bookkeeping of a stored-history request build.
    pub fn with_history(mut self, history: &CompactionHistory) -> Self {
        self.ids.clone_from(&history.ids);
        self.measured = history.measured;
        self
    }

    /// Store compactions of `conversation_id` in `store`.
    pub fn with_store(mut self, store: Option<Store>, conversation_id: Option<String>) -> Self {
        self.store = store.zip(conversation_id);
        self
    }

    /// Override the trigger (`None` is off).
    pub fn with_trigger(mut self, trigger: Option<u32>) -> Self {
        self.trigger = trigger;
        self
    }

    /// The same trigger without any conversation bookkeeping: what a
    /// sub-agent starts from.
    pub fn trigger_only(&self) -> Self {
        Self {
            trigger: self.trigger,
            ..Self::default()
        }
    }
}

/// Mutable bookkeeping that follows `request.messages` through the loop.
#[derive(Debug, Clone, Default)]
pub struct CompactionState {
    /// Stored-message ids parallel to the request messages; shorter than the
    /// messages once the loop has appended turns (those are not stored yet).
    pub ids: Vec<Option<String>>,
    /// The last provider-measured prompt size and how much it covers.
    pub measured: Option<Measured>,
}

impl CompactionState {
    /// Start from the options' initial bookkeeping.
    pub fn from_options(options: &CompactionOptions) -> Self {
        Self {
            ids: options.ids.clone(),
            measured: options.measured,
        }
    }
}

/// What a compaction produced.
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionResult {
    /// Id of the compaction (the stored row's id when persisted).
    pub id: String,
    /// Estimated prompt tokens before.
    pub before_tokens: u64,
    /// Estimated prompt tokens after.
    pub after_tokens: u64,
    /// Request messages replaced by the summary.
    pub summarized_messages: u32,
    /// Whether the trigger fired on its own.
    pub automatic: bool,
    /// The summary text.
    pub summary: String,
    /// The last stored message the summary covers.
    pub covers_through_message_id: Option<String>,
    /// Relay slug of the model that wrote the summary.
    pub model: String,
    /// Why the compaction could not be stored, when it could not.
    pub persist_error: Option<String>,
}

impl CompactionResult {
    /// The stream event announcing this compaction.
    pub fn to_event(&self) -> StreamEvent {
        StreamEvent::Compacted {
            id: self.id.clone(),
            before_tokens: self.before_tokens,
            after_tokens: self.after_tokens,
            summarized_messages: self.summarized_messages,
            automatic: self.automatic,
            summary: self.summary.clone(),
            covers_through_message_id: self.covers_through_message_id.clone(),
        }
    }

    /// The record to store or keep in memory, when the summary covers a
    /// stored message.
    pub fn to_record(&self, conversation_id: &str) -> Option<Compaction> {
        let covers = self.covers_through_message_id.clone()?;
        Some(Compaction {
            id: self.id.clone(),
            conversation_id: conversation_id.to_owned(),
            summary: self.summary.clone(),
            covers_through_message_id: covers,
            model: self.model.clone(),
            tokens_before: self.before_tokens,
            tokens_after: self.after_tokens,
            summarized_messages: self.summarized_messages,
            automatic: self.automatic,
            created_at: chrono::Utc::now(),
        })
    }
}

/// Why compaction stopped a turn or a manual request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// The user cancelled while it ran.
    Cancelled,
    /// A message for the user.
    Error(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Auto,
    Manual,
}

enum Outcome {
    /// Under the trigger, or nothing older than the tail.
    Nothing,
    Compacted(CompactionResult),
    /// Summarization failed; this many messages were dropped instead.
    Dropped {
        dropped: usize,
        reason: String,
    },
}

/// The hard ceiling and the effective trigger for `request`.
pub fn limits(request: &ChatRequest, options: &CompactionOptions) -> (u32, u32) {
    let ceiling = request
        .model
        .input_ceiling(request.model.context_window, request.output_limit());
    (ceiling, effective_trigger(options.trigger, ceiling))
}

/// Estimated prompt tokens of `request` right now.
pub fn estimate_request(request: &ChatRequest, measured: Option<Measured>) -> u64 {
    estimate_prompt_tokens(
        request.system_prompt(),
        &request.tools,
        &request.messages,
        measured,
    )
}

fn fixed_tokens(request: &ChatRequest) -> u64 {
    u64::from(request.system_prompt().map_or(0, estimate_tokens))
        + estimate_tools_tokens(&request.tools)
}

/// Tokens reserved for a summary: an eighth of the ceiling, between 512 and
/// 8,192, and never more than the model can write.
fn summary_cap(ceiling: u32, request: &ChatRequest) -> u32 {
    (ceiling / 8)
        .clamp(512, 8_192)
        .min(request.model.max_output.max(1))
}

/// Make sure `request` fits before the next model call.
///
/// Compacts when the estimate exceeds the trigger (see the module docs),
/// emitting [`StreamEvent::Compacted`] or a notice on `events`. Returns an
/// error only when the request cannot be made to fit under the ceiling.
pub async fn ensure_room<P: TurnProvider>(
    provider: &P,
    request: &mut ChatRequest,
    state: &mut CompactionState,
    options: &CompactionOptions,
    events: &Sender<StreamEvent>,
    cancel: &CancellationToken,
) -> Result<(), Failure> {
    match run(provider, request, state, options, cancel, Mode::Auto).await? {
        Outcome::Nothing => {}
        Outcome::Compacted(result) => {
            if let Some(error) = &result.persist_error {
                let _ = events
                    .send(StreamEvent::Notice(format!(
                        "Compacted the context, but could not save the summary ({error}). It \
                         applies to this turn only."
                    )))
                    .await;
            }
            let _ = events.send(result.to_event()).await;
        }
        Outcome::Dropped { dropped, reason } => {
            let _ = events
                .send(StreamEvent::Notice(format!(
                    "Context compaction failed ({reason}), so the {dropped} oldest message(s) \
                     were dropped from this request instead. The full conversation is still \
                     saved."
                )))
                .await;
        }
    }
    Ok(())
}

/// Compact `request` now, whatever the trigger says, as long as something is
/// older than the verbatim tail. Returns `None` when there is nothing to
/// compact. Unlike the automatic path this never falls back to dropping
/// messages: a failed summary is an error.
pub async fn compact_now<P: TurnProvider>(
    provider: &P,
    request: &mut ChatRequest,
    state: &mut CompactionState,
    options: &CompactionOptions,
    cancel: &CancellationToken,
) -> Result<Option<CompactionResult>, Failure> {
    match run(provider, request, state, options, cancel, Mode::Manual).await? {
        Outcome::Compacted(result) => Ok(Some(result)),
        Outcome::Nothing | Outcome::Dropped { .. } => Ok(None),
    }
}

async fn run<P: TurnProvider>(
    provider: &P,
    request: &mut ChatRequest,
    state: &mut CompactionState,
    options: &CompactionOptions,
    cancel: &CancellationToken,
    mode: Mode,
) -> Result<Outcome, Failure> {
    let (ceiling, trigger) = limits(request, options);
    // How much denser than chars/4 the provider counted this conversation;
    // applied to every per-message estimate of this pass.
    let cal = Calibration::from_measured(
        request.system_prompt(),
        &request.tools,
        &request.messages,
        state.measured,
    );
    let estimate = match state
        .measured
        .filter(|m| m.covers <= request.messages.len())
    {
        Some(measured) => {
            measured.tokens
                + request.messages[measured.covers..]
                    .iter()
                    .map(|m| cal.message(m))
                    .sum::<u64>()
        }
        None => estimate_request(request, None),
    };
    if mode == Mode::Auto && estimate <= u64::from(trigger) {
        return Ok(Outcome::Nothing);
    }
    let fixed = cal.apply(fixed_tokens(request));
    let cap = summary_cap(ceiling, request);
    let budget_after = u64::from(ceiling).saturating_sub(fixed + u64::from(cap));
    let tail_target = match mode {
        Mode::Auto => tail_target_tokens(trigger),
        // A manual request must do something even for a short conversation.
        Mode::Manual => tail_target_tokens(trigger).min(estimate / 4),
    };
    let tail_tokens = |start: usize| -> u64 {
        request.messages[start..]
            .iter()
            .map(|m| cal.message(m))
            .sum()
    };
    let mut start = plan_tail_start(&request.messages, tail_target, cal);
    if start.is_none() && estimate > u64::from(trigger) {
        // Over the trigger yet the planner sees nothing to split off: fall
        // back to the smallest valid tail.
        start = smallest_tail_start(&request.messages, estimate, cal);
    }
    let too_big = match start {
        Some(start) => tail_tokens(start) > budget_after,
        None => estimate > u64::from(ceiling),
    };
    if too_big {
        // Even the in-progress turn does not fit: summarize into it.
        start = plan_forced_tail_start(&request.messages, budget_after, cal);
        if start.is_none() {
            return Err(Failure::Error(too_large(request, estimate, ceiling)));
        }
    }
    let Some(start) = start else {
        return Ok(Outcome::Nothing);
    };

    let prefix = request.messages[..start].to_vec();
    let summarized = prefix.iter().filter(|m| !is_summary_message(m)).count() as u32;
    let failure = match summarize(provider, request, &prefix, cap, ceiling, cal, cancel).await {
        Ok(summary) => {
            let mut messages = vec![summary_message(&summary)];
            messages.extend_from_slice(&request.messages[start..]);
            let after = cal.apply(estimate_prompt_tokens(
                request.system_prompt(),
                &request.tools,
                &messages,
                None,
            ));
            if after > u64::from(ceiling) {
                "the summary and the recent messages still do not fit".to_owned()
            } else if mode == Mode::Auto && after >= estimate {
                "the summary was not smaller than the messages it replaced".to_owned()
            } else {
                return Ok(Outcome::Compacted(commit(
                    request, state, options, mode, start, summarized, summary, messages, estimate,
                    after,
                )));
            }
        }
        Err(Failure::Cancelled) => return Err(Failure::Cancelled),
        Err(Failure::Error(error)) => error,
    };

    if mode == Mode::Manual {
        return Err(Failure::Error(format!(
            "could not compact the context: {failure}"
        )));
    }
    // Fallback: drop the oldest messages down to the trigger, keep the tail.
    let had_summary = request.messages.first().is_some_and(is_summary_message);
    let (messages, dropped) = drop_oldest(&request.messages, start, fixed, u64::from(trigger), cal);
    let after = cal.apply(estimate_prompt_tokens(
        request.system_prompt(),
        &request.tools,
        &messages,
        None,
    ));
    if after > u64::from(ceiling) {
        return Err(Failure::Error(too_large(request, after, ceiling)));
    }
    if dropped == 0 && messages.len() == request.messages.len() {
        // Nothing could be dropped and it fits: carry on unchanged.
        return Ok(Outcome::Nothing);
    }
    let old_len = request.messages.len();
    let first = usize::from(had_summary) + dropped;
    let mut ids = Vec::with_capacity(messages.len());
    if had_summary {
        ids.push(None);
    }
    if dropped > 0 {
        ids.push(None);
    }
    ids.extend((first..old_len).map(|i| state.ids.get(i).cloned().flatten()));
    state.ids = ids;
    state.measured = None;
    request.messages = messages;
    request.previous_interaction_id = None;
    Ok(Outcome::Dropped {
        dropped,
        reason: failure,
    })
}

/// The smallest valid tail when the regular plan finds nothing to split off:
/// the last user message onward, or, when that is already the first message,
/// a split inside the in-progress turn that keeps roughly the newer half.
fn smallest_tail_start(
    messages: &[RequestMessage],
    estimate: u64,
    cal: Calibration,
) -> Option<usize> {
    let first_real = usize::from(messages.first().is_some_and(is_summary_message));
    let last_user = messages
        .iter()
        .rposition(|m| m.role == Role::User && !is_summary_message(m));
    match last_user {
        Some(index) if index > first_real => Some(index),
        _ => plan_forced_tail_start(messages, estimate / 2, cal),
    }
}

#[allow(clippy::too_many_arguments)]
fn commit(
    request: &mut ChatRequest,
    state: &mut CompactionState,
    options: &CompactionOptions,
    mode: Mode,
    start: usize,
    summarized: u32,
    summary: String,
    messages: Vec<RequestMessage>,
    before: u64,
    after: u64,
) -> CompactionResult {
    let covers = state.ids.iter().take(start).rev().find_map(|id| id.clone());
    let old_len = request.messages.len();
    let mut result = CompactionResult {
        id: uuid::Uuid::new_v4().to_string(),
        before_tokens: before,
        after_tokens: after,
        summarized_messages: summarized,
        automatic: mode == Mode::Auto,
        summary,
        covers_through_message_id: covers,
        model: request.model.slug.clone(),
        persist_error: None,
    };
    if let Some((store, conversation_id)) = &options.store
        && let Some(record) = result.to_record(conversation_id)
        && let Err(error) = store.add_compaction(&record)
    {
        result.persist_error = Some(error.to_string());
    }
    let mut ids = vec![None];
    ids.extend((start..old_len).map(|i| state.ids.get(i).cloned().flatten()));
    state.ids = ids;
    state.measured = None;
    request.messages = messages;
    // Gemini continues a server-side interaction that still holds the old
    // transcript; the next call must send the compacted messages instead.
    request.previous_interaction_id = None;
    result
}

fn too_large(request: &ChatRequest, estimate: u64, ceiling: u32) -> String {
    format!(
        "This request is too large for {}: after compacting, the most recent messages alone are \
         about {} tokens and the usable limit is {}. Shorten the last message or its \
         attachments, or switch to a model with a larger context window.",
        request.model.name,
        relay_core::format_tokens_exact(estimate),
        relay_core::format_tokens_exact(u64::from(ceiling)),
    )
}

// MARK: Summarization

/// Summarize `prefix` with the request's own model. Long prefixes are split
/// into chunks that each fit one call and the partial summaries are merged
/// level by level.
async fn summarize<P: TurnProvider>(
    provider: &P,
    template: &ChatRequest,
    prefix: &[RequestMessage],
    cap: u32,
    ceiling: u32,
    cal: Calibration,
    cancel: &CancellationToken,
) -> Result<String, Failure> {
    let overhead = u64::from(estimate_tokens(SUMMARIZER_SYSTEM)) + 600;
    let chunk_budget = u64::from(ceiling)
        .saturating_sub(u64::from(cap) + overhead)
        .min(MAX_CHUNK_TOKENS);
    // Dense text packs fewer characters into the same token budget.
    let chunk_budget = (chunk_budget as f64 / cal.factor()) as u64;
    if chunk_budget < MIN_CHUNK_TOKENS {
        return Err(Failure::Error(
            "the model's context window is too small to summarize in".to_owned(),
        ));
    }
    let entries = transcript_entries(prefix);
    let chunks = pack_entries(&entries, chunk_budget);
    if chunks.is_empty() {
        return Err(Failure::Error("there is nothing to summarize".to_owned()));
    }
    let mut parts = Vec::with_capacity(chunks.len());
    for (index, chunk) in chunks.iter().enumerate() {
        let position = if chunks.len() > 1 {
            format!(" (part {} of {})", index + 1, chunks.len())
        } else {
            String::new()
        };
        let prompt = format!(
            "Summarize this part of the conversation{position}.\n\n<transcript>\n{chunk}\n</transcript>"
        );
        parts.push(call(provider, template, SUMMARIZER_SYSTEM, prompt, cap, cancel).await?);
    }
    let mut rounds = 0;
    while parts.len() > 1 {
        rounds += 1;
        let total = parts.len();
        let entries: Vec<String> = parts
            .iter()
            .enumerate()
            .map(|(i, part)| format!("[partial summary {} of {total}]\n{part}", i + 1))
            .collect();
        let mut groups = pack_entries(&entries, chunk_budget);
        if groups.len() >= total || rounds > MAX_MERGE_ROUNDS {
            // No progress (summaries as big as the budget): join and trim.
            let max_chars = (chunk_budget as usize).saturating_mul(4).saturating_sub(64);
            groups = vec![truncate_middle(&entries.join("\n\n"), max_chars)];
        }
        let mut merged = Vec::with_capacity(groups.len());
        for group in &groups {
            let prompt = format!(
                "Merge these partial summaries.\n\n<partial_summaries>\n{group}\n</partial_summaries>"
            );
            merged.push(call(provider, template, MERGE_SYSTEM, prompt, cap, cancel).await?);
        }
        parts = merged;
    }
    Ok(parts.remove(0))
}

/// One tool-free, reasoning-free completion with the template's model.
async fn call<P: TurnProvider>(
    provider: &P,
    template: &ChatRequest,
    system: &str,
    prompt: String,
    cap: u32,
    cancel: &CancellationToken,
) -> Result<String, Failure> {
    let mut request = ChatRequest::new(
        template.model.clone(),
        vec![RequestMessage {
            role: Role::User,
            text: prompt,
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }],
    )
    .with_system_prompt(Some(system.to_owned()))
    .with_reasoning(ReasoningEffort::Off)
    .with_temperature(0.2)
    .with_max_output_tokens(cap);
    request.api_key.clone_from(&template.api_key);
    request.endpoint.clone_from(&template.endpoint);

    let (tx, rx) = unbounded::<StreamEvent>();
    let result = provider.stream_turn(&mut request, &tx, cancel).await;
    drop(tx);
    match result {
        Ok(_) => {}
        Err(ProviderError::Cancelled) => return Err(Failure::Cancelled),
        Err(error) => return Err(Failure::Error(error.to_string())),
    }
    if cancel.is_cancelled() {
        return Err(Failure::Cancelled);
    }
    let mut text = String::new();
    while let Ok(event) = rx.try_recv() {
        if let StreamEvent::Text(chunk) = event {
            text.push_str(&chunk);
        }
    }
    let text = text.trim();
    if text.is_empty() {
        return Err(Failure::Error(
            "the model returned an empty summary".to_owned(),
        ));
    }
    Ok(text.to_owned())
}

/// Compact a stored conversation on request (`/compact`, the desktop's
/// "Compact context", the daemon's `chat.compact`), with the conversation's
/// current model.
///
/// `previous` is the conversation's latest compaction, so repeated manual
/// compactions roll forward. `store` records the result. Returns `Ok(None)`
/// when nothing is older than the verbatim tail.
#[allow(clippy::too_many_arguments)]
pub async fn compact_conversation(
    settings: &AppSettings,
    model: &relay_core::ModelSelection,
    messages: &[relay_core::ChatMessage],
    previous: Option<&Compaction>,
    store: Option<(Store, String)>,
    workspace: Option<&relay_core::Workspace>,
    front_end: relay_core::FrontEnd,
    cancel: &CancellationToken,
) -> Result<Option<CompactionResult>, String> {
    let provider = relay_providers::ProviderClient::new().map_err(|error| error.to_string())?;
    let prepared = crate::agent::prepare_request_compacting(
        settings,
        model,
        messages,
        previous,
        &[],
        &[],
        workspace,
        front_end,
        false,
    );
    let mut request = prepared.request;
    let mut options = prepared.compaction;
    options.store = store;
    let mut state = CompactionState::from_options(&options);
    match compact_now(&provider, &mut request, &mut state, &options, cancel).await {
        Ok(result) => Ok(result),
        Err(Failure::Cancelled) => Err("cancelled".to_owned()),
        Err(Failure::Error(message)) => Err(message),
    }
}
