//! Interactive and one-shot chat.
//!
//! The transport, tool loop, approvals, and request assembly come from
//! `relay-engine`. This module only owns terminal presentation, slash
//! commands, and the conversation lifecycle. That keeps the CLI's behavior
//! identical to the desktop app instead of a parallel implementation.

use std::io::{IsTerminal as _, Read as _, Write};

use relay_core::{
    AgentMode, AppSettings, ChatMessage, ContentBlock, ConversationSummary, ModelSelection,
    Provider, ReasoningEffort, ReasoningKind, Role, ToolApproval, Usage, format_tokens_exact,
};
use relay_engine::turn::attachments::{self, MAX_ATTACHMENTS, PendingAttachments};
use relay_engine::turn::context::{context_usage, estimate_message_tokens, session_tokens};
use relay_engine::turn::{self, FinishedTurn, TurnAccumulator, TurnOutcome, TurnUpdate};
use relay_engine::{agent, bundled, keys, local, mcp, memory, search, streaming};

use crate::commands::{self, CliContext};
use crate::error::{CliError, ErrorKind, classify_stream_error};
use crate::output;
use crate::settings_state::Change;

/// How long to wait for the stream to wind down after a cancel.
const CANCEL_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// Spinner drawn on stderr, driven by the turn's event loop.
///
/// It owns no task: the loop redraws it on a timer tick, and `pause` writes
/// the clear sequence synchronously, so nothing can print between a pause and
/// the next line of output. Dropping it clears the line.
struct Spinner {
    enabled: bool,
    wanted: bool,
    drawn: bool,
    frame: usize,
    label: String,
}

impl Spinner {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            wanted: false,
            drawn: false,
            frame: 0,
            label: String::new(),
        }
    }

    fn wanted(&self) -> bool {
        self.wanted
    }

    fn show(&mut self, label: &str) {
        if !self.enabled {
            return;
        }
        self.label = label.to_owned();
        self.wanted = true;
        self.draw();
    }

    fn draw(&mut self) {
        if !self.wanted {
            return;
        }
        const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
        eprint!(
            "\r\x1b[2K{} {}",
            FRAMES[self.frame % FRAMES.len()],
            output::err::dim(&self.label)
        );
        let _ = std::io::stderr().flush();
        self.frame += 1;
        self.drawn = true;
    }

    fn pause(&mut self) {
        self.wanted = false;
        if self.drawn {
            eprint!("\r\x1b[2K");
            let _ = std::io::stderr().flush();
            self.drawn = false;
        }
    }
}

impl Drop for Spinner {
    fn drop(&mut self) {
        self.pause();
    }
}

/// Incremental presentation of a turn: answer text to stdout as lines
/// complete, reasoning (when enabled) dimmed to stderr. Switching between
/// the two or printing chrome first terminates any partial line.
struct Live {
    silent: bool,
    show_thinking: bool,
    markdown: output::MarkdownStream,
    thinking_line: String,
    thinking_open: bool,
    wrote_text: bool,
    /// A tool call came after some answer text: put a blank line before the
    /// next text so the parts read as separate paragraphs (matching the
    /// stored text, which joins them with a blank line).
    gap_before_text: bool,
}

impl Live {
    fn new(silent: bool, show_thinking: bool) -> Self {
        Self {
            silent,
            show_thinking,
            markdown: output::MarkdownStream::new(),
            thinking_line: String::new(),
            thinking_open: false,
            wrote_text: false,
            gap_before_text: false,
        }
    }

    fn emit(&mut self, rendered: &str) {
        if !rendered.is_empty() {
            print!("{rendered}");
            let _ = std::io::stdout().flush();
        }
    }

    fn text(&mut self, chunk: &str) {
        if self.silent {
            return;
        }
        self.end_thinking();
        if !chunk.trim().is_empty() {
            if self.gap_before_text {
                self.emit("\n");
                self.gap_before_text = false;
            }
            self.wrote_text = true;
        }
        let rendered = self.markdown.push(chunk);
        self.emit(&rendered);
    }

    fn thinking(&mut self, chunk: &str) {
        if self.silent || !self.show_thinking {
            return;
        }
        let rendered = self.markdown.flush_line();
        self.emit(&rendered);
        if !self.thinking_open {
            eprintln!("{}", output::err::dim("  reasoning"));
            self.thinking_open = true;
        }
        self.thinking_line.push_str(chunk);
        while let Some(newline) = self.thinking_line.find('\n') {
            let rest = self.thinking_line.split_off(newline + 1);
            let line = std::mem::replace(&mut self.thinking_line, rest);
            eprintln!("  {}", output::err::dim(line.trim_end()));
        }
    }

    fn end_thinking(&mut self) {
        if !self.thinking_open {
            return;
        }
        if !self.thinking_line.trim().is_empty() {
            eprintln!("  {}", output::err::dim(self.thinking_line.trim_end()));
        }
        self.thinking_line.clear();
        eprintln!();
        self.thinking_open = false;
    }

    /// Terminate any partial output line before chrome is printed.
    fn break_line(&mut self) {
        if self.silent {
            return;
        }
        self.end_thinking();
        let rendered = self.markdown.flush_line();
        self.emit(&rendered);
    }

    /// A tool call starts: end the current line, and remember to separate any
    /// text that follows from the text already written.
    fn tool_boundary(&mut self) {
        self.break_line();
        if self.wrote_text {
            self.gap_before_text = true;
        }
    }

    fn finish(&mut self) {
        self.end_thinking();
        let rendered = self.markdown.finish();
        self.emit(&rendered);
        if self.wrote_text {
            println!();
        }
    }
}

/// Options accepted by `chat`, `ask`, and bare prompts.
#[derive(Debug, Clone, Default)]
pub struct ChatOptions {
    /// Model slug override.
    pub model: Option<String>,
    /// Conversation id/prefix, or `last`.
    pub session: Option<String>,
    /// Start a blank conversation even when history exists.
    pub new: bool,
    /// Reasoning effort override.
    pub reasoning: Option<ReasoningEffort>,
    /// Sampling temperature override.
    pub temperature: Option<f64>,
    /// Output cap override. Zero uses the model default.
    pub max_output_tokens: Option<u32>,
    /// Compaction trigger override (`--compact-at`): `Some(None)` is off.
    pub compact_at: Option<Option<u32>>,
    /// Personality preset override.
    pub preset: Option<String>,
    /// Custom instructions override.
    pub instructions: Option<String>,
    /// Deprecated `--mode chat|work` value (one-release shim): `chat` acts as
    /// `--plan` for this run, `work` does nothing.
    pub deprecated_mode: Option<String>,
    /// Plan/Build override.
    pub agent_mode: Option<AgentMode>,
    /// Tool approval policy override.
    pub approval: Option<ToolApproval>,
    /// Workspace root override (`--workspace`); this run only, never saved.
    pub workspace: Option<std::path::PathBuf>,
    /// Confirm downloads non-interactively.
    pub yes: bool,
    /// Never use the line editor (plain input), like `RELAY_NO_EDITOR=1`.
    pub no_editor: bool,
    /// Keep the screen when the chat opens, like `RELAY_NO_CLEAR=1`.
    pub no_clear: bool,
    /// Emit a JSON result instead of the rendered answer.
    pub json: bool,
    /// Reasoning display override.
    pub show_thinking: Option<bool>,
    /// Also store the generation options above as the new defaults. Without
    /// it they apply to this run only.
    pub save: bool,
    /// One-shot only: do not store the conversation or its messages.
    pub no_save: bool,
    /// Image files to attach to the first prompt.
    pub images: Vec<std::path::PathBuf>,
    /// Arbitrary files to attach to the first prompt.
    pub files: Vec<std::path::PathBuf>,
}

/// The result of one assistant turn.
pub struct TurnReport {
    /// Visible answer text.
    pub text: String,
    /// Reasoning summary text, even when not displayed.
    pub thinking: String,
    /// Reported usage.
    pub usage: Option<Usage>,
    /// Estimated list-price cost.
    pub cost: Option<f64>,
    /// Provider or transport error.
    pub error: Option<String>,
    /// Whether the user stopped the response.
    pub cancelled: bool,
}

struct ChatSession {
    conversation_id: Option<String>,
    title: String,
    model_slug: String,
    messages: Vec<ChatMessage>,
    yes: bool,
    show_thinking: bool,
    /// Files waiting to go on the next message.
    pending_attachments: PendingAttachments,
    /// `--no-save`: nothing about this conversation reaches the store.
    ephemeral: bool,
    /// The latest compaction made in this process. Saved conversations read
    /// it back from the store; an ephemeral session keeps it here so it still
    /// compacts in memory.
    compaction: Option<relay_core::Compaction>,
}

enum Flow {
    Continue,
    Quit,
}

/// Environment variable that keeps the screen when the chat opens.
const NO_CLEAR_ENV: &str = "RELAY_NO_CLEAR";

/// Whether opening the interactive chat should clear the terminal first.
/// Only a real terminal on both ends is cleared, so pipes and scripts are
/// untouched; `--no-clear`, `RELAY_NO_CLEAR` and the `clear_on_start` setting
/// opt out.
fn should_clear_on_start(
    stdout_tty: bool,
    stdin_tty: bool,
    no_clear_flag: bool,
    no_clear_env: Option<&str>,
    setting: bool,
) -> bool {
    stdout_tty
        && stdin_tty
        && !no_clear_flag
        && !crate::input::env_opts_out(no_clear_env)
        && setting
}

/// Run the interactive REPL.
pub async fn run_chat(ctx: &mut CliContext, options: ChatOptions) -> Result<(), CliError> {
    if options.no_save {
        return Err(CliError::usage(NO_SAVE_REPL));
    }
    let show_thinking = apply_options(ctx, &options)?;
    let mut session = open_session(ctx, &options, false)?;
    session.show_thinking = show_thinking;
    session.yes = options.yes;
    if should_clear_on_start(
        std::io::stdout().is_terminal(),
        std::io::stdin().is_terminal(),
        options.no_clear,
        std::env::var(NO_CLEAR_ENV).ok().as_deref(),
        ctx.settings().clear_on_start,
    ) {
        // Windows VT processing is enabled at startup in `main`.
        output::clear_screen();
    }
    print_banner(&session, ctx.workspace.as_ref());
    if !session.messages.is_empty() {
        let start = session.messages.len().saturating_sub(10);
        print!(
            "{}",
            render_messages_from(&session.messages, start, show_thinking, ctx.settings())
        );
        if start > 0 {
            println!("({start} earlier messages hidden; use /show all to see them)");
        }
        println!();
    }
    spawn_auto_summary(ctx);

    // Restores the terminal on every way out of the REPL (return, `?`, unwind).
    let _terminal = crate::input::TerminalGuard;
    let editor =
        crate::input::configure_editor(history_seed(ctx), completion_data(ctx), options.no_editor);

    loop {
        if editor {
            // Anything the last command or turn did (new/renamed/opened
            // conversations, presets, ...) shows up in the next completion.
            crate::input::update_completion(completion_data(ctx));
        }
        let prompt = match read_input("You ❯ ").await? {
            Prompt::Line(prompt) => prompt,
            Prompt::Eof => break,
            Prompt::Interrupted => {
                // Conventional exit status for termination by SIGINT.
                ctx.exit_code = 130;
                break;
            }
        };
        let prompt = prompt.trim();
        if prompt.is_empty() {
            continue;
        }
        if prompt.starts_with('/') {
            match run_slash(ctx, &mut session, prompt).await {
                Ok(Flow::Continue) => {}
                Ok(Flow::Quit) => break,
                Err(error) => eprintln!("error: {error}"),
            }
            continue;
        }

        match send_prompt(ctx, &mut session, prompt, false).await {
            Ok(report) => {
                if let Some(error) = report.error {
                    eprintln!("{}", output::err::red(&format!("error: {error}")));
                }
            }
            Err(error) => eprintln!("error: {error}"),
        }
    }
    Ok(())
}

/// Run one prompt and exit. With `--json`, stdout contains only one JSON object.
pub async fn run_prompt(
    ctx: &mut CliContext,
    options: ChatOptions,
    prompt: String,
) -> Result<(), CliError> {
    let json = options.json;
    match run_prompt_inner(ctx, &options, prompt).await {
        Ok(()) => Ok(()),
        Err(PromptFailure::Reported(error)) => Err(error),
        Err(PromptFailure::Preflight(error)) => {
            // Nothing was printed yet: scripts still get one JSON object.
            if json {
                output::json(&json_error(&error.message, &options))?;
            }
            Err(error)
        }
    }
}

/// Why `--no-save` cannot be used in the interactive client.
pub const NO_SAVE_REPL: &str = "--no-save only applies to one-shot prompts (`relay-cli --no-save \"…\"`, `ask`, `-p`, or piped stdin); the interactive chat always keeps its history.";

/// Check option combinations that cannot work. Pure, so `args` and `chat`
/// share it. `interactive` is true when no prompt was given on a terminal.
pub fn check_options(options: &ChatOptions, interactive: bool) -> Result<(), String> {
    let attached = options.images.len() + options.files.len();
    if attached > MAX_ATTACHMENTS {
        return Err(format!(
            "too many attachments: {attached} given (--image and --file together allow at most \
             {MAX_ATTACHMENTS})"
        ));
    }
    if options.no_save {
        if options.session.is_some() {
            return Err(
                "--no-save cannot be combined with --session: an ephemeral run has no stored \
                 conversation to resume"
                    .to_owned(),
            );
        }
        if options.save {
            return Err(
                "--no-save and --save cannot be combined (--save stores your options as the \
                 new defaults)"
                    .to_owned(),
            );
        }
        if interactive {
            return Err(NO_SAVE_REPL.to_owned());
        }
    }
    Ok(())
}

/// Why a one-shot failed, and whether `--json` output already carries it.
enum PromptFailure {
    /// Failed before or outside the turn; no JSON result was written.
    Preflight(CliError),
    /// The turn ran and its JSON result (with `error` set) was written.
    Reported(CliError),
}

impl From<String> for PromptFailure {
    fn from(error: String) -> Self {
        Self::Preflight(error.into())
    }
}

impl From<CliError> for PromptFailure {
    fn from(error: CliError) -> Self {
        Self::Preflight(error)
    }
}

/// The `--json` object for a one-shot that failed before producing a result:
/// the same keys as a normal result, with `error` set and nothing else known.
pub fn json_error(message: &str, options: &ChatOptions) -> serde_json::Value {
    serde_json::json!({
        "conversation_id": null,
        "title": null,
        "model": options.model,
        "context_window": null,
        "generation": null,
        "text": "",
        "thinking": null,
        "usage": null,
        "cost_usd": null,
        "error": message,
        "cancelled": false,
    })
}

async fn run_prompt_inner(
    ctx: &mut CliContext,
    options: &ChatOptions,
    prompt: String,
) -> Result<(), PromptFailure> {
    let show_thinking = apply_options(ctx, options)?;
    let prompt = if prompt.trim().is_empty() {
        if std::io::stdin().is_terminal() {
            return Err(
                CliError::usage("No prompt given. Try `relay-cli \"your question\"`.").into(),
            );
        }
        let mut input = String::new();
        std::io::stdin()
            .read_to_string(&mut input)
            .map_err(|error| error.to_string())?;
        input
    } else {
        prompt
    };
    if prompt.trim().is_empty() {
        return Err(CliError::usage("The prompt is empty.").into());
    }

    let mut session = open_session(ctx, options, true)?;
    session.show_thinking = show_thinking;
    session.yes = options.yes;
    let report = send_prompt(ctx, &mut session, prompt.trim(), options.json).await?;
    let outcome = one_shot_outcome(&report);
    if options.json {
        let usage = report.usage.map(|usage| {
            serde_json::json!({
                "input_tokens": usage.input_tokens,
                "output_tokens": usage.output_tokens,
                "cached_input_tokens": usage.cached_input_tokens,
                "reasoning_tokens": usage.reasoning_tokens,
            })
        });
        let model = agent::resolve_model(&session.model_slug);
        output::json(&serde_json::json!({
            "conversation_id": session.conversation_id,
            "title": if session.ephemeral { None } else { Some(session.title.clone()) },
            "model": session.model_slug,
            "context_window": agent::context_window(ctx.settings(), &model),
            "generation": {
                "temperature": ctx.settings().temperature,
                "max_output_tokens": ctx.settings().max_output_tokens,
                "reasoning": agent::effective_reasoning(ctx.settings(), &model),
                "reasoning_supported": model.reasoning != ReasoningKind::None,
                "preset": ctx.settings().active_preset_id,
                "custom_instructions": ctx.settings().custom_instructions,
            },
            "text": report.text,
            "thinking": if show_thinking { Some(report.thinking.clone()) } else { None },
            "usage": usage,
            "cost_usd": report.cost,
            "error": report.error,
            "cancelled": report.cancelled,
        }))?;
    }
    match outcome {
        Some(error) => Err(PromptFailure::Reported(error)),
        None => Ok(()),
    }
}

/// How a finished one-shot turn maps to a failure, if any.
///
/// A turn the user stopped with Ctrl-C ends with exit code 130 (its JSON
/// result still says `cancelled: true`); a provider error is classified from
/// the engine's message. A denied tool call is not a failure.
fn one_shot_outcome(report: &TurnReport) -> Option<CliError> {
    if report.cancelled {
        return Some(CliError::cancelled_turn());
    }
    report.error.as_ref().map(|error| {
        let kind = match classify_stream_error(error) {
            // A stream can only report "cancelled" when the user cancelled it.
            ErrorKind::Cancelled => ErrorKind::Other,
            kind => kind,
        };
        CliError::new(kind, error.clone())
    })
}

/// The settings this run's options override, validated.
fn option_changes(ctx: &CliContext, options: &ChatOptions) -> Result<Vec<Change>, CliError> {
    let mut changes = Vec::new();
    if let Some(model) = &options.model {
        if !agent::is_known_model(model) {
            return Err(CliError::unknown_model(model));
        }
        changes.push(Change::Model(model.clone()));
    }
    if let Some(reasoning) = options.reasoning {
        changes.push(Change::Reasoning(reasoning));
    }
    if let Some(temperature) = options.temperature {
        changes.push(Change::Temperature(temperature));
    }
    if let Some(max_output) = options.max_output_tokens {
        changes.push(Change::MaxOutput(max_output));
    }
    if let Some(trigger) = options.compact_at {
        changes.push(Change::CompactAt(trigger));
    }
    if let Some(preset) = &options.preset {
        if !commands::preset_exists(ctx, preset)? {
            return Err(CliError::unknown_preset(preset));
        }
        changes.push(Change::Preset(preset.clone()));
    }
    if let Some(instructions) = &options.instructions {
        changes.push(Change::Instructions(instructions.clone()));
    }
    if let Some(mode) = &options.deprecated_mode {
        eprintln!(
            "{}",
            output::err::dim(&format!(
                "warning: --mode {mode} is deprecated and will be removed: Relay is always agentic. {}",
                if mode == "chat" {
                    "Treating it as --plan for this run; use --plan or --build."
                } else {
                    "It has no effect; use --plan or --build."
                }
            ))
        );
        if mode == "chat" && options.agent_mode.is_none() {
            changes.push(Change::Agent(AgentMode::Plan));
        }
    }
    if let Some(mode) = options.agent_mode {
        changes.push(Change::Agent(mode));
    }
    if let Some(approval) = options.approval {
        changes.push(Change::Approval(approval));
    }
    if let Some(show) = options.show_thinking {
        changes.push(Change::ShowThinking(show));
    }
    Ok(changes)
}

/// Apply this run's options. They affect this process only unless `--save`
/// was given, in which case they also become the stored defaults.
fn apply_options(ctx: &mut CliContext, options: &ChatOptions) -> Result<bool, CliError> {
    // Validate first so a bad directory fails before any setting is saved.
    if let Some(dir) = &options.workspace {
        let workspace = resolve_workspace_dir(dir, None).map_err(CliError::usage)?;
        ctx.workspace = Some(workspace);
    }
    let changes = option_changes(ctx, options)?;
    ctx.apply_changes(changes, options.save)?;
    Ok(ctx.settings().show_thinking)
}

fn open_session(
    ctx: &CliContext,
    options: &ChatOptions,
    one_shot: bool,
) -> Result<ChatSession, CliError> {
    // `--image` / `--file` ride along on the first message, whether this
    // starts a conversation or resumes one.
    let pending_attachments = load_option_attachments(options);
    if !options.new
        && let Some(selector) = &options.session
    {
        let summary = commands::resolve_session(&ctx.store, selector)?;
        let mut session = session_from_summary(ctx, summary, options.model.as_deref())?;
        session.pending_attachments = pending_attachments;
        return Ok(session);
    }
    if !options.new
        && !one_shot
        && let Some(summary) = ctx
            .store
            .latest_conversation()
            .map_err(|error| error.to_string())?
    {
        let mut session = session_from_summary(ctx, summary, options.model.as_deref())?;
        session.pending_attachments = pending_attachments;
        return Ok(session);
    }

    let slug = options
        .model
        .clone()
        .unwrap_or_else(|| ctx.settings().default_model.clone());
    Ok(ChatSession {
        conversation_id: None,
        title: "New chat".to_owned(),
        model_slug: slug,
        messages: Vec::new(),
        yes: options.yes,
        show_thinking: ctx.settings().show_thinking,
        pending_attachments,
        ephemeral: one_shot && options.no_save,
        compaction: None,
    })
}

/// Resolve a workspace directory given as `--workspace` or `/workspace`: `~`
/// expands to the home directory, a relative path is taken from `base` (or the
/// process directory), and the result must be an existing directory.
pub(crate) fn resolve_workspace_dir(
    dir: &std::path::Path,
    base: Option<&std::path::Path>,
) -> Result<relay_core::Workspace, String> {
    let text = dir.to_string_lossy();
    let expanded = if text == "~" || text.starts_with("~/") || text.starts_with("~\\") {
        let home = relay_core::platform::home_dir()
            .ok_or_else(|| "cannot expand `~`: no home directory".to_owned())?;
        home.join(text[1..].trim_start_matches(['/', '\\']))
    } else if let Some(base) = base {
        base.join(dir)
    } else {
        dir.to_path_buf()
    };
    let workspace = relay_core::Workspace::new(&expanded)
        .map_err(|error| format!("workspace {}: {error}", dir.display()))?;
    if !workspace.root().is_dir() {
        return Err(format!("workspace {} is not a directory", dir.display()));
    }
    Ok(workspace)
}

/// Read the `--image` / `--file` options. A file that cannot be read is
/// reported and skipped; the count itself is validated by [`check_options`].
fn load_option_attachments(options: &ChatOptions) -> PendingAttachments {
    let mut pending = PendingAttachments::new();
    for path in options.images.iter().chain(options.files.iter()) {
        if let Err(error) = pending.add_path(path) {
            eprintln!("attachment: {path:?}: {error}");
        }
    }
    pending
}

fn session_from_summary(
    ctx: &CliContext,
    summary: ConversationSummary,
    model_override: Option<&str>,
) -> Result<ChatSession, CliError> {
    let messages = ctx
        .store
        .messages(&summary.id)
        .map_err(|error| error.to_string())?;
    let model_slug = match model_override {
        Some(slug) => {
            ctx.store
                .set_conversation_model(&summary.id, slug)
                .map_err(|error| error.to_string())?;
            slug.to_owned()
        }
        None => summary.model_slug,
    };
    Ok(ChatSession {
        conversation_id: Some(summary.id),
        title: summary.title,
        model_slug,
        messages,
        yes: false,
        show_thinking: ctx.settings().show_thinking,
        pending_attachments: PendingAttachments::new(),
        ephemeral: false,
        compaction: None,
    })
}

fn print_banner(session: &ChatSession, workspace: Option<&relay_core::Workspace>) {
    let model = agent::resolve_model(&session.model_slug);
    println!(
        "{} {}",
        output::bold("Relay"),
        output::dim(&format!("· {}", model.name))
    );
    match &session.conversation_id {
        Some(id) => println!(
            "{}",
            output::dim(&format!(
                "session {} · {} messages · /help for details",
                output::short_id(id),
                session.messages.len()
            ))
        ),
        None => println!("{}", output::dim("new conversation · /help for details")),
    }
    if workspace.is_some() {
        println!(
            "{}",
            output::dim(&format!(
                "workspace: {}",
                output::workspace_label(workspace)
            ))
        );
    }
    println!();
}

/// Recent user messages for in-memory prompt recall (never written to disk).
fn history_seed(ctx: &CliContext) -> Vec<String> {
    const SEED: usize = 500;
    let texts = ctx.store.recent_user_texts(SEED).unwrap_or_default();
    crate::slash::seed_history(texts, SEED)
}

/// Models, recent conversations and presets offered by Tab completion.
fn completion_data(ctx: &CliContext) -> crate::slash::CompletionData {
    let mut models: Vec<(String, String)> = relay_core::models()
        .iter()
        .map(|spec| (spec.slug.to_owned(), spec.name.to_owned()))
        .collect();
    models.extend(bundled::BundledVariant::all().iter().map(|variant| {
        (
            format!("local/{}", variant.id()),
            variant.display_name().to_owned(),
        )
    }));
    let sessions = ctx
        .store
        .list_conversations()
        .unwrap_or_default()
        .into_iter()
        .take(50)
        .map(|summary| (output::short_id(&summary.id), summary.title))
        .collect();
    let presets = ctx
        .store
        .presets()
        .unwrap_or_default()
        .into_iter()
        .map(|preset| (preset.id, preset.name))
        .collect();
    crate::slash::CompletionData {
        models,
        sessions,
        presets,
    }
}

enum Prompt {
    Line(String),
    Eof,
    /// Ctrl-C at the prompt.
    Interrupted,
}

/// Read one (possibly `\`-continued) prompt. Ctrl-C ends the read.
async fn read_input(prompt: &str) -> Result<Prompt, String> {
    use crate::input::Edit;
    // On a terminal the line editor handles Ctrl-C/Ctrl-D itself (raw mode).
    match crate::input::edit_line(prompt).await? {
        Some(Edit::Line(text)) => return Ok(Prompt::Line(text)),
        Some(Edit::Eof) => return Ok(Prompt::Eof),
        Some(Edit::Interrupted) => return Ok(Prompt::Interrupted),
        None => {}
    }
    let mut collected = String::new();
    print!("{}", output::bold(&output::cyan(prompt)));
    let _ = std::io::stdout().flush();
    loop {
        let read = tokio::select! {
            read = crate::input::read_line() => read?,
            _ = tokio::signal::ctrl_c() => {
                println!();
                return Ok(Prompt::Interrupted);
            }
        };
        let Some(line) = read else {
            return Ok(if collected.is_empty() {
                Prompt::Eof
            } else {
                Prompt::Line(collected)
            });
        };
        let line = line.trim_end_matches(['\r', '\n']);
        if let Some(continuation) = line.strip_suffix('\\') {
            collected.push_str(continuation);
            collected.push('\n');
            print!("… ");
            let _ = std::io::stdout().flush();
            continue;
        }
        collected.push_str(line);
        return Ok(Prompt::Line(collected));
    }
}

async fn send_prompt(
    ctx: &mut CliContext,
    session: &mut ChatSession,
    prompt: &str,
    silent: bool,
) -> Result<TurnReport, CliError> {
    let model = agent::resolve_model(&session.model_slug);
    ensure_model_ready(ctx, &model, session.yes).await?;
    let blocks = attachments::user_blocks(prompt, session.pending_attachments.take());
    record_user_message(ctx, session, ChatMessage::user_blocks(blocks))?;
    Ok(stream_assistant(ctx, session, &model, silent).await?)
}

/// Add the user's message to the session, and to the store unless the
/// session is ephemeral (`--no-save`), in which case no conversation is ever
/// created.
fn record_user_message(
    ctx: &mut CliContext,
    session: &mut ChatSession,
    user: ChatMessage,
) -> Result<(), String> {
    if !session.ephemeral {
        ensure_conversation(ctx, session)?;
        let Some(id) = session.conversation_id.clone() else {
            return Err("Could not create a conversation.".to_owned());
        };
        let outcome = ctx
            .store
            .append_message(&id, &user)
            .map_err(|error| format!("could not save your message: {error}"))?;
        if let Some(title) = outcome.title {
            session.title = title;
        }
    }
    session.messages.push(user);
    Ok(())
}

/// Add the assistant's reply to the session, and to the store unless the
/// session is ephemeral. Turns with nothing worth keeping are dropped.
fn record_finished_turn(
    ctx: &mut CliContext,
    session: &mut ChatSession,
    finished: FinishedTurn,
) -> Result<(), String> {
    if !finished.should_persist() {
        return Ok(());
    }
    if !session.ephemeral
        && let Some(id) = session.conversation_id.clone()
    {
        turn::persist_finished_turn(&ctx.store, &id, &finished)
            .map_err(|error| format!("could not save the response: {error}"))?;
        session.messages.push(finished.message);
        if let Ok(summary) = ctx.store.conversation(&id) {
            session.title = summary.title;
        }
    } else {
        session.messages.push(finished.message);
    }
    Ok(())
}

fn ensure_conversation(ctx: &mut CliContext, session: &mut ChatSession) -> Result<(), String> {
    if session.conversation_id.is_some() {
        return Ok(());
    }
    // Record the run's root on a new conversation; a resumed one keeps whatever
    // folder it already has (the early return above).
    let root = ctx
        .workspace
        .as_ref()
        .map(|workspace| workspace.root().to_string_lossy().into_owned());
    let id = ctx
        .store
        .create_conversation_in(&session.model_slug, root.as_deref())
        .map_err(|error| format!("could not create a conversation: {error}"))?;
    session.conversation_id = Some(id);
    Ok(())
}

/// One stderr line for a finished tool call: a green check, or a red cross
/// when the tool failed, was denied, or was cancelled.
fn tool_result_line(name: &str, output: &str, is_error: bool) -> String {
    let glyph = if is_error {
        output::err::red("✗")
    } else {
        output::err::green("✓")
    };
    format!(
        "  {glyph} {}: {}",
        output::err::cyan(name),
        output::err::dim(&output::truncate(output, 300))
    )
}

/// The memories this turn's prompt carries. An ephemeral (`--no-save`) run
/// neither reads nor writes memory, so it gets none.
fn injected_memories(
    ctx: &CliContext,
    session: &ChatSession,
    workspace: Option<&relay_core::Workspace>,
) -> Vec<relay_core::Memory> {
    if session.ephemeral {
        return Vec::new();
    }
    memory::prompt_memories(&ctx.store, workspace)
}

/// One dim line announcing a compaction.
fn compaction_line(before: u64, after: u64, summarized: u32, automatic: bool) -> String {
    format!(
        "context compacted{}: ~{} → ~{} tokens, {summarized} earlier message{} summarized \
         (the full conversation is still saved)",
        if automatic { " automatically" } else { "" },
        format_tokens_exact(before),
        format_tokens_exact(after),
        if summarized == 1 { "" } else { "s" },
    )
}

/// The compaction a request for this session starts from: the stored one for
/// a saved conversation, the in-memory one for an ephemeral session.
fn current_compaction(ctx: &CliContext, session: &ChatSession) -> Option<relay_core::Compaction> {
    match (&session.conversation_id, session.ephemeral) {
        (Some(id), false) => ctx.store.latest_compaction(id).ok().flatten(),
        _ => session.compaction.clone(),
    }
}

async fn stream_assistant(
    ctx: &mut CliContext,
    session: &mut ChatSession,
    model: &ModelSelection,
    silent: bool,
) -> Result<TurnReport, String> {
    if session.conversation_id.is_none() && !session.ephemeral {
        return Err("No active conversation.".to_owned());
    }
    let presets = ctx.store.presets().map_err(|error| error.to_string())?;
    // Held in the context (from `--workspace`, the startup directory, or
    // `/workspace`), not re-read from the process directory each turn.
    let workspace = ctx.workspace.clone();
    let memories = injected_memories(ctx, session, workspace.as_ref());
    let latest = current_compaction(ctx, session);
    let prepared = agent::prepare_request_compacting(
        ctx.settings(),
        model,
        &session.messages,
        latest.as_ref(),
        &presets,
        &memories,
        workspace.as_ref(),
        relay_core::FrontEnd::Cli,
        !session.ephemeral,
    );
    memory::touch_injected(&ctx.store, &memories);
    // `--no-save` neither reads nor writes memory, so it gets no memory tools,
    // and its compactions stay in memory.
    let memory_store = (!session.ephemeral).then(|| ctx.store.clone());
    let memory_store_for_compaction = memory_store.clone();
    let started = streaming::start(
        &ctx.runtime,
        prepared.request,
        streaming::AgentOptions::from_settings(ctx.settings())
            .with_workspace(workspace.clone())
            .with_memory(memory_store)
            .with_compaction(
                prepared
                    .compaction
                    .with_store(memory_store_for_compaction, session.conversation_id.clone()),
            ),
    )
    .map_err(|error| format!("could not start the request: {error}"))?;

    let streaming::StartedStream {
        events,
        error: error_rx,
        approvals,
        cancel,
    } = started;
    let mut approvals_open = true;

    let mut acc = TurnAccumulator::for_model(model);
    let mut cancelled = false;
    if !silent {
        // Chrome goes to stderr so a piped stdout carries only the answer.
        eprintln!();
        eprintln!(
            "{} {}",
            output::err::green("◆"),
            output::err::bold(&format!("Relay · {}", model.name))
        );
    }

    let mut live = Live::new(silent, session.show_thinking);
    // Dropping the spinner clears its line on every exit path, including
    // early `?` returns.
    let mut spinner = Spinner::new(!silent && std::io::stderr().is_terminal());
    spinner.show("Thinking…");
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(80));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Set after the first cancel: how long to keep waiting for the stream.
    let mut deadline: Option<tokio::time::Instant> = None;

    loop {
        tokio::select! {
            event = events.recv() => {
                let event = match event {
                    Ok(event) => event,
                    Err(_) => break,
                };
                match acc.apply(&event) {
                    TurnUpdate::Text(chunk) => {
                        spinner.pause();
                        live.text(chunk);
                    }
                    TurnUpdate::Thinking(chunk) => {
                        spinner.pause();
                        live.thinking(chunk);
                    }
                    TurnUpdate::ToolCall(call) => {
                        spinner.pause();
                        live.tool_boundary();
                        if !silent {
                            eprintln!(
                                "\n  {} {} {}",
                                output::err::cyan("⚡"),
                                output::err::bold(&call.name),
                                output::err::dim(&output::truncate(
                                    &serde_json::to_string(&call.arguments).unwrap_or_default(),
                                    200
                                ))
                            );
                            spinner.show(&format!("Running {}…", call.name));
                        }
                    }
                    TurnUpdate::ToolResult {
                        name,
                        output,
                        is_error,
                        ..
                    } => {
                        spinner.pause();
                        live.break_line();
                        if !silent {
                            eprintln!("{}", tool_result_line(name, output, is_error));
                            spinner.show("Thinking…");
                        }
                    }
                    TurnUpdate::Notice(notice) => {
                        // Shown even in silent mode: the answer is incomplete.
                        spinner.pause();
                        live.break_line();
                        eprintln!("\n  {}", output::err::red(notice));
                    }
                    TurnUpdate::MemoryChanged {
                        action,
                        summary,
                        undo,
                        ..
                    } => {
                        let noop = undo.undo() == Ok(relay_core::MemoryUndo::Noop);
                        if !noop {
                            ctx.last_memory_undo = Some(undo.clone());
                        }
                        if !silent {
                            spinner.pause();
                            live.break_line();
                            let notice = memory::change_notice(action, summary, undo);
                            let hint = if noop { "" } else { " (undo: /memory undo)" };
                            eprintln!("  {}", output::err::dim(&format!("{notice}{hint}")));
                            spinner.show("Thinking…");
                        }
                    }
                    TurnUpdate::Compacted {
                        id,
                        before_tokens,
                        after_tokens,
                        summarized_messages,
                        automatic,
                        summary,
                        covers_through_message_id,
                    } => {
                        if let Some(covers) = covers_through_message_id {
                            session.compaction = Some(relay_core::Compaction {
                                id: id.to_owned(),
                                conversation_id: session.conversation_id.clone().unwrap_or_default(),
                                summary: summary.to_owned(),
                                covers_through_message_id: covers.to_owned(),
                                model: model.slug.clone(),
                                tokens_before: before_tokens,
                                tokens_after: after_tokens,
                                summarized_messages,
                                automatic,
                                created_at: chrono::Utc::now(),
                            });
                        }
                        if !silent {
                            spinner.pause();
                            live.break_line();
                            eprintln!(
                                "  {}",
                                output::err::dim(&compaction_line(
                                    before_tokens,
                                    after_tokens,
                                    summarized_messages,
                                    automatic
                                ))
                            );
                            spinner.show("Thinking…");
                        }
                    }
                    TurnUpdate::Usage(_) | TurnUpdate::Done { .. } => {}
                }
            }
            approval = approvals.recv(), if approvals_open => {
                match approval {
                    Ok(request) => {
                        // Never draw while the prompt waits for input.
                        spinner.pause();
                        live.break_line();
                        let verdict = if cancelled {
                            Verdict::Deny
                        } else if ctx.allowances.allows(&request.call, workspace.as_ref()) {
                            eprintln!(
                                "{}",
                                output::err::dim(&format!(
                                    "auto-approved (session): {}{}",
                                    request.call.name,
                                    request
                                        .agent
                                        .as_deref()
                                        .map(|agent| format!(" ({agent})"))
                                        .unwrap_or_default()
                                ))
                            );
                            Verdict::Allow
                        } else {
                            let verdict =
                                ask_approval(
                                &request.call,
                                request.preview.as_deref(),
                                request.agent.as_deref(),
                                workspace.as_ref(),
                            )
                            .await;
                            if verdict == Verdict::AllowAlways
                                && let Some(scope) = crate::approvals::scope_for(&request.call, workspace.as_ref())
                            {
                                ctx.allowances.grant(scope);
                            }
                            verdict
                        };
                        let approved = matches!(verdict, Verdict::Allow | Verdict::AllowAlways);
                        let _ = request.respond.send(approved);
                        match verdict {
                            Verdict::Allow | Verdict::AllowAlways => {
                                spinner.show(&format!("Running {}…", request.call.name));
                            }
                            Verdict::Deny => spinner.show("Thinking…"),
                            Verdict::Interrupted => {
                                cancel.cancel();
                                cancelled = true;
                                deadline = Some(tokio::time::Instant::now() + CANCEL_GRACE);
                                eprintln!("{}", output::err::dim("cancelled"));
                            }
                        }
                    }
                    Err(_) => approvals_open = false,
                }
            }
            _ = tick.tick(), if spinner.wanted() => spinner.draw(),
            _ = tokio::signal::ctrl_c() => {
                if cancelled {
                    // Second Ctrl-C: stop waiting for the stream.
                    break;
                }
                cancel.cancel();
                cancelled = true;
                deadline = Some(tokio::time::Instant::now() + CANCEL_GRACE);
                spinner.pause();
                live.break_line();
                eprintln!("{}", output::err::dim("cancelled"));
            }
            _ = async {
                if let Some(at) = deadline {
                    tokio::time::sleep_until(at).await;
                }
            }, if deadline.is_some() => {
                break;
            }
        }
    }
    spinner.pause();

    let cost = acc.usage().and_then(|usage| model.estimate_cost(&usage));

    if !silent {
        live.finish();

        // The turn is not in `session.messages` yet; chain it on so the meter
        // and totals include it.
        let history = || {
            session
                .messages
                .iter()
                .chain(std::iter::once(acc.message()))
        };
        let meter = context_usage(history(), agent::context_window(ctx.settings(), model));
        let tokens = session_tokens(history());
        let session_label = if tokens.has_reported() {
            format!(
                "session {} tokens · {} in / {} out",
                format_tokens_exact(tokens.total()),
                format_tokens_exact(tokens.input),
                format_tokens_exact(tokens.output)
            )
        } else {
            format!("session {} tokens", format_tokens_exact(tokens.total()))
        };
        let cost_label = cost
            .map(|cost| format!(" · ${cost:.4}"))
            .unwrap_or_default();
        eprintln!(
            "{}",
            output::dim(&format!(
                "  {} / {} context ({:.2}%) · {session_label}{cost_label}",
                format_tokens_exact(meter.used),
                format_tokens_exact(u64::from(meter.window)),
                meter.percent,
            ))
        );
        eprintln!();
    }

    // The caller reports `report.error` once, so errors are not printed twice
    // by the REPL and the top-level dispatcher.
    let error = if cancelled {
        // The stream may never close after a cancel; do not hang on it.
        tokio::time::timeout(CANCEL_GRACE, error_rx.recv())
            .await
            .ok()
            .and_then(Result::ok)
    } else {
        error_rx.recv().await.ok()
    };
    let finished = acc.finish(TurnOutcome { error, cancelled });
    let report = TurnReport {
        text: finished.text.clone(),
        thinking: finished.thinking.clone(),
        usage: finished.usage,
        cost,
        error: finished.error.clone(),
        cancelled,
    };
    record_finished_turn(ctx, session, finished)?;
    Ok(report)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Allow,
    /// Allow now and remember the call's scope for this session.
    AllowAlways,
    Deny,
    /// Ctrl-C while the prompt was waiting: deny and cancel the turn.
    Interrupted,
}

/// Ask whether a tool may run. Ctrl-C denies it and cancels the turn.
async fn ask_approval(
    call: &relay_core::ToolCall,
    preview: Option<&str>,
    agent: Option<&str>,
    workspace: Option<&relay_core::Workspace>,
) -> Verdict {
    eprintln!();
    match agent {
        Some(agent) => eprintln!("Tool approval required: {} ({agent})", call.name),
        None => eprintln!("Tool approval required: {}", call.name),
    }
    if relay_core::touches_outside_root(call, workspace) {
        eprintln!(
            "{}",
            output::err::dim("this path is outside the workspace root")
        );
    }
    eprintln!(
        "{}",
        serde_json::to_string_pretty(&call.arguments)
            .unwrap_or_else(|_| call.arguments.to_string())
    );
    if let Some(preview) = preview {
        eprintln!();
        for line in preview.lines() {
            eprintln!("{}", color_diff_line(line));
        }
        eprintln!();
    }
    if !std::io::stdin().is_terminal() {
        eprintln!("Denied: no interactive terminal. Use --approval non-destructive or all.");
        return Verdict::Deny;
    }
    let scope = crate::approvals::scope_for(call, workspace);
    if let Some(scope) = &scope {
        eprintln!(
            "{}",
            output::err::dim(&format!(
                "a = always allow {} this session",
                scope.describe()
            ))
        );
    }
    eprint!(
        "Run this tool? [y/N{}] ",
        if scope.is_some() {
            "/a=always this session"
        } else {
            ""
        }
    );
    let _ = std::io::stderr().flush();
    let can_remember = scope.is_some();
    tokio::select! {
        line = crate::input::read_line() => match line {
            Ok(Some(answer)) => match crate::approvals::parse_answer(&answer, can_remember) {
                crate::approvals::Answer::Allow => Verdict::Allow,
                crate::approvals::Answer::AllowAlways => Verdict::AllowAlways,
                crate::approvals::Answer::Deny => Verdict::Deny,
            },
            _ => Verdict::Deny,
        },
        _ = tokio::signal::ctrl_c() => {
            eprintln!();
            Verdict::Interrupted
        }
    }
}

/// Color one unified-diff line: green additions, red removals.
fn color_diff_line(line: &str) -> String {
    if line.starts_with("+++") || line.starts_with("---") {
        output::err::bold(line)
    } else if line.starts_with('+') {
        output::err::green(line)
    } else if line.starts_with('-') {
        output::err::red(line)
    } else {
        line.to_owned()
    }
}

// MARK: Slash commands

async fn run_slash(
    ctx: &mut CliContext,
    session: &mut ChatSession,
    input: &str,
) -> Result<Flow, String> {
    let without_slash = input.trim_start_matches('/');
    let (name, rest) = match without_slash.split_once(char::is_whitespace) {
        Some((name, rest)) => (name.to_ascii_lowercase(), rest.trim()),
        None => (without_slash.to_ascii_lowercase(), ""),
    };
    let name = match name.as_str() {
        "t" => "thinking",
        "n" => "new",
        "q" => "quit",
        "h" | "?" => "help",
        other => other,
    };
    // Commands that change a generation setting take a trailing `--save`.
    let (rest, save) = if crate::slash::is_saveable(name) {
        crate::slash::split_save(rest)
    } else {
        (rest, false)
    };
    match name {
        "help" | "?" => print!("{}", crate::args::chat_help()),
        "clear" | "cls" => {
            output::clear_screen();
            print_banner(session, ctx.workspace.as_ref());
        }
        "image" | "attach" => {
            if rest.is_empty() {
                return Err("Usage: /image <path>".to_owned());
            }
            session
                .pending_attachments
                .add_path(std::path::Path::new(rest))
                .map_err(|error| error.to_string())?;
            println!(
                "Attached file ({} of {MAX_ATTACHMENTS}).",
                session.pending_attachments.len()
            );
        }
        "info" | "details" => {
            let model = agent::resolve_model(&session.model_slug);
            let window = agent::context_window(ctx.settings(), &model);
            println!("{}", output::bold("Relay details"));
            println!(
                "Model: {} · {} context",
                model.name,
                format_tokens_exact(u64::from(window))
            );
            println!(
                "Mode: {} · reasoning {} · approval {}",
                ctx.settings().agent_mode.label(),
                if model.reasoning == ReasoningKind::None {
                    "not supported".to_owned()
                } else {
                    agent::effective_reasoning(ctx.settings(), &model)
                        .label()
                        .to_owned()
                },
                ctx.settings().tool_approval.label()
            );
            println!(
                "Workspace: {}",
                output::workspace_label(ctx.workspace.as_ref())
            );
            println!(
                "Temp {:.2} · output {} · preset {}",
                ctx.settings().temperature,
                output::token_limit(ctx.settings().max_output_tokens),
                ctx.settings().active_preset_id
            );
            match &session.conversation_id {
                Some(id) => println!(
                    "Session {} · “{}” · {} messages",
                    output::short_id(id),
                    session.title,
                    session.messages.len()
                ),
                None => println!("New conversation"),
            }
        }
        "quit" | "exit" | "q" => return Ok(Flow::Quit),
        "new" => {
            *session = ChatSession {
                conversation_id: None,
                title: "New chat".to_owned(),
                model_slug: ctx.settings().default_model.clone(),
                messages: Vec::new(),
                yes: session.yes,
                show_thinking: session.show_thinking,
                pending_attachments: PendingAttachments::new(),
                ephemeral: false,
                compaction: None,
            };
            println!("New conversation · {}", session.model_slug);
        }
        "sessions" => {
            let items = if rest.is_empty() {
                ctx.store
                    .list_conversations()
                    .map_err(|error| error.to_string())?
            } else {
                ctx.store
                    .search_conversations(rest)
                    .map_err(|error| error.to_string())?
            };
            if items.is_empty() {
                println!("No conversations found.");
            } else {
                let rows = items
                    .iter()
                    .enumerate()
                    .map(|(index, summary)| {
                        vec![
                            (index + 1).to_string(),
                            output::short_id(&summary.id),
                            summary.title.clone(),
                            summary.model_label(),
                            summary.message_count.to_string(),
                            output::local_time(summary.updated_at),
                        ]
                    })
                    .collect::<Vec<_>>();
                output::table(&["#", "ID", "Title", "Model", "Msgs", "Updated"], &rows);
                println!("Open with /open <id|#>.");
            }
        }
        "open" => {
            if rest.is_empty() {
                return Err("Usage: /open <id|#>".to_owned());
            }
            let summary = commands::resolve_session(&ctx.store, rest)?;
            let yes = session.yes;
            *session = session_from_summary(ctx, summary, None)?;
            session.yes = yes;
            println!();
            println!(
                "{}  [{}]",
                session.title,
                output::short_id(session.conversation_id.as_deref().unwrap_or(""))
            );
            println!();
            print!(
                "{}",
                render_messages(&session.messages, session.show_thinking, ctx.settings())
            );
        }
        "show" => {
            if session.messages.is_empty() {
                println!("No messages in this conversation.");
            } else {
                if rest.eq_ignore_ascii_case("all") {
                    print!(
                        "{}",
                        render_messages(&session.messages, session.show_thinking, ctx.settings())
                    );
                } else {
                    let count = rest.parse::<usize>().unwrap_or(10);
                    let start = session.messages.len().saturating_sub(count);
                    print!(
                        "{}",
                        render_messages_from(
                            &session.messages,
                            start,
                            session.show_thinking,
                            ctx.settings()
                        )
                    );
                }
            }
        }
        "edit" => {
            let (number, text) = rest
                .split_once(char::is_whitespace)
                .ok_or_else(|| "Usage: /edit <message#> <new text>".to_owned())?;
            let index: usize = number
                .parse()
                .map_err(|_| "The message number must be an integer.".to_owned())?;
            if index == 0 || index > session.messages.len() {
                return Err(format!(
                    "Message {index} does not exist; this conversation has {} messages.",
                    session.messages.len()
                ));
            }
            if session.messages[index - 1].role != Role::User {
                return Err(format!("Message {index} is not a user message."));
            }
            if !session.messages[index - 1]
                .blocks
                .iter()
                .any(|block| block.as_text().is_some())
            {
                return Err("That user message has no editable text.".to_owned());
            }
            let Some(id) = session.conversation_id.clone() else {
                return Err("No active conversation.".to_owned());
            };
            let model = agent::resolve_model(&session.model_slug);
            ensure_model_ready(ctx, &model, session.yes).await?;
            let message_id = session.messages[index - 1].id.clone();
            ctx.store
                .update_message_text(&id, &message_id, text)
                .map_err(|error| error.to_string())?;
            ctx.store
                .delete_messages_after(&id, &message_id)
                .map_err(|error| error.to_string())?;
            session.messages.truncate(index);
            session.messages[index - 1].blocks = vec![ContentBlock::text(text)];
            eprintln!("Edited message {index}; later turns removed. Regenerating…");
            let report = stream_assistant(ctx, session, &model, false).await?;
            if let Some(error) = report.error {
                return Err(error);
            }
        }
        "retry" => {
            if session.messages.is_empty() {
                return Err("There is nothing to retry.".to_owned());
            }
            let Some(id) = session.conversation_id.clone() else {
                return Err("No active conversation.".to_owned());
            };
            let Some(position) = session
                .messages
                .iter()
                .rposition(|message| message.role == Role::User)
            else {
                return Err("There is no user message to regenerate from.".to_owned());
            };
            let model = agent::resolve_model(&session.model_slug);
            ensure_model_ready(ctx, &model, session.yes).await?;
            let message_id = session.messages[position].id.clone();
            if position + 1 < session.messages.len() {
                ctx.store
                    .delete_messages_after(&id, &message_id)
                    .map_err(|error| error.to_string())?;
                session.messages.truncate(position + 1);
            }
            eprintln!("Regenerating…");
            let report = stream_assistant(ctx, session, &model, false).await?;
            if let Some(error) = report.error {
                return Err(error);
            }
        }
        "model" => {
            if rest.is_empty() {
                let model = agent::resolve_model(&session.model_slug);
                let window = agent::context_window(ctx.settings(), &model);
                println!(
                    "{} · {} · {} context · output up to {}",
                    model.slug,
                    model.provider.label(),
                    format_tokens_exact(u64::from(window)),
                    format_tokens_exact(u64::from(model.max_output))
                );
                if model.reasoning == ReasoningKind::None {
                    println!(
                        "Reasoning: {} · temperature {:.2}",
                        commands::reasoning_kind_label(model.reasoning),
                        ctx.settings().temperature
                    );
                } else {
                    println!(
                        "Reasoning: {} ({}) · temperature {:.2}",
                        agent::effective_reasoning(ctx.settings(), &model).label(),
                        commands::reasoning_kind_label(model.reasoning),
                        ctx.settings().temperature
                    );
                }
                println!(
                    "Output cap: {} · preset {}",
                    output::token_limit(ctx.settings().max_output_tokens),
                    ctx.settings().active_preset_id
                );
                println!("Use /model <slug> or /models.");
            } else {
                if !agent::is_known_model(rest) {
                    return Err(CliError::unknown_model(rest).message);
                }
                session.model_slug = rest.to_owned();
                if let Some(id) = &session.conversation_id {
                    ctx.store
                        .set_conversation_model(id, rest)
                        .map_err(|error| error.to_string())?;
                }
                ctx.apply_changes(vec![Change::Model(rest.to_owned())], save)?;
                println!("Model: {rest}");
                scope_note(
                    save,
                    "for this conversation and new ones this session; add --save to make it the default",
                );
            }
        }
        "models" => commands::list_models(ctx.settings(), false)?,
        // Deprecated shim, not in the slash table (see slash::REMOVED_COMMANDS).
        "mode" => println!("/mode {}", commands::MODE_REMOVED),
        "plan" => {
            ctx.apply_changes(vec![Change::Agent(AgentMode::Plan)], save)?;
            println!("Agent mode: Plan (read-only)");
            scope_note(save, SESSION_ONLY);
        }
        "build" => {
            ctx.apply_changes(vec![Change::Agent(AgentMode::Build)], save)?;
            println!("Agent mode: Build (tools may write, subject to approval)");
            scope_note(save, SESSION_ONLY);
        }
        "reasoning" => {
            if rest.is_empty() {
                println!("{}", ctx.settings().reasoning.label());
            } else {
                let effort = commands::parse_reasoning(rest)?;
                ctx.apply_changes(vec![Change::Reasoning(effort)], save)?;
                println!("Reasoning: {}", ctx.settings().reasoning.label());
                scope_note(save, SESSION_ONLY);
            }
        }
        "temperature" | "temp" => {
            if rest.is_empty() {
                println!("{:.2}", ctx.settings().temperature);
            } else {
                let value = commands::parse_temperature(rest)?;
                ctx.apply_changes(vec![Change::Temperature(value)], save)?;
                println!("Temperature: {:.2}", ctx.settings().temperature);
                scope_note(save, SESSION_ONLY);
            }
        }
        "max-output" | "max_output" | "max-tokens" => {
            if rest.is_empty() {
                println!("{}", output::token_limit(ctx.settings().max_output_tokens));
            } else {
                let tokens = if rest.eq_ignore_ascii_case("default") {
                    0
                } else {
                    commands::parse_max_output_tokens(rest)?
                };
                ctx.apply_changes(vec![Change::MaxOutput(tokens)], save)?;
                if tokens == 0 {
                    println!("Max output: model default");
                } else {
                    println!("Max output: {}", output::token_limit(tokens));
                }
                scope_note(save, SESSION_ONLY);
            }
        }
        "compact" => {
            if session.messages.is_empty() {
                return Err("There is nothing to compact yet.".to_owned());
            }
            let model = agent::resolve_model(&session.model_slug);
            ensure_model_ready(ctx, &model, session.yes).await?;
            let previous = current_compaction(ctx, session);
            let store = match (&session.conversation_id, session.ephemeral) {
                (Some(id), false) => Some((ctx.store.clone(), id.clone())),
                _ => None,
            };
            eprintln!(
                "{}",
                output::err::dim("Compacting the conversation context…")
            );
            let cancel = tokio_util::sync::CancellationToken::new();
            let compact = relay_engine::compaction::compact_conversation(
                ctx.settings(),
                &model,
                &session.messages,
                previous.as_ref(),
                store,
                ctx.workspace.as_ref(),
                relay_core::FrontEnd::Cli,
                &cancel,
            );
            let result = tokio::select! {
                result = compact => result,
                _ = tokio::signal::ctrl_c() => {
                    cancel.cancel();
                    return Err(output::cancelled());
                }
            };
            match result? {
                Some(result) => {
                    session.compaction =
                        result.to_record(session.conversation_id.as_deref().unwrap_or(""));
                    println!(
                        "{}",
                        output::dim(&compaction_line(
                            result.before_tokens,
                            result.after_tokens,
                            result.summarized_messages,
                            false,
                        ))
                    );
                }
                None => println!(
                    "Nothing to compact: there is nothing older than the most recent messages."
                ),
            }
        }
        "compact-at" | "compact_at" => {
            if rest.is_empty() {
                let (ceiling, trigger) = agent::compaction_limits(
                    ctx.settings(),
                    &agent::resolve_model(&session.model_slug),
                );
                println!(
                    "{} · compacts at {} tokens (hard limit {})",
                    relay_core::trigger_label(ctx.settings().compaction_trigger_tokens),
                    format_tokens_exact(u64::from(trigger)),
                    format_tokens_exact(u64::from(ceiling))
                );
            } else {
                let trigger = relay_core::parse_trigger(rest)?;
                ctx.apply_changes(vec![Change::CompactAt(trigger)], save)?;
                println!(
                    "Compaction: {}",
                    relay_core::trigger_label(ctx.settings().compaction_trigger_tokens)
                );
                scope_note(save, SESSION_ONLY);
            }
        }
        "instructions" => {
            if rest.is_empty() {
                if ctx.settings().custom_instructions.trim().is_empty() {
                    println!("No custom instructions.");
                } else {
                    println!("{}", ctx.settings().custom_instructions);
                }
            } else if rest.eq_ignore_ascii_case("clear") {
                ctx.apply_changes(vec![Change::Instructions(String::new())], save)?;
                println!("Custom instructions cleared.");
                scope_note(save, SESSION_ONLY);
            } else if let Some(path) = rest.strip_prefix("file ") {
                let path = path.trim();
                if path.is_empty() {
                    return Err("Usage: /instructions file <path> [--save]".to_owned());
                }
                let text = std::fs::read_to_string(path)
                    .map_err(|error| format!("could not read {path}: {error}"))?;
                ctx.apply_changes(vec![Change::Instructions(text)], save)?;
                println!("Custom instructions loaded from {path}.");
                scope_note(save, SESSION_ONLY);
            } else {
                ctx.apply_changes(vec![Change::Instructions(rest.to_owned())], save)?;
                println!("Custom instructions updated.");
                scope_note(save, SESSION_ONLY);
            }
        }
        "approval" => {
            if rest.is_empty() {
                println!("{}", ctx.settings().tool_approval.label());
            } else {
                let policy = commands::parse_approval(rest)?;
                ctx.apply_changes(vec![Change::Approval(policy)], save)?;
                println!("Tool approval: {}", ctx.settings().tool_approval.label());
                scope_note(save, SESSION_ONLY);
            }
        }
        "workspace" => {
            if rest.is_empty() {
                println!(
                    "Workspace: {}",
                    output::workspace_label(ctx.workspace.as_ref())
                );
            } else {
                let base = ctx.workspace.as_ref().map(|ws| ws.root().to_path_buf());
                let workspace = resolve_workspace_dir(std::path::Path::new(rest), base.as_deref())?;
                ctx.workspace = Some(workspace);
                let cleared = ctx.allowances.clear_paths();
                println!(
                    "Workspace: {}",
                    output::workspace_label(ctx.workspace.as_ref())
                );
                if cleared > 0 {
                    println!("Cleared {cleared} per-path session approval(s) for the old root.");
                }
            }
        }
        "approvals" => {
            if rest.eq_ignore_ascii_case("reset") || rest.eq_ignore_ascii_case("clear") {
                let count = ctx.allowances.clear();
                println!("Cleared {count} session approval(s).");
            } else if !rest.is_empty() {
                return Err("Usage: /approvals [reset]".to_owned());
            } else {
                let allowed = ctx.allowances.describe();
                if allowed.is_empty() {
                    println!("No session approvals. Answer `a` at a tool prompt to add one.");
                } else {
                    println!("Always allowed this session (memory only; /approvals reset clears):");
                    for entry in allowed {
                        println!("  {entry}");
                    }
                }
            }
        }
        "thinking" => {
            if rest.is_empty() {
                println!(
                    "Reasoning display: {}",
                    if session.show_thinking { "on" } else { "off" }
                );
            } else {
                let show = match rest.to_ascii_lowercase().as_str() {
                    "on" | "yes" | "true" | "1" => true,
                    "off" | "no" | "false" | "0" => false,
                    _ => return Err("Usage: /thinking [on|off]".to_owned()),
                };
                session.show_thinking = show;
                ctx.apply_changes(vec![Change::ShowThinking(show)], save)?;
                println!("Reasoning display: {}", if show { "on" } else { "off" });
                scope_note(save, SESSION_ONLY);
            }
        }
        "rename" => {
            if rest.is_empty() {
                return Err("Usage: /rename <new title>".to_owned());
            }
            let Some(id) = session.conversation_id.clone() else {
                return Err("No conversation yet.".to_owned());
            };
            ctx.store
                .rename_conversation(&id, rest)
                .map_err(|error| error.to_string())?;
            session.title = rest.to_owned();
            println!("Renamed to “{rest}”.");
        }
        "pin" | "unpin" => {
            let Some(id) = session.conversation_id.clone() else {
                return Err("No conversation yet.".to_owned());
            };
            let pinned = name == "pin";
            ctx.store
                .set_pinned(&id, pinned)
                .map_err(|error| error.to_string())?;
            println!(
                "{} conversation.",
                if pinned { "Pinned" } else { "Unpinned" }
            );
        }
        "archive" => {
            let Some(id) = session.conversation_id.clone() else {
                return Err("No conversation yet.".to_owned());
            };
            ctx.store
                .set_archived(&id, true)
                .map_err(|error| error.to_string())?;
            println!("Archived. Starting a new conversation.");
            *session = ChatSession {
                conversation_id: None,
                title: "New chat".to_owned(),
                model_slug: ctx.settings().default_model.clone(),
                messages: Vec::new(),
                yes: session.yes,
                show_thinking: session.show_thinking,
                pending_attachments: PendingAttachments::new(),
                ephemeral: false,
                compaction: None,
            };
        }
        "delete" => {
            let Some(id) = session.conversation_id.clone() else {
                return Err("No conversation yet.".to_owned());
            };
            if !output::confirm("Delete this conversation? This cannot be undone.", false) {
                return Err(output::cancelled());
            }
            ctx.store
                .delete_conversation(&id)
                .map_err(|error| error.to_string())?;
            println!("Deleted. Starting a new conversation.");
            *session = ChatSession {
                conversation_id: None,
                title: "New chat".to_owned(),
                model_slug: ctx.settings().default_model.clone(),
                messages: Vec::new(),
                yes: session.yes,
                show_thinking: session.show_thinking,
                pending_attachments: PendingAttachments::new(),
                ephemeral: false,
                compaction: None,
            };
        }
        "export" => {
            let Some(id) = session.conversation_id.clone() else {
                return Err("No conversation to export.".to_owned());
            };
            let markdown = ctx
                .store
                .export_markdown(&id)
                .map_err(|error| error.to_string())?;
            let path = if rest.is_empty() {
                format!("relay-{}.md", output::short_id(&id))
            } else {
                rest.to_owned()
            };
            std::fs::write(&path, markdown)
                .map_err(|error| format!("could not write {path}: {error}"))?;
            println!("Exported to {path}.");
        }
        "copy" => {
            if session.messages.is_empty() {
                return Err("No messages to copy.".to_owned());
            }
            let selected = if rest.is_empty() || rest.eq_ignore_ascii_case("last") {
                session
                    .messages
                    .iter()
                    .rev()
                    .find(|message| !message.text().trim().is_empty())
            } else {
                let index: usize = rest
                    .parse()
                    .map_err(|_| "Usage: /copy [message#|last]".to_owned())?;
                if index == 0 || index > session.messages.len() {
                    return Err(format!("Message {index} does not exist."));
                }
                session.messages.get(index - 1)
            };
            let Some(message) = selected else {
                return Err("That message has no text.".to_owned());
            };
            let text = message.text();
            if text.trim().is_empty() {
                return Err("That message has no text.".to_owned());
            }
            output::copy_to_clipboard(&text)?;
            println!("Copied to the clipboard.");
        }
        "settings" => print_settings(ctx, session),
        "presets" => {
            let presets = ctx.store.presets().map_err(|error| error.to_string())?;
            let rows = presets
                .iter()
                .map(|preset| {
                    vec![
                        if preset.id == ctx.settings().active_preset_id {
                            "*".to_owned()
                        } else {
                            String::new()
                        },
                        preset.id.clone(),
                        preset.name.clone(),
                        preset.description.clone(),
                    ]
                })
                .collect::<Vec<_>>();
            output::table(&["", "ID", "Name", "Description"], &rows);
        }
        "preset" => {
            if rest.is_empty() {
                println!("Active preset: {}", ctx.settings().active_preset_id);
                return Ok(Flow::Continue);
            }
            let presets = ctx.store.presets().map_err(|error| error.to_string())?;
            let exists = presets.iter().any(|preset| preset.id == rest)
                || relay_core::find_builtin_preset(rest).is_some();
            if !exists {
                return Err(CliError::unknown_preset(rest).message);
            }
            ctx.apply_changes(vec![Change::Preset(rest.to_owned())], save)?;
            println!("Active preset: {rest}");
            scope_note(save, SESSION_ONLY);
        }
        "memory" => {
            let (sub, argument) = match rest.split_once(char::is_whitespace) {
                Some((sub, argument)) => (sub.to_ascii_lowercase(), argument.trim()),
                None => (rest.to_ascii_lowercase(), ""),
            };
            match sub.as_str() {
                "" | "list" => {
                    let memories = ctx
                        .store
                        .list_memories(&commands::default_memory_filter(ctx.workspace.as_ref()))
                        .map_err(|error| error.to_string())?;
                    if memories.is_empty() {
                        println!("No cross-session memories yet.");
                    } else {
                        for memory in &memories {
                            println!("{}", commands::memory_line(memory));
                        }
                    }
                }
                "add" | "remember" => {
                    let add = parse_memory_add(argument)?;
                    let scope = if add.workspace {
                        let workspace = ctx
                            .workspace
                            .as_ref()
                            .ok_or_else(|| "No workspace to scope this memory to.".to_owned())?;
                        relay_core::MemoryScope::workspace(workspace.root())
                    } else {
                        relay_core::MemoryScope::Global
                    };
                    let memory = ctx
                        .store
                        .add_memory(relay_store::NewMemory {
                            content: add.text,
                            scope,
                            kind: add.kind,
                            source: relay_core::MemorySource::User,
                            pinned: add.pin,
                        })
                        .map_err(|error| error.to_string())?;
                    println!("Remembered [{}].", output::short_id(&memory.id));
                }
                "delete" | "forget" => {
                    if argument.is_empty() {
                        return Err("Usage: /memory delete <id>".to_owned());
                    }
                    let memory = commands::find_memory(&ctx.store, argument)?;
                    if !output::confirm("Forget this memory?", false) {
                        return Err(output::cancelled());
                    }
                    ctx.store
                        .delete_memory(&memory.id)
                        .map_err(|error| error.to_string())?;
                    println!("Memory forgotten.");
                }
                "undo" => {
                    let token = ctx
                        .last_memory_undo
                        .take()
                        .ok_or_else(|| "No memory change to undo in this session.".to_owned())?;
                    match memory::apply_undo(&ctx.store, &token) {
                        Ok(message) => println!("{message}"),
                        Err(error) => return Err(format!("Could not undo: {error}")),
                    }
                }
                "summarize" | "summary" => {
                    summarize_memory(ctx, argument.contains("force")).await?;
                }
                other => return Err(format!("Unknown /memory command: {other}")),
            }
        }
        "prompt" => {
            let model = agent::resolve_model(&session.model_slug);
            let presets = ctx.store.presets().map_err(|error| error.to_string())?;
            let memories = if session.ephemeral {
                Vec::new()
            } else {
                memory::prompt_memories(&ctx.store, ctx.workspace.as_ref())
            };
            println!(
                "{}",
                agent::system_prompt_text(
                    ctx.settings(),
                    &model,
                    &presets,
                    &memories,
                    ctx.workspace.as_ref(),
                    relay_core::FrontEnd::Cli,
                    !session.ephemeral,
                )
            );
        }
        "tools" => {
            let tools = agent::tools_for(ctx.settings());
            if tools.is_empty() {
                println!("No tools are available in this mode.");
            } else {
                let rows = tools
                    .iter()
                    .map(|tool| vec![tool.name.clone(), output::truncate(&tool.description, 80)])
                    .collect::<Vec<_>>();
                output::table(&["Tool", "Description"], &rows);
            }
        }
        "web" => {
            if rest.is_empty() {
                return Err("Usage: /web <query>".to_owned());
            }
            print!("{}", search::web_search(rest, 8).await);
        }
        "fetch" => {
            if rest.is_empty() {
                return Err("Usage: /fetch <url>".to_owned());
            }
            println!("{}", search::fetch_url(rest).await);
        }
        "mcp" => {
            let tools = mcp::global_tools();
            if tools.is_empty() {
                println!("No MCP tools are available.");
            } else {
                let rows = tools
                    .iter()
                    .map(|tool| vec![tool.name.clone(), output::truncate(&tool.description, 80)])
                    .collect::<Vec<_>>();
                output::table(&["MCP tool", "Description"], &rows);
            }
        }
        "status" => commands::status(ctx, false).await?,
        "about" => {
            println!(
                "Relay CLI {} · {} · {}",
                env!("CARGO_PKG_VERSION"),
                relay_core::PROJECT_URL,
                relay_core::LICENSE
            );
        }
        other => return Err(format!("Unknown command: /{other}. Type /help.")),
    }
    Ok(Flow::Continue)
}

/// Hint printed after a slash command changed a setting for this run only.
const SESSION_ONLY: &str = "for this session; add --save to make it the default";

/// Say where a slash-command change applies: a dim hint when it is only for
/// this session, a confirmation when it was also saved.
fn scope_note(saved: bool, session_only: &str) {
    if saved {
        println!("{}", output::dim("  saved as the default"));
    } else {
        println!("{}", output::dim(&format!("  {session_only}")));
    }
}

fn print_settings(ctx: &CliContext, session: &ChatSession) {
    let model = agent::resolve_model(&session.model_slug);
    let window = agent::context_window(ctx.settings(), &model);
    println!(
        "Model:            {} ({})",
        model.name,
        model.provider.label()
    );
    println!("Model slug:       {}", model.slug);
    println!(
        "Context window:   {}",
        format_tokens_exact(u64::from(window))
    );
    println!("Agent mode:       {}", ctx.settings().agent_mode.label());
    println!("Tool approval:    {}", ctx.settings().tool_approval.label());
    println!(
        "Reasoning:        {} · {}",
        agent::effective_reasoning(ctx.settings(), &model).label(),
        commands::reasoning_kind_label(model.reasoning)
    );
    println!("Show thinking:    {}", ctx.settings().show_thinking);
    println!("Clear on start:   {}", ctx.settings().clear_on_start);
    println!("Preset:           {}", ctx.settings().active_preset_id);
    println!("Temperature:      {:.2}", ctx.settings().temperature);
    println!(
        "Max output:       {} (model allows up to {})",
        output::token_limit(ctx.settings().max_output_tokens),
        format_tokens_exact(u64::from(model.max_output))
    );
    println!("Ollama:           {}", ctx.settings().ollama_base_url);
    println!("Ollama model:     {}", ctx.settings().ollama_model);
    println!("Local endpoint:   {}", ctx.settings().local_base_url);
    println!("Local model:      {}", ctx.settings().local_model);
    println!("Bundled variant:  {}", ctx.settings().bundled_model_variant);
    println!("MCP servers:      {}", ctx.settings().mcp_servers.len());
    if !ctx.settings().custom_instructions.trim().is_empty() {
        println!(
            "Instructions:     {}",
            output::truncate(&ctx.settings().custom_instructions, 120)
        );
    }
}

// MARK: Rendering

/// Render every message with 1-based indices.
/// Render an assistant message's blocks in stored order. Text parts are
/// separate paragraphs; tool calls and results appear where they happened.
fn render_assistant_blocks(blocks: &[ContentBlock], show_thinking: bool) -> String {
    let mut out = String::new();
    let mut after_text = false;
    for block in blocks {
        let was_text = std::mem::take(&mut after_text);
        match block {
            ContentBlock::Thinking { text, .. } if show_thinking && !text.trim().is_empty() => {
                out.push_str(&format!("{}\n", output::dim("  reasoning")));
                for line in text.trim().lines() {
                    out.push_str("  ");
                    out.push_str(&output::dim(line));
                    out.push('\n');
                }
            }
            ContentBlock::Text { text } if !text.trim().is_empty() => {
                if was_text {
                    out.push('\n');
                }
                out.push_str(&output::render_markdown(text.trim()));
                after_text = true;
            }
            ContentBlock::ToolUse {
                name, arguments, ..
            } => {
                out.push_str(&format!(
                    "  {} {} {}\n",
                    output::cyan("↳"),
                    output::bold(name),
                    output::dim(&output::truncate(
                        &serde_json::to_string(arguments).unwrap_or_default(),
                        400
                    ))
                ));
            }
            ContentBlock::ToolResult { output: result, .. } => {
                out.push_str(&format!(
                    "  {} {}\n",
                    output::dim("←"),
                    output::dim(&output::truncate(result, 400))
                ));
            }
            _ => after_text = was_text,
        }
    }
    out
}

pub fn render_messages(
    messages: &[ChatMessage],
    show_thinking: bool,
    settings: &AppSettings,
) -> String {
    render_messages_from(messages, 0, show_thinking, settings)
}

/// Render a suffix of messages while keeping absolute 1-based indices.
fn render_messages_from(
    messages: &[ChatMessage],
    start: usize,
    show_thinking: bool,
    settings: &AppSettings,
) -> String {
    let mut out = String::new();
    for (offset, message) in messages.iter().enumerate().skip(start) {
        let index = offset + 1;
        if !out.is_empty() {
            out.push('\n');
        }
        let time = output::local_time(message.created_at);
        let header = match message.role {
            Role::User => format!(
                "{} {} {}",
                output::cyan("You"),
                output::dim(&format!("[{index}]")),
                output::dim(&time)
            ),
            Role::Assistant => {
                let model = message
                    .model
                    .as_deref()
                    .map(agent::resolve_model)
                    .unwrap_or_else(|| agent::resolve_model(&settings.default_model));
                format!(
                    "{} {} {}",
                    output::green("◆"),
                    output::bold(&format!("Relay · {}", model.name)),
                    output::dim(&format!("[{index}] · {time}"))
                )
            }
            Role::System => format!("{} {}", output::bold("System"), output::dim(&time)),
            Role::Tool => format!("{} {}", output::bold("Tool"), output::dim(&time)),
        };
        out.push_str(&header);
        out.push('\n');

        if message.role == Role::Assistant {
            // Blocks in the order they happened: reasoning, text, a tool
            // call and its result, more text.
            out.push_str(&render_assistant_blocks(&message.blocks, show_thinking));
        } else {
            let text = message.text();
            if !text.trim().is_empty() {
                for line in text.trim().lines() {
                    out.push_str("  ");
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }
        if !message.images().is_empty() {
            out.push_str(&format!(
                "  [{} image attachment{}]\n",
                message.images().len(),
                if message.images().len() == 1 { "" } else { "s" }
            ));
        }

        if let Some(error) = &message.error {
            out.push_str(&format!("  {}\n", output::red(&format!("! {error}"))));
        }

        if message.role == Role::Assistant {
            let model = message
                .model
                .as_deref()
                .map(agent::resolve_model)
                .unwrap_or_else(|| agent::resolve_model(&settings.default_model));
            let window = agent::context_window(settings, &model);
            if let Some(usage) = message.usage {
                let cost = model
                    .estimate_cost(&usage)
                    .map(|cost| format!(" · ${cost:.4}"))
                    .unwrap_or_default();
                out.push_str(&format!(
                    "  {}\n",
                    output::dim(&format!(
                        "{} / {} context · {} in / {} out{cost}",
                        format_tokens_exact(usage.total_tokens()),
                        format_tokens_exact(u64::from(window)),
                        format_tokens_exact(u64::from(usage.input_tokens)),
                        format_tokens_exact(u64::from(usage.output_tokens))
                    ))
                ));
            } else {
                out.push_str(&format!(
                    "  {}\n",
                    output::dim(&format!(
                        "{} tokens · {} context",
                        format_tokens_exact(estimate_message_tokens(message)),
                        format_tokens_exact(u64::from(window))
                    ))
                ));
            }
        }
    }
    out
}

// MARK: Local model readiness

/// Ensure a selected model can actually serve a request.
///
/// Bundled downloads and `ollama pull` are strictly opt-in. A missing cloud key
/// is reported before a request is attempted, matching the desktop's preflight.
pub async fn ensure_model_ready(
    ctx: &mut CliContext,
    model: &ModelSelection,
    assume_yes: bool,
) -> Result<(), CliError> {
    if let Some(variant) = bundled::BundledVariant::from_model_slug(&model.slug) {
        let running = bundled::probe_running_variant(variant).await;
        let need_download = !bundled::downloaded(variant);
        let need_server = bundled::llama_server_path().is_none();
        if !running && (need_download || need_server) {
            if need_download {
                eprintln!("Bundled model not downloaded: {}", variant.display_name());
                eprintln!("  {}", variant.gguf_url());
            }
            if need_server {
                eprintln!("A llama.cpp llama-server build will also be downloaded.");
            }
            if !output::confirm_stderr(
                "Download the bundled model now? This is a large network transfer.",
                assume_yes,
            ) {
                return Err(output::cancelled().into());
            }
        }
        prepare_bundled(ctx, variant, ctx.settings().bundled_context_size).await?;
        return Ok(());
    }

    if model.provider == Provider::Ollama {
        commands::ensure_ollama(ctx).await?;
        let tag = model.api_id.as_str();
        let installed = local::list_models_api(&ctx.settings().ollama_base_url)
            .await
            .unwrap_or_else(|_| local::installed_ollama_models());
        if !installed.iter().any(|name| same_ollama_model(name, tag)) {
            let label = local::curated(tag)
                .map(|model| format!("{} ({})", model.name, model.license))
                .unwrap_or_else(|| tag.to_owned());
            if !output::confirm_stderr(
                &format!("Ollama model {label} is not installed. Download it now?"),
                assume_yes,
            ) {
                return Err(output::cancelled().into());
            }
            local::pull(tag)?;
        }
        // Remembering which local model is in use is runtime bookkeeping shared
        // with the desktop app; it writes only this key.
        if ctx.settings().ollama_model != tag {
            ctx.persist(|settings| {
                tag.clone_into(&mut settings.ollama_model);
                Ok(())
            })?;
        }
        return Ok(());
    }

    if model.provider == Provider::OpenAiCompatible {
        if ctx.settings().local_model != model.api_id {
            ctx.persist(|settings| {
                settings.local_model.clone_from(&model.api_id);
                Ok(())
            })?;
        }
        return Ok(());
    }

    if model.provider.requires_api_key() && keys::resolve(model.provider).is_none() {
        return Err(CliError::auth(format!(
            "No {} API key is configured. Run `relay-cli keys set {}` or set {}.",
            model.provider.label(),
            model.provider.id(),
            model.provider.env_keys().join(" or ")
        )));
    }
    Ok(())
}

fn same_ollama_model(name: &str, tag: &str) -> bool {
    name == tag
        || name
            .strip_prefix(tag)
            .is_some_and(|rest| rest.starts_with(':'))
        || (!tag.contains(':') && name == format!("{tag}:latest").as_str())
}

/// Start (or reuse) the bundled llama-server and point settings at it.
pub async fn prepare_bundled(
    ctx: &mut CliContext,
    variant: bundled::BundledVariant,
    context_size: u32,
) -> Result<(), String> {
    if bundled::probe_running_variant(variant).await {
        apply_bundled_settings(ctx, variant)?;
        return Ok(());
    }

    let watch = ctx.bundled.clone();
    let progress = tokio::spawn(async move {
        let mut last = String::new();
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            let status = match watch.lock().map(|state| state.status()) {
                Ok(status) => status,
                Err(_) => break,
            };
            if status.ready || status.error.is_some() {
                break;
            }
            let message = match status.progress {
                Some(progress) => format!("{} ({}%)", status.message, progress),
                None => status.message.clone(),
            };
            if !message.is_empty() && message != last {
                eprintln!("{message}");
                last = message;
            }
        }
    });

    bundled::ensure_ready(ctx.bundled.clone(), variant, context_size).await;
    progress.abort();

    let status = ctx
        .bundled
        .lock()
        .map(|state| state.status())
        .unwrap_or_default();
    if !status.ready {
        return Err(status
            .error
            .or_else(|| (!status.message.is_empty()).then_some(status.message))
            .unwrap_or_else(|| "the bundled model did not become ready".to_owned()));
    }
    apply_bundled_settings(ctx, variant)?;
    Ok(())
}

fn apply_bundled_settings(
    ctx: &mut CliContext,
    variant: bundled::BundledVariant,
) -> Result<(), String> {
    // Points the local endpoint at the running llama-server; only these keys.
    ctx.persist(|settings| {
        settings.local_base_url = bundled::endpoint();
        variant.id().clone_into(&mut settings.local_model);
        variant.id().clone_into(&mut settings.bundled_model_variant);
        Ok(())
    })
    .map_err(String::from)
}

/// Arguments of `/memory add`: optional leading flags, then the text.
struct MemoryAdd {
    text: String,
    workspace: bool,
    pin: bool,
    kind: relay_core::MemoryKind,
}

const MEMORY_ADD_USAGE: &str =
    "Usage: /memory add [--workspace] [--pin] [--kind preference|fact|project|note] <text>";

fn parse_memory_add(argument: &str) -> Result<MemoryAdd, String> {
    let mut add = MemoryAdd {
        text: String::new(),
        workspace: false,
        pin: false,
        kind: relay_core::MemoryKind::default(),
    };
    let mut rest = argument.trim();
    loop {
        let (word, tail) = match rest.split_once(char::is_whitespace) {
            Some((word, tail)) => (word, tail.trim_start()),
            None => (rest, ""),
        };
        match word {
            "--workspace" | "-w" => add.workspace = true,
            "--pin" => add.pin = true,
            "--kind" => {
                let (kind, tail) = match tail.split_once(char::is_whitespace) {
                    Some((kind, tail)) => (kind, tail.trim_start()),
                    None => (tail, ""),
                };
                add.kind = kind.parse().map_err(|_| MEMORY_ADD_USAGE.to_owned())?;
                rest = tail;
                continue;
            }
            _ => break,
        }
        rest = tail;
    }
    if rest.is_empty() {
        return Err(MEMORY_ADD_USAGE.to_owned());
    }
    add.text = rest.to_owned();
    Ok(add)
}

// MARK: Memory summaries

/// Run a cross-session summary now or only when one is due.
pub async fn summarize_memory(ctx: &mut CliContext, force: bool) -> Result<(), String> {
    let mut bundled_endpoint = if bundled::probe_running().await {
        Some(bundled::endpoint())
    } else {
        None
    };

    let variant = bundled::BundledVariant::from_id(&ctx.settings().bundled_model_variant)
        .or_else(|| bundled::BundledVariant::from_model_slug(&ctx.settings().local_model))
        .unwrap_or(bundled::DEFAULT_VARIANT);
    let wants_bundled = bundled::BundledVariant::from_model_slug(&ctx.settings().default_model)
        .is_some()
        || bundled::BundledVariant::from_id(&ctx.settings().local_model).is_some();

    if bundled_endpoint.is_none() && wants_bundled && bundled::downloaded(variant) {
        prepare_bundled(ctx, variant, ctx.settings().bundled_context_size).await?;
        bundled_endpoint = Some(bundled::endpoint());
    }

    if bundled_endpoint.is_none()
        && ctx.settings().local_model.trim().is_empty()
        && !ctx.settings().ollama_model.trim().is_empty()
    {
        commands::ensure_ollama(ctx).await?;
    }

    let Some((endpoint, model)) =
        memory::configured_endpoint(ctx.settings(), bundled_endpoint.as_deref())
    else {
        return Err(
            "No local model is configured for summaries. Select an Ollama model or run `relay-cli bundled prepare`."
                .to_owned(),
        );
    };
    let summary = memory::maybe_summarize(&ctx.store, Some(&endpoint), &model, force).await?;
    match summary {
        Some(summary) => println!("{summary}"),
        None if force => println!("No conversation history to summarize."),
        None => println!("No summary is due yet (the interval is 10 hours)."),
    }
    Ok(())
}

fn spawn_auto_summary(ctx: &CliContext) {
    if !memory::due(ctx.settings()) {
        return;
    }
    let bundled_endpoint = ctx.bundled.lock().ok().and_then(|state| {
        let status = state.status();
        status.ready.then_some(status.endpoint).flatten()
    });
    let Some((endpoint, model)) =
        memory::configured_endpoint(ctx.settings(), bundled_endpoint.as_deref())
    else {
        return;
    };
    let store = ctx.store.clone();
    ctx.runtime.spawn(async move {
        let _ = memory::maybe_summarize(&store, Some(&endpoint), &model, false).await;
    });
}

#[cfg(test)]
mod json_error_tests {
    use super::*;

    #[test]
    fn preflight_failure_uses_the_result_shape() {
        let options = ChatOptions {
            model: Some("some-model".to_owned()),
            json: true,
            ..ChatOptions::default()
        };
        let value = json_error("No API key configured", &options);
        let object = value.as_object().unwrap_or_else(|| panic!("object"));
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        let mut expected = vec![
            "conversation_id",
            "title",
            "model",
            "context_window",
            "generation",
            "text",
            "thinking",
            "usage",
            "cost_usd",
            "error",
            "cancelled",
        ];
        expected.sort_unstable();
        assert_eq!(keys, expected);
        assert_eq!(value["error"], "No API key configured");
        assert_eq!(value["model"], "some-model");
        assert_eq!(value["text"], "");
        assert_eq!(value["cancelled"], false);
        assert!(value["usage"].is_null());
    }
}

#[cfg(test)]
mod clear_on_start_tests {
    use super::should_clear_on_start as decide;

    #[test]
    fn clears_only_on_a_full_terminal_with_no_opt_out() {
        assert!(decide(true, true, false, None, true));
        assert!(decide(true, true, false, Some("0"), true));
        assert!(decide(true, true, false, Some(""), true));
    }

    #[test]
    fn piped_input_or_output_never_clears() {
        assert!(!decide(false, true, false, None, true));
        assert!(!decide(true, false, false, None, true));
        assert!(!decide(false, false, false, None, true));
    }

    #[test]
    fn flag_env_and_setting_each_opt_out() {
        assert!(!decide(true, true, true, None, true));
        assert!(!decide(true, true, false, Some("1"), true));
        assert!(!decide(true, true, false, None, false));
    }
}

#[cfg(test)]
mod save_and_exit_tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]
    use super::*;
    use crate::commands::tests::test_context;

    fn stored(ctx: &CliContext) -> AppSettings {
        ctx.store.load_settings().expect("load")
    }

    fn options() -> ChatOptions {
        ChatOptions {
            approval: Some(ToolApproval::All),
            temperature: Some(0.1),
            agent_mode: Some(AgentMode::Build),
            instructions: Some("terse".to_owned()),
            show_thinking: Some(false),
            ..ChatOptions::default()
        }
    }

    #[test]
    fn deprecated_mode_chat_acts_as_plan_for_this_run_only() {
        let (mut ctx, _runtime) = test_context();
        ctx.persist(|settings| {
            settings.agent_mode = AgentMode::Build;
            Ok(())
        })
        .expect("build");
        let chat = ChatOptions {
            deprecated_mode: Some("chat".to_owned()),
            ..ChatOptions::default()
        };
        apply_options(&mut ctx, &chat).expect("apply");
        assert_eq!(ctx.settings().agent_mode, AgentMode::Plan);
        assert_eq!(stored(&ctx).agent_mode, AgentMode::Build);
    }

    #[test]
    fn deprecated_mode_chat_with_save_persists_plan() {
        let (mut ctx, _runtime) = test_context();
        ctx.persist(|settings| {
            settings.agent_mode = AgentMode::Build;
            Ok(())
        })
        .expect("build");
        let chat = ChatOptions {
            deprecated_mode: Some("chat".to_owned()),
            save: true,
            ..ChatOptions::default()
        };
        apply_options(&mut ctx, &chat).expect("apply");
        assert_eq!(stored(&ctx).agent_mode, AgentMode::Plan);
    }

    #[test]
    fn deprecated_mode_work_and_explicit_flags() {
        let (mut ctx, _runtime) = test_context();
        ctx.persist(|settings| {
            settings.agent_mode = AgentMode::Build;
            Ok(())
        })
        .expect("build");
        let work = ChatOptions {
            deprecated_mode: Some("work".to_owned()),
            ..ChatOptions::default()
        };
        apply_options(&mut ctx, &work).expect("apply");
        assert_eq!(ctx.settings().agent_mode, AgentMode::Build);
        // An explicit --build wins over the deprecated --mode chat.
        let both = ChatOptions {
            deprecated_mode: Some("chat".to_owned()),
            agent_mode: Some(AgentMode::Build),
            ..ChatOptions::default()
        };
        apply_options(&mut ctx, &both).expect("apply");
        assert_eq!(ctx.settings().agent_mode, AgentMode::Build);
    }

    #[test]
    fn options_are_per_run_by_default() {
        let (mut ctx, _runtime) = test_context();
        apply_options(&mut ctx, &options()).expect("apply");
        assert_eq!(ctx.settings().tool_approval, ToolApproval::All);
        assert_eq!(ctx.settings().agent_mode, AgentMode::Build);
        assert_eq!(ctx.settings().custom_instructions, "terse");
        assert!(!ctx.settings().show_thinking);
        assert_eq!(stored(&ctx), AppSettings::default());
        // A later unrelated save does not bake them in either.
        ctx.persist(|settings| {
            settings.send_on_enter = false;
            Ok(())
        })
        .expect("persist");
        let saved = stored(&ctx);
        assert_eq!(saved.tool_approval, AppSettings::default().tool_approval);
        assert!(!saved.send_on_enter);
    }

    #[test]
    fn save_flag_stores_the_options() {
        let (mut ctx, _runtime) = test_context();
        let options = ChatOptions {
            save: true,
            ..options()
        };
        apply_options(&mut ctx, &options).expect("apply");
        let saved = stored(&ctx);
        assert_eq!(saved.tool_approval, ToolApproval::All);
        assert_eq!(saved.agent_mode, AgentMode::Build);
        assert_eq!(saved.custom_instructions, "terse");
        assert!(!saved.show_thinking);
        assert!((saved.temperature - 0.1).abs() < 1e-9);
    }

    #[test]
    fn unknown_model_and_preset_options_are_not_found() {
        let (mut ctx, _runtime) = test_context();
        let model = ChatOptions {
            model: Some("no-such-model".to_owned()),
            ..ChatOptions::default()
        };
        assert_eq!(
            apply_options(&mut ctx, &model).expect_err("fails").kind,
            ErrorKind::NotFound
        );
        let preset = ChatOptions {
            preset: Some("no-such-preset".to_owned()),
            ..ChatOptions::default()
        };
        assert_eq!(
            apply_options(&mut ctx, &preset).expect_err("fails").kind,
            ErrorKind::NotFound
        );
        assert_eq!(stored(&ctx), AppSettings::default());
    }

    #[test]
    fn slash_session_scope_and_save_use_the_same_primitives() {
        let (mut ctx, _runtime) = test_context();
        let (rest, save) = crate::slash::split_save("all");
        assert_eq!((rest, save), ("all", false));
        ctx.apply_changes(
            vec![Change::Approval(commands::parse_approval(rest).unwrap())],
            save,
        )
        .expect("session");
        assert_eq!(ctx.settings().tool_approval, ToolApproval::All);
        assert_eq!(stored(&ctx), AppSettings::default());

        let (rest, save) = crate::slash::split_save("non-destructive --save");
        assert!(save);
        ctx.apply_changes(
            vec![Change::Approval(commands::parse_approval(rest).unwrap())],
            save,
        )
        .expect("saved");
        assert_eq!(stored(&ctx).tool_approval, ToolApproval::NonDestructive);
        assert_eq!(ctx.settings().tool_approval, ToolApproval::NonDestructive);
    }

    fn ephemeral_session(ctx: &CliContext, ephemeral: bool) -> ChatSession {
        let mut session = open_session(
            ctx,
            &ChatOptions {
                no_save: ephemeral,
                ..ChatOptions::default()
            },
            true,
        )
        .expect("session");
        session.show_thinking = false;
        session
    }

    fn finished_reply(text: &str) -> FinishedTurn {
        let mut acc = TurnAccumulator::new("m", Provider::Anthropic);
        acc.apply(&relay_providers::StreamEvent::Text(text.to_owned()));
        acc.finish(TurnOutcome::default())
    }

    #[test]
    fn empty_turns_are_not_recorded() {
        let (mut ctx, _runtime) = test_context();
        let mut session = ephemeral_session(&ctx, false);
        record_user_message(&mut ctx, &mut session, ChatMessage::user("hello")).expect("user");
        let nothing = TurnAccumulator::new("m", Provider::Anthropic).finish(TurnOutcome::default());
        record_finished_turn(&mut ctx, &mut session, nothing).expect("record");
        assert_eq!(session.messages.len(), 1);
        assert_eq!(ctx.store.stats().expect("stats").messages, 1);
    }

    #[test]
    fn no_save_never_touches_the_store() {
        let (mut ctx, _runtime) = test_context();
        let mut session = ephemeral_session(&ctx, true);
        assert!(session.ephemeral);
        record_user_message(
            &mut ctx,
            &mut session,
            ChatMessage::user_blocks(vec![ContentBlock::text("hello")]),
        )
        .expect("user");
        record_finished_turn(&mut ctx, &mut session, finished_reply("hi")).expect("assistant");
        assert_eq!(session.messages.len(), 2);
        assert!(session.conversation_id.is_none());
        assert!(ctx.store.list_conversations().expect("list").is_empty());
        assert_eq!(ctx.store.stats().expect("stats").messages, 0);
    }

    #[test]
    fn memory_undo_reverses_the_last_agent_change() {
        let (mut ctx, runtime) = test_context();
        let mut session = ephemeral_session(&ctx, false);
        let Err(err) = runtime.block_on(run_slash(&mut ctx, &mut session, "/memory undo")) else {
            panic!("nothing to undo yet");
        };
        assert!(err.contains("No memory change"), "{err}");

        let saved = memory::run_memory_tool(
            &ctx.store,
            None,
            "memory_save",
            &serde_json::json!({"content": "likes tea"}),
        )
        .expect("save");
        let change = saved.change.expect("change");
        ctx.last_memory_undo = Some(change.undo);
        assert!(ctx.store.get_memory(&change.id).expect("get").is_some());

        runtime
            .block_on(run_slash(&mut ctx, &mut session, "/memory undo"))
            .expect("undo");
        assert!(ctx.store.get_memory(&change.id).expect("get").is_none());
        assert!(ctx.last_memory_undo.is_none());
    }

    #[test]
    fn no_save_neither_reads_nor_touches_memory() {
        let (ctx, _runtime) = test_context();
        let memory = ctx
            .store
            .add_memory(relay_store::NewMemory::new("likes tea"))
            .expect("add");

        let ephemeral = ephemeral_session(&ctx, true);
        let none = injected_memories(&ctx, &ephemeral, None);
        assert!(none.is_empty());
        memory::touch_injected(&ctx.store, &none);
        let stored = ctx.store.get_memory(&memory.id).expect("get").expect("row");
        assert_eq!(stored.last_used_at, None);

        let saved = ephemeral_session(&ctx, false);
        let some = injected_memories(&ctx, &saved, None);
        assert_eq!(some.len(), 1);
        memory::touch_injected(&ctx.store, &some);
        let stored = ctx.store.get_memory(&memory.id).expect("get").expect("row");
        assert!(stored.last_used_at.is_some());
    }

    #[test]
    fn memory_add_arguments_parse_flags_then_text() {
        let add = parse_memory_add("likes tea").expect("plain");
        assert_eq!(add.text, "likes tea");
        assert!(!add.workspace && !add.pin);
        assert_eq!(add.kind, relay_core::MemoryKind::Note);
        let add = parse_memory_add("--pin -w --kind fact  lives in Budapest").expect("flags");
        assert_eq!(add.text, "lives in Budapest");
        assert!(add.workspace && add.pin);
        assert_eq!(add.kind, relay_core::MemoryKind::Fact);
        assert!(parse_memory_add("").is_err());
        assert!(parse_memory_add("--pin").is_err());
        assert!(parse_memory_add("--kind bogus text").is_err());
    }

    #[test]
    fn saving_is_the_default_for_one_shots() {
        let (mut ctx, _runtime) = test_context();
        let mut session = ephemeral_session(&ctx, false);
        assert!(!session.ephemeral);
        record_user_message(
            &mut ctx,
            &mut session,
            ChatMessage::user_blocks(vec![ContentBlock::text("hello")]),
        )
        .expect("user");
        record_finished_turn(&mut ctx, &mut session, finished_reply("hi")).expect("assistant");
        assert!(session.conversation_id.is_some());
        assert_eq!(ctx.store.list_conversations().expect("list").len(), 1);
        assert_eq!(ctx.store.stats().expect("stats").messages, 2);
    }

    #[test]
    fn no_save_option_rules() {
        let base = ChatOptions {
            no_save: true,
            ..ChatOptions::default()
        };
        assert!(check_options(&base, false).is_ok());
        let with_session = ChatOptions {
            session: Some("last".to_owned()),
            ..base.clone()
        };
        assert!(check_options(&with_session, false).is_err());
        let with_save = ChatOptions {
            save: true,
            ..base.clone()
        };
        assert!(check_options(&with_save, false).is_err());
        // The REPL always keeps its history.
        assert!(check_options(&base, true).is_err());
        assert!(check_options(&ChatOptions::default(), true).is_ok());
        let (mut ctx, runtime) = test_context();
        let error = runtime
            .block_on(run_chat(&mut ctx, base))
            .expect_err("repl rejects --no-save");
        assert_eq!(error.kind, ErrorKind::Usage);
    }

    fn report(error: Option<&str>, cancelled: bool) -> TurnReport {
        TurnReport {
            text: String::new(),
            thinking: String::new(),
            usage: None,
            cost: None,
            error: error.map(str::to_owned),
            cancelled,
        }
    }

    #[test]
    fn one_shot_outcomes_map_to_exit_codes() {
        assert!(one_shot_outcome(&report(None, false)).is_none());
        let cancelled = one_shot_outcome(&report(None, true)).expect("cancelled");
        assert_eq!(cancelled.exit_code(), 130);
        assert!(cancelled.message.is_empty());
        let provider = one_shot_outcome(&report(
            Some("Anthropic returned HTTP 529: overloaded"),
            false,
        ))
        .expect("provider");
        assert_eq!(provider.exit_code(), 4);
        assert_eq!(provider.message, "Anthropic returned HTTP 529: overloaded");
        let auth = one_shot_outcome(&report(Some("OpenAI returned HTTP 401: bad key"), false))
            .expect("auth");
        assert_eq!(auth.exit_code(), 3);
        let other = one_shot_outcome(&report(Some("could not save the response: x"), false))
            .expect("other");
        assert_eq!(other.exit_code(), 1);
    }

    fn attachment_files(count: usize) -> (tempfile::TempDir, Vec<std::path::PathBuf>) {
        let dir = tempfile::tempdir().expect("dir");
        let paths = (0..count)
            .map(|index| {
                let path = dir.path().join(format!("note{index}.txt"));
                std::fs::write(&path, format!("note {index}")).expect("write");
                path
            })
            .collect();
        (dir, paths)
    }

    #[test]
    fn attachment_cap_is_enforced_for_options() {
        let (_dir, paths) = attachment_files(MAX_ATTACHMENTS + 1);
        let at_cap = ChatOptions {
            files: paths[..MAX_ATTACHMENTS].to_vec(),
            ..ChatOptions::default()
        };
        assert!(check_options(&at_cap, false).is_ok());
        // --image and --file count together.
        let over = ChatOptions {
            images: paths[..1].to_vec(),
            files: paths[1..].to_vec(),
            ..ChatOptions::default()
        };
        let error = check_options(&over, false).expect_err("too many");
        assert!(error.contains("too many attachments"), "{error}");
        assert!(error.contains('9'), "{error}");
    }

    #[test]
    fn new_sessions_attach_option_files_and_skip_unreadable_ones() {
        let (_dir, mut paths) = attachment_files(2);
        paths.push(paths[0].with_file_name("missing.txt"));
        let (ctx, _runtime) = test_context();
        let session = open_session(
            &ctx,
            &ChatOptions {
                files: paths,
                ..ChatOptions::default()
            },
            true,
        )
        .expect("session");
        assert_eq!(session.pending_attachments.len(), 2);
    }

    #[test]
    fn resumed_sessions_keep_option_attachments_for_the_next_message() {
        let (_dir, paths) = attachment_files(2);
        let (mut ctx, _runtime) = test_context();
        let id = ctx
            .store
            .create_conversation(&AppSettings::default().default_model)
            .expect("conversation");
        let options = ChatOptions {
            session: Some(id.clone()),
            images: paths[..1].to_vec(),
            files: paths[1..].to_vec(),
            ..ChatOptions::default()
        };
        let mut session = open_session(&ctx, &options, true).expect("resume");
        assert_eq!(session.conversation_id.as_deref(), Some(id.as_str()));
        assert_eq!(session.pending_attachments.len(), 2);

        // The same holds when the interactive chat resumes the latest session.
        let latest = open_session(
            &ctx,
            &ChatOptions {
                files: paths.clone(),
                ..ChatOptions::default()
            },
            false,
        )
        .expect("latest");
        assert_eq!(latest.conversation_id.as_deref(), Some(id.as_str()));
        assert_eq!(latest.pending_attachments.len(), 2);

        // /image shares the cap with the options.
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let (_more_dir, more) = attachment_files(MAX_ATTACHMENTS);
        let mut results = Vec::new();
        for path in &more {
            let line = format!("/image {}", path.display());
            results.push(runtime.block_on(run_slash(&mut ctx, &mut session, &line)));
        }
        let accepted = results.iter().filter(|result| result.is_ok()).count();
        assert_eq!(accepted, MAX_ATTACHMENTS - 2);
        let error = results
            .last()
            .expect("result")
            .as_ref()
            .err()
            .expect("full");
        assert!(error.contains("too many attachments"), "{error}");
        assert_eq!(session.pending_attachments.len(), MAX_ATTACHMENTS);
    }
}

#[cfg(test)]
mod tool_result_line_tests {
    use super::*;

    #[test]
    fn failed_tools_get_a_cross_and_successes_a_check() {
        let ok = tool_result_line("read_file", "contents", false);
        assert!(ok.contains('✓') && !ok.contains('✗'), "{ok}");
        let failed = tool_result_line("run_command", "error: denied by user", true);
        assert!(failed.contains('✗') && !failed.contains('✓'), "{failed}");
        assert!(failed.contains("run_command") && failed.contains("denied by user"));
    }
}

#[cfg(test)]
mod assistant_block_render_tests {
    #![allow(clippy::expect_used)]
    use super::*;

    fn tool_use() -> ContentBlock {
        ContentBlock::ToolUse {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: serde_json::json!({"path": "a.txt"}),
        }
    }

    fn tool_result() -> ContentBlock {
        ContentBlock::ToolResult {
            id: "c1".into(),
            output: "error: no such file".into(),
            is_error: true,
        }
    }

    #[test]
    fn tool_lines_sit_between_the_text_parts() {
        let blocks = vec![
            ContentBlock::text("Checking first."),
            tool_use(),
            tool_result(),
            ContentBlock::text("It is missing."),
        ];
        let out = render_assistant_blocks(&blocks, false);
        let first = out.find("Checking first.").expect("first part");
        let call = out.find("read_file").expect("tool call");
        let result = out.find("no such file").expect("tool result");
        let second = out.find("It is missing.").expect("second part");
        assert!(first < call && call < result && result < second, "{out}");
    }

    #[test]
    fn adjacent_text_parts_are_separate_paragraphs() {
        let blocks = vec![
            ContentBlock::text("One."),
            ContentBlock::thinking("hidden", "claude"),
            ContentBlock::text("Two."),
        ];
        let out = render_assistant_blocks(&blocks, false);
        assert!(!out.contains("hidden"));
        let one = out.find("One.").expect("one");
        let two = out.find("Two.").expect("two");
        assert!(out[one..two].contains("\n\n"), "{out:?}");
    }

    #[test]
    fn a_legacy_single_block_renders_unchanged() {
        let blocks = vec![ContentBlock::text("Just text.")];
        assert_eq!(
            render_assistant_blocks(&blocks, true),
            output::render_markdown("Just text.")
        );
    }

    #[test]
    fn reasoning_shows_in_place_only_when_enabled() {
        let blocks = vec![
            ContentBlock::thinking("plan it", "claude"),
            ContentBlock::text("Answer."),
        ];
        let shown = render_assistant_blocks(&blocks, true);
        assert!(shown.find("plan it").expect("reasoning") < shown.find("Answer.").expect("text"));
        assert!(!render_assistant_blocks(&blocks, false).contains("plan it"));
    }
}

#[cfg(test)]
mod workspace_tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]
    use super::*;
    use crate::approvals::Scope;
    use crate::commands::tests::test_context;
    use crate::error::ErrorKind;

    fn canonical(path: &std::path::Path) -> std::path::PathBuf {
        std::fs::canonicalize(path).expect("canonical")
    }

    fn session(ctx: &CliContext) -> ChatSession {
        open_session(ctx, &ChatOptions::default(), true).expect("session")
    }

    fn root_of(ctx: &CliContext) -> std::path::PathBuf {
        ctx.workspace
            .as_ref()
            .expect("workspace")
            .root()
            .to_path_buf()
    }

    #[test]
    fn new_conversations_record_the_root_but_resumed_ones_keep_theirs() {
        let dir = tempfile::tempdir().expect("dir");
        let other = tempfile::tempdir().expect("other");
        let (mut ctx, _runtime) = test_context();
        ctx.workspace = relay_core::Workspace::new(dir.path()).ok();
        let mut fresh = session(&ctx);
        ensure_conversation(&mut ctx, &mut fresh).expect("create");
        let id = fresh.conversation_id.clone().expect("id");
        assert_eq!(
            ctx.store.conversation(&id).expect("summary").workspace,
            Some(canonical(dir.path()).to_string_lossy().into_owned())
        );

        // Resuming under a different root leaves the stored folder alone.
        ctx.workspace = relay_core::Workspace::new(other.path()).ok();
        let mut resumed = open_session(
            &ctx,
            &ChatOptions {
                session: Some(id.clone()),
                ..ChatOptions::default()
            },
            true,
        )
        .expect("resume");
        ensure_conversation(&mut ctx, &mut resumed).expect("noop");
        assert_eq!(
            ctx.store.conversation(&id).expect("summary").workspace,
            Some(canonical(dir.path()).to_string_lossy().into_owned())
        );
    }

    #[test]
    fn option_sets_the_context_workspace() {
        let dir = tempfile::tempdir().expect("dir");
        let (mut ctx, _runtime) = test_context();
        let options = ChatOptions {
            workspace: Some(dir.path().to_path_buf()),
            ..ChatOptions::default()
        };
        apply_options(&mut ctx, &options).expect("apply");
        assert_eq!(root_of(&ctx), canonical(dir.path()));
    }

    #[test]
    fn no_option_keeps_the_startup_workspace() {
        let (mut ctx, _runtime) = test_context();
        let before = ctx.workspace.clone();
        apply_options(&mut ctx, &ChatOptions::default()).expect("apply");
        assert_eq!(ctx.workspace, before);
    }

    #[test]
    fn bad_workspace_is_a_usage_error() {
        let dir = tempfile::tempdir().expect("dir");
        let file = dir.path().join("file.txt");
        std::fs::write(&file, "x").expect("write");
        let (mut ctx, _runtime) = test_context();
        let before = ctx.workspace.clone();
        for bad in [dir.path().join("missing"), file] {
            let options = ChatOptions {
                workspace: Some(bad),
                ..ChatOptions::default()
            };
            let error = apply_options(&mut ctx, &options).expect_err("bad dir");
            assert_eq!(error.kind, ErrorKind::Usage);
            assert_eq!(error.exit_code(), 2);
            assert!(error.message.contains("workspace"), "{}", error.message);
        }
        assert_eq!(ctx.workspace, before);
    }

    #[test]
    fn slash_workspace_shows_and_switches() {
        let dir = tempfile::tempdir().expect("dir");
        let nested = dir.path().join("nested");
        std::fs::create_dir(&nested).expect("mkdir");
        let (mut ctx, runtime) = test_context();
        let mut session = session(&ctx);
        ctx.workspace = Some(relay_core::Workspace::new(dir.path()).expect("ws"));

        // No argument: nothing changes.
        runtime
            .block_on(run_slash(&mut ctx, &mut session, "/workspace"))
            .expect("show");
        assert_eq!(root_of(&ctx), canonical(dir.path()));

        // A relative directory resolves against the current root.
        runtime
            .block_on(run_slash(&mut ctx, &mut session, "/workspace nested"))
            .expect("switch");
        assert_eq!(root_of(&ctx), canonical(&nested));

        // ".." goes back up.
        runtime
            .block_on(run_slash(&mut ctx, &mut session, "/workspace .."))
            .expect("up");
        assert_eq!(root_of(&ctx), canonical(dir.path()));
    }

    #[test]
    fn slash_workspace_rejects_bad_directories_and_keeps_the_old_root() {
        let dir = tempfile::tempdir().expect("dir");
        let file = dir.path().join("f.txt");
        std::fs::write(&file, "x").expect("write");
        let (mut ctx, runtime) = test_context();
        let mut session = session(&ctx);
        ctx.workspace = Some(relay_core::Workspace::new(dir.path()).expect("ws"));
        ctx.allowances.grant(Scope::Path {
            tool: "write_file".to_owned(),
            path: "a.txt".to_owned(),
        });

        for bad in ["/workspace does-not-exist", "/workspace f.txt"] {
            let error = runtime
                .block_on(run_slash(&mut ctx, &mut session, bad))
                .err()
                .expect("error");
            assert!(error.contains("workspace"), "{error}");
        }
        assert_eq!(root_of(&ctx), canonical(dir.path()));
        // A failed switch keeps the allowances too.
        assert_eq!(ctx.allowances.describe().len(), 1);
    }

    #[test]
    fn switching_clears_path_allowances_only() {
        let dir = tempfile::tempdir().expect("dir");
        let other = tempfile::tempdir().expect("other");
        let (mut ctx, runtime) = test_context();
        let mut session = session(&ctx);
        ctx.workspace = Some(relay_core::Workspace::new(dir.path()).expect("ws"));
        ctx.allowances.grant(Scope::Path {
            tool: "write_file".to_owned(),
            path: "a.txt".to_owned(),
        });
        ctx.allowances.grant(Scope::Tool("read_file".to_owned()));
        ctx.allowances.grant(Scope::Command("ls".to_owned()));

        let line = format!("/workspace {}", other.path().display());
        runtime
            .block_on(run_slash(&mut ctx, &mut session, &line))
            .expect("switch");
        assert_eq!(root_of(&ctx), canonical(other.path()));
        let left = ctx.allowances.describe();
        assert_eq!(left.len(), 2, "{left:?}");
        assert!(left.iter().all(|entry| !entry.contains("write_file")));
    }

    #[test]
    fn tilde_expands_to_the_home_directory() {
        let Some(home) = relay_core::platform::home_dir().filter(|h| h.is_dir()) else {
            return;
        };
        let workspace = resolve_workspace_dir(std::path::Path::new("~"), None).expect("home");
        assert_eq!(workspace.root(), canonical(&home));
    }
}
