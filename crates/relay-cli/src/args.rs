//! Command-line parsing and help text, built on clap (derive).
//!
//! The clap types in this module only describe the command line. They are
//! converted into the plain [`Command`] enum that `commands::dispatch` runs, so
//! the rest of the crate never sees clap.
//!
//! A bare prompt (`relay-cli explain this codebase`) is supported through clap's
//! external-subcommand capture plus [`classify_bare_words`], which separates a
//! prompt from a mistyped subcommand.

use std::io::{IsTerminal as _, Read as _};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::error::ErrorKind;
use clap::{Args, CommandFactory as _, FromArgMatches as _, Parser, Subcommand, ValueEnum};
use clap_complete::Shell;
use relay_core::{AgentMode, MemoryKind, ReasoningEffort, ToolApproval};

use crate::chat::ChatOptions;

/// A fully parsed invocation, ready for `commands::dispatch`.
#[derive(Debug, Clone)]
pub enum Command {
    Chat(ChatOptions),
    Prompt(ChatOptions, String),
    Sessions(SessionsCommand),
    Models {
        json: bool,
    },
    Model {
        slug: Option<String>,
    },
    Settings(SettingsCommand),
    Keys(KeysCommand),
    Presets(PresetsCommand),
    Memory(MemoryCommand),
    /// `prompt show`: print the system prompt a turn started now would send.
    ShowPrompt {
        mode: Option<AgentMode>,
        model: Option<String>,
        workspace: Option<PathBuf>,
    },
    Mcp(McpCommand),
    Bundled(BundledCommand),
    Ollama(OllamaCommand),
    Web {
        query: String,
        json: bool,
    },
    Fetch {
        url: String,
    },
    Shell,
    Completions {
        shell: Shell,
    },
    Clear,
    Status {
        json: bool,
    },
    About {
        json: bool,
    },
    /// `help [topic...]`: the path of subcommand names to describe.
    Help(Vec<String>),
    Version,
}

#[derive(Debug, Clone)]
pub enum SessionsCommand {
    List {
        archived: bool,
        json: bool,
        limit: Option<usize>,
    },
    Search {
        query: String,
        json: bool,
    },
    Show {
        id: String,
        json: bool,
        thinking: bool,
    },
    New {
        model: Option<String>,
    },
    Rename {
        id: String,
        title: String,
    },
    Pin {
        id: String,
        pinned: bool,
    },
    Archive {
        id: String,
        archived: bool,
    },
    Model {
        id: String,
        slug: String,
    },
    Delete {
        ids: Vec<String>,
        all: bool,
        yes: bool,
    },
    Export {
        id: Option<String>,
        all: bool,
        output: Option<PathBuf>,
        copy: bool,
    },
}

#[derive(Debug, Clone)]
pub enum SettingsCommand {
    Show { json: bool },
    Get { key: String },
    Set { key: String, value: String },
    Reset { yes: bool },
    Path,
}

#[derive(Debug, Clone)]
pub enum KeysCommand {
    List,
    Set {
        provider: String,
        value: Option<String>,
    },
    Clear {
        provider: String,
        yes: bool,
    },
}

#[derive(Debug, Clone)]
pub enum PresetsCommand {
    List {
        json: bool,
    },
    Show {
        id: String,
        json: bool,
    },
    Use {
        id: String,
    },
    Create {
        name: String,
        description: String,
        instructions: String,
    },
    Edit {
        id: String,
        name: Option<String>,
        description: Option<String>,
        instructions: Option<String>,
    },
    Duplicate {
        id: String,
        name: Option<String>,
    },
    Delete {
        id: String,
        yes: bool,
    },
}

#[derive(Debug, Clone)]
pub enum MemoryCommand {
    List {
        json: bool,
        /// Every scope instead of global plus the current workspace.
        all: bool,
        /// Only the current workspace's memories.
        workspace: bool,
        /// Workspace directory (`-C`); the current directory otherwise.
        dir: Option<PathBuf>,
        search: Option<String>,
    },
    Add {
        text: String,
        /// Scope to the current workspace instead of global.
        workspace: bool,
        pin: bool,
        kind: Option<MemoryKind>,
        dir: Option<PathBuf>,
    },
    Delete {
        id: String,
        yes: bool,
    },
    Summarize {
        force: bool,
    },
}

#[derive(Debug, Clone)]
pub enum McpCommand {
    List {
        json: bool,
    },
    Tools {
        json: bool,
    },
    Call {
        tool: String,
        arguments: String,
    },
    Add {
        name: String,
        command: String,
        args: Vec<String>,
        env: Vec<String>,
    },
    Remove {
        name: String,
        yes: bool,
    },
    Reload,
}

#[derive(Debug, Clone)]
pub enum BundledCommand {
    Status { json: bool },
    Prepare { variant: String, yes: bool },
    Path,
}

#[derive(Debug, Clone)]
pub enum OllamaCommand {
    Status { json: bool },
    List { json: bool },
    Pull { tag: String, yes: bool },
    Serve,
}

// MARK: Entry points

/// What the command line asks for, before stdin is consulted.
#[derive(Debug, Clone)]
pub enum Parsed {
    Command(Box<Command>),
    /// One-shot whose prompt comes from piped stdin (bare `relay-cli`).
    StdinPrompt(Box<ChatOptions>),
}

/// Parse `std::env::args`. On a parse error, help, or version request this
/// prints the message itself and returns the exit code to use.
pub fn parse() -> Result<Command, ExitCode> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let stdin = std::io::stdin();
    match parse_from(args, stdin.is_terminal()) {
        Ok(Parsed::Command(command)) => Ok(*command),
        Ok(Parsed::StdinPrompt(boxed)) => {
            let options = *boxed;
            let mut input = String::new();
            let read = stdin.lock().read_to_string(&mut input);
            let failure = match read {
                Ok(_) if !input.trim().is_empty() => return Ok(Command::Prompt(options, input)),
                Ok(_) => {
                    "No prompt given. Pipe text on stdin or run `relay-cli \"your question\"`."
                        .to_owned()
                }
                Err(error) => format!("Could not read the prompt from stdin: {error}"),
            };
            if options.json {
                let _ = crate::output::json(&crate::chat::json_error(&failure, &options));
            }
            let error = command().error(ErrorKind::MissingRequiredArgument, failure);
            let _ = error.print();
            Err(ExitCode::from(2))
        }
        Err(error) => {
            // `--help | head`: clap reports the closed pipe instead of panicking.
            if let Err(io_error) = error.print()
                && let Some(code) = relay_core::pipe::broken_pipe_status(&io_error)
            {
                return Err(ExitCode::from(code));
            }
            Err(ExitCode::from(u8::try_from(error.exit_code()).unwrap_or(2)))
        }
    }
}

/// Pure parse: no stdin reads, no process exit. `stdin_is_terminal` decides
/// what bare `relay-cli` (no prompt, no subcommand) means.
pub fn parse_from(args: Vec<String>, stdin_is_terminal: bool) -> Result<Parsed, clap::Error> {
    let (args, legacy) = take_legacy_mode(args);
    let mut cmd = command();
    if let Some(value) = &legacy
        && let Err(message) = parse_interaction(value)
    {
        return Err(cmd.error(ErrorKind::ValueValidation, message));
    }
    let parsed = parse_clap(&mut cmd, args, stdin_is_terminal)?;
    let Some(value) = legacy else {
        return Ok(parsed);
    };
    let value = value.trim().to_ascii_lowercase();
    match parsed {
        Parsed::Command(command) => match *command {
            Command::Chat(mut options) => {
                options.deprecated_mode = Some(value);
                Ok(Parsed::Command(Box::new(Command::Chat(options))))
            }
            Command::Prompt(mut options, prompt) => {
                options.deprecated_mode = Some(value);
                Ok(Parsed::Command(Box::new(Command::Prompt(options, prompt))))
            }
            _ => Err(cmd.error(
                ErrorKind::UnknownArgument,
                "unexpected argument '--mode' for this command",
            )),
        },
        Parsed::StdinPrompt(mut options) => {
            options.deprecated_mode = Some(value);
            Ok(Parsed::StdinPrompt(options))
        }
    }
}

/// Pull the deprecated `--mode <chat|work>` / `--mode=<..>` flag out of the
/// arguments before clap sees them. It is handled outside the clap tree so it
/// never shows up in `--help` or in generated shell completions. One-release
/// shim; delete with the other `--mode` handling.
///
/// Only option position counts: before the first bare word at the top level,
/// and after `chat`/`ask` (or an alias) before their first prompt word.
/// Everything after that is prompt text, and values of value-taking options
/// (`--instructions "--mode chat"`) are skipped, so neither is touched.
fn take_legacy_mode(args: Vec<String>) -> (Vec<String>, Option<String>) {
    let cmd = command();
    let takes_value_long = |name: &str| {
        cmd.find_subcommand("chat").is_some_and(|chat| {
            chat.get_arguments().any(|arg| {
                arg.get_action().takes_values()
                    && (arg.get_long() == Some(name)
                        || arg.get_all_aliases().is_some_and(|a| a.contains(&name)))
            })
        })
    };
    let takes_value_short = |c: char| {
        cmd.find_subcommand("chat").is_some_and(|chat| {
            chat.get_arguments()
                .any(|arg| arg.get_action().takes_values() && arg.get_short() == Some(c))
        })
    };
    let mut kept = Vec::with_capacity(args.len());
    let mut value = None;
    let mut iter = args.into_iter();
    let mut seen_command = false;
    while let Some(arg) = iter.next() {
        if arg == "--mode" {
            value = Some(iter.next().unwrap_or_default());
            continue;
        }
        if let Some(rest) = arg.strip_prefix("--mode=") {
            value = Some(rest.to_owned());
            continue;
        }
        let consumes_next = if arg == "--" {
            kept.push(arg);
            kept.extend(iter.by_ref());
            break;
        } else if let Some(long) = arg.strip_prefix("--") {
            !long.contains('=') && takes_value_long(long)
        } else if let Some(shorts) = arg.strip_prefix('-').filter(|s| !s.is_empty()) {
            let mut consumes = false;
            for (index, c) in shorts.char_indices() {
                if takes_value_short(c) {
                    consumes = index + c.len_utf8() == shorts.len();
                    break;
                }
            }
            consumes
        } else {
            // First bare word: a prompt, another subcommand, or chat/ask.
            let is_prompt_command = !seen_command
                && cmd
                    .find_subcommand(&arg)
                    .is_some_and(|sub| matches!(sub.get_name(), "chat" | "ask"));
            if is_prompt_command {
                seen_command = true;
                kept.push(arg);
                continue;
            }
            kept.push(arg);
            kept.extend(iter.by_ref());
            break;
        };
        kept.push(arg);
        if consumes_next && let Some(next) = iter.next() {
            kept.push(next);
        }
    }
    (kept, value)
}

fn parse_clap(
    cmd: &mut clap::Command,
    args: Vec<String>,
    stdin_is_terminal: bool,
) -> Result<Parsed, clap::Error> {
    let matches =
        cmd.try_get_matches_from_mut(std::iter::once("relay-cli".to_owned()).chain(args))?;
    let cli = Cli::from_arg_matches(&matches)?;
    resolve(cli, cmd, stdin_is_terminal)
}

/// The clap command tree, with the runtime-generated chat help attached.
pub fn command() -> clap::Command {
    Cli::command().mut_subcommand("chat", |chat| chat.after_help(chat_interactive_help()))
}

/// Subcommand and alias names that a bare first word might have meant.
fn known_commands(cmd: &clap::Command) -> Vec<String> {
    let mut names = Vec::new();
    for sub in cmd.get_subcommands() {
        names.push(sub.get_name().to_owned());
        names.extend(sub.get_all_aliases().map(str::to_owned));
    }
    names
}

fn resolve(cli: Cli, cmd: &clap::Command, stdin_is_terminal: bool) -> Result<Parsed, clap::Error> {
    let (top_options, top_prompt) = cli.chat.into_parts();
    let invalid = |message: String| cmd.clone().error(ErrorKind::ArgumentConflict, message);
    let run = |command: Command| Ok(Parsed::Command(Box::new(command)));
    let Some(sub) = cli.command else {
        let prompt = join_prompt(top_prompt);
        let interactive = prompt.is_empty() && stdin_is_terminal;
        crate::chat::check_options(&top_options, interactive).map_err(invalid)?;
        return if !prompt.is_empty() {
            run(Command::Prompt(top_options, prompt))
        } else if stdin_is_terminal {
            run(Command::Chat(top_options))
        } else {
            Ok(Parsed::StdinPrompt(Box::new(top_options)))
        };
    };
    match sub {
        Sub::Chat(chat) => {
            let (options, mut prompt) = chat.args.into_parts();
            let mut words = top_prompt;
            words.append(&mut prompt);
            words.extend(chat.words);
            let options = merge_options(top_options, options);
            let prompt = join_prompt(words);
            crate::chat::check_options(&options, prompt.is_empty()).map_err(invalid)?;
            run(if prompt.is_empty() {
                Command::Chat(options)
            } else {
                Command::Prompt(options, prompt)
            })
        }
        Sub::Ask(ask) => {
            let (options, mut prompt) = ask.args.into_parts();
            let mut words = top_prompt;
            words.append(&mut prompt);
            words.extend(ask.words);
            let options = merge_options(top_options, options);
            crate::chat::check_options(&options, false).map_err(invalid)?;
            run(Command::Prompt(options, join_prompt(words)))
        }
        Sub::External(words) => match classify_bare_words(&words, &known_commands(cmd)) {
            BareWords::Prompt(text) => {
                let mut all = top_prompt;
                all.push(text);
                crate::chat::check_options(&top_options, false).map_err(invalid)?;
                run(Command::Prompt(top_options, join_prompt(all)))
            }
            BareWords::Typo { word, suggestion } => Err(cmd.clone().error(
                ErrorKind::InvalidSubcommand,
                format!(
                    "Unknown command `{word}`. Did you mean `{suggestion}`? \
                     To ask the model, quote the prompt or use `relay-cli ask …`"
                ),
            )),
        },
        other => run(other.into_command()),
    }
}

fn join_prompt(words: Vec<String>) -> String {
    let joined = words.join(" ");
    if joined.trim().is_empty() {
        String::new()
    } else {
        joined
    }
}

/// Subcommand-level options win over top-level ones; flags OR together and
/// attachments accumulate.
fn merge_options(top: ChatOptions, sub: ChatOptions) -> ChatOptions {
    let mut images = top.images;
    images.extend(sub.images);
    let mut files = top.files;
    files.extend(sub.files);
    ChatOptions {
        model: sub.model.or(top.model),
        session: sub.session.or(top.session),
        new: sub.new || top.new,
        reasoning: sub.reasoning.or(top.reasoning),
        temperature: sub.temperature.or(top.temperature),
        max_output_tokens: sub.max_output_tokens.or(top.max_output_tokens),
        compact_at: sub.compact_at.or(top.compact_at),
        preset: sub.preset.or(top.preset),
        instructions: sub.instructions.or(top.instructions),
        deprecated_mode: sub.deprecated_mode.or(top.deprecated_mode),
        agent_mode: sub.agent_mode.or(top.agent_mode),
        approval: sub.approval.or(top.approval),
        workspace: sub.workspace.or(top.workspace),
        yes: sub.yes || top.yes,
        no_editor: sub.no_editor || top.no_editor,
        no_clear: sub.no_clear || top.no_clear,
        json: sub.json || top.json,
        show_thinking: sub.show_thinking.or(top.show_thinking),
        save: sub.save || top.save,
        no_save: sub.no_save || top.no_save,
        images,
        files,
    }
}

// MARK: Bare prompt versus mistyped command

/// What an unrecognised first word (and everything after it) means.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BareWords {
    /// Treat the words as a prompt for the model.
    Prompt(String),
    /// Looks like a mistyped subcommand: refuse instead of sending it.
    Typo { word: String, suggestion: String },
}

/// Decide whether words that did not match any subcommand are a prompt or a
/// typo. `known` lists every subcommand and alias.
///
/// 1. A single argument containing whitespace is a quoted prompt.
/// 2. Otherwise a first word of at least 3 characters that is close to a known
///    command (case-insensitive edit distance 2) is a typo. Words of up to 5
///    characters (`chat` vs `what`, `shell` vs `hello`) only count when they
///    are the whole command line and within distance 1, so ordinary sentences
///    stay prompts.
/// 3. Everything else is a prompt.
pub fn classify_bare_words(words: &[String], known: &[String]) -> BareWords {
    let prompt = || BareWords::Prompt(words.join(" "));
    let Some(first) = words.first() else {
        return prompt();
    };
    if words.len() == 1 && first.chars().any(char::is_whitespace) {
        return prompt();
    }
    let word = first.to_lowercase();
    let length = word.chars().count();
    if length < 3 {
        return prompt();
    }
    let limit = match (length, words.len()) {
        (..=5, 1) => 1,
        (..=5, _) => return prompt(),
        _ => 2,
    };
    let best = known
        .iter()
        .map(|name| (edit_distance(&word, name), name))
        .filter(|(distance, _)| *distance <= limit)
        .min_by_key(|(distance, _)| *distance);
    match best {
        Some((_, name)) => BareWords::Typo {
            word: first.clone(),
            suggestion: name.clone(),
        },
        None => prompt(),
    }
}

/// Levenshtein distance over characters.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = (above + 1)
                .min(row[j] + 1)
                .min(diagonal + usize::from(ca != *cb));
            diagonal = above;
        }
    }
    row[b.len()]
}

// MARK: clap definitions

const MAIN_ABOUT: &str =
    "Relay CLI — chat with every model, manage your history, and run tools from the terminal.";

const MAIN_USAGE: &str = "relay-cli [OPTIONS] [PROMPT]...\n       relay-cli [OPTIONS] <COMMAND>";

const MAIN_AFTER_HELP: &str = "\
With no command, `relay-cli` opens an interactive chat on a terminal and reads
the prompt from stdin when input is piped. Words that are not a command are sent
to the model as a prompt: `relay-cli explain this codebase`.

Examples:
  relay-cli \"summarize this repo\"
  echo \"what does this do?\" | relay-cli --json
  relay-cli -p \"write a haiku\" --max-output 256 --preset creative
  relay-cli chat --reasoning high --temperature 0.2
  relay-cli models
  relay-cli sessions list
  relay-cli settings set temperature 0.4
  relay-cli keys set gemini
  relay-cli bundled status
  relay-cli completions zsh > ~/.zfunc/_relay-cli

Type `relay-cli help <command>` (or `<command> --help`) for details, for example
`relay-cli help sessions`.

Chat options (--model, --reasoning, --temperature, --max-output, --preset,
--instructions, --plan/--build, --approval, --thinking) apply to this
run only. Add --save to also store them as the defaults, which are shared with
the desktop app, or use `relay-cli settings set` / `relay-cli model <slug>`. In
the interactive chat, /model, /approval, /reasoning and the other setting
commands are per session too; end them with --save (for example
`/approval all --save`) to keep the change.
The old --mode chat|work flag is deprecated (Relay is always agentic): `chat`
acts as --plan for this run and `work` does nothing; both print a warning.
Use --no-save (alias --ephemeral) on a one-shot prompt to run it without storing
the conversation. Some providers ignore temperature while reasoning is active,
matching the desktop app.

Exit codes:
  0    Success (a tool call you deny is not a failure)
  1    Other error
  2    Usage error: bad arguments, flags or values
  3    Authentication: missing or rejected API key, keyring/vault locked
  4    Provider: network, HTTP or model API error
  5    Not found: unknown conversation, model or preset
  130  Interrupted: Ctrl-C ended a one-shot answer, or exited the chat prompt
With --json, a failed one-shot still prints one JSON object (with `error`)
before exiting with the matching code.

Environment:
  RELAY_DATA_DIR       Override the data directory
  RELAY_MASTER_KEY     Master key for encrypted storage (64 hex chars)
  RELAY_NO_EDITOR      Any value except 0 disables the line editor (plain input)
  RELAY_NO_CLEAR       Any value except 0 keeps the screen when the chat opens
  GEMINI_API_KEY       Fallback for the Gemini key
  ANTHROPIC_API_KEY    Fallback for the Anthropic key
  OPENAI_API_KEY       Fallback for the OpenAI key
  RELAY_LOCAL_API_KEY  Optional bearer token for a local endpoint
  RUST_LOG             Optional tracing filter (default: warn)";

const SETTINGS_KEYS: &str = "\
Keys: default_model, appearance, agent_mode, tool_approval,
reasoning, temperature, max_output_tokens, max_agent_iterations (1-200),
compaction_trigger_tokens (8k-2m or off),
custom_instructions, active_preset_id,
show_thinking, send_on_enter, clear_on_start, ollama_base_url, ollama_model, local_base_url,
local_model, bundled_model_variant, bundled_context_size, mcp_servers (JSON),
font_family, mono_font_family, font_size, color_preset.

Aliases: max_output, reasoning_effort, instructions, preset, thinking, compact_at.
Temperature accepts 0-2; max_output_tokens accepts 0 (model default) through
1,000,000. compaction_trigger_tokens accepts 8,000 to 2,000,000 (200k is
shorthand for 200,000) or `off`; Relay always compacts before the model's own
limit, whatever this is set to. Values live in the same settings store as the desktop app.

`relay-cli settings <key> [value]` is shorthand for `get` and `set`.";

/// The settings key list, appended to unknown-setting errors.
pub fn settings_help() -> &'static str {
    SETTINGS_KEYS
}

/// The interactive part of `help chat`: slash commands and editing keys.
fn chat_interactive_help() -> String {
    format!(
        "\
Interactive commands (Tab completes commands, models, ids and paths):
{commands}
Keys (in a terminal): Up/Down and Ctrl-R recall earlier prompts, Alt-Enter
inserts a newline, pasted multi-line text stays one message. End a line with \\
to continue it on the next line.
While Relay is responding, Ctrl+C stops the response and keeps partial text.
At the prompt, Ctrl+C clears the line (or exits when it is empty); Ctrl+D exits.
If the line editor misbehaves in your terminal, use --no-editor or set
RELAY_NO_EDITOR=1 (any value except 0) for plain line input.

Opening the chat clears the screen and scrollback when stdin and stdout are
terminals. Use --no-clear, RELAY_NO_CLEAR=1 (any value except 0), or
`relay-cli settings clear_on_start false` to keep the existing screen.",
        commands = crate::slash::help_lines()
    )
}

/// What `/help` prints inside the interactive client.
pub fn chat_help() -> String {
    format!(
        "Usage: relay-cli [chat] [options] [prompt...]\n\n{}\n",
        chat_interactive_help()
    )
}

/// Text for `relay-cli help [topic...]`. Aliases resolve like subcommands; an
/// unknown topic falls back to the main help.
pub fn help_for(topic: &[String]) -> String {
    let mut root = command();
    root.build();
    let mut current = &root;
    for word in topic {
        match current.find_subcommand(word) {
            Some(sub) => current = sub,
            None => {
                current = &root;
                break;
            }
        }
    }
    current.clone().render_long_help().to_string()
}

#[derive(Parser, Debug)]
#[command(
    name = "relay-cli",
    version,
    about = MAIN_ABOUT,
    override_usage = MAIN_USAGE,
    after_help = MAIN_AFTER_HELP,
    disable_help_subcommand = true,
    subcommand_value_name = "COMMAND",
    subcommand_help_heading = "Commands"
)]
struct Cli {
    #[command(flatten)]
    chat: ChatArgs,
    #[command(subcommand)]
    command: Option<Sub>,
}

/// Options accepted at the top level, by `chat`, and by `ask`.
#[derive(Args, Debug, Clone)]
#[command(next_help_heading = "Chat options (this run only unless --save)")]
struct ChatArgs {
    /// Prompt to send (repeatable); same as trailing words
    #[arg(short = 'p', long = "prompt", value_name = "TEXT")]
    prompt: Vec<String>,
    /// Model for this run (add --save to make it the default)
    #[arg(short, long, value_name = "SLUG")]
    model: Option<String>,
    /// Resume a conversation (`new` starts a fresh one)
    #[arg(short, long, value_name = "ID|last")]
    session: Option<String>,
    /// Start a new conversation
    #[arg(short, long)]
    new: bool,
    /// Reasoning effort: off | low | medium | high | max
    #[arg(
        short,
        long,
        alias = "reasoning-effort",
        value_name = "LEVEL",
        value_parser = parse_reasoning
    )]
    reasoning: Option<ReasoningEffort>,
    /// Sampling temperature, 0-2 (like the desktop Settings panel)
    #[arg(
        long,
        alias = "temp",
        value_name = "0-2",
        allow_negative_numbers = true,
        value_parser = parse_temperature
    )]
    temperature: Option<f64>,
    /// Output cap in tokens; 0 uses the model default
    #[arg(
        long,
        aliases = ["max-output-tokens", "max-tokens"],
        value_name = "TOKENS",
        value_parser = parse_max_output_tokens
    )]
    max_output: Option<u32>,
    /// Compact the conversation when the prompt passes this many tokens
    /// (200k, 150000, or off); the model's hard limit always applies
    #[arg(long, value_name = "TOKENS|off", value_parser = parse_compact_at)]
    compact_at: Option<CompactAt>,
    /// Personality preset id
    #[arg(long, alias = "personality", value_name = "ID")]
    preset: Option<String>,
    /// Custom instructions for this run
    #[arg(long, alias = "custom-instructions", value_name = "TEXT")]
    instructions: Option<String>,
    /// Read custom instructions from a file
    #[arg(
        long,
        value_name = "FILE",
        conflicts_with = "instructions",
        value_parser = read_instructions_file
    )]
    instructions_file: Option<String>,
    /// Attach an image (repeatable)
    #[arg(long, alias = "attach", value_name = "PATH")]
    image: Vec<PathBuf>,
    /// Attach a file (repeatable)
    #[arg(long, value_name = "PATH")]
    file: Vec<PathBuf>,
    /// Read-only Plan mode
    #[arg(long, overrides_with = "build")]
    plan: bool,
    /// Writable Build mode
    #[arg(long, overrides_with = "plan")]
    build: bool,
    /// Tool approval: none | non-destructive | all
    #[arg(short, long, value_name = "POLICY", value_parser = parse_approval)]
    approval: Option<ToolApproval>,
    /// Workspace root for file tools and commands (default: current directory; this run only)
    #[arg(short = 'C', long, value_name = "DIR", env = "RELAY_WORKSPACE")]
    workspace: Option<PathBuf>,
    /// Confirm installs/downloads non-interactively
    #[arg(short, long)]
    yes: bool,
    /// Machine-readable output
    #[arg(long)]
    json: bool,
    /// Plain line input instead of the line editor
    #[arg(long)]
    no_editor: bool,
    /// Do not clear the terminal when the interactive chat opens
    #[arg(long)]
    no_clear: bool,
    /// Also store this run's options (model, reasoning, temperature, ...) as the defaults
    #[arg(long)]
    save: bool,
    /// One-shot only: do not store the conversation or touch memory
    #[arg(long, alias = "ephemeral")]
    no_save: bool,
    /// Show reasoning summaries
    #[arg(long, alias = "show-thinking", overrides_with = "no_thinking")]
    thinking: bool,
    /// Hide reasoning summaries
    #[arg(long, alias = "hide-thinking", overrides_with = "thinking")]
    no_thinking: bool,
}

impl ChatArgs {
    /// Split into the options handed to the chat code and the `-p` prompts.
    fn into_parts(self) -> (ChatOptions, Vec<String>) {
        let (new, session) = match self.session {
            Some(value) if value == "new" => (true, None),
            other => (false, other),
        };
        let agent_mode = if self.plan {
            Some(AgentMode::Plan)
        } else if self.build {
            Some(AgentMode::Build)
        } else {
            None
        };
        let show_thinking = if self.thinking {
            Some(true)
        } else if self.no_thinking {
            Some(false)
        } else {
            None
        };
        let options = ChatOptions {
            model: self.model,
            session,
            new: new || self.new,
            reasoning: self.reasoning,
            temperature: self.temperature,
            max_output_tokens: self.max_output,
            compact_at: self.compact_at.map(|value| value.0),
            preset: self.preset,
            instructions: self.instructions_file.or(self.instructions),
            deprecated_mode: None,
            agent_mode,
            approval: self.approval,
            workspace: self.workspace,
            yes: self.yes,
            no_editor: self.no_editor,
            no_clear: self.no_clear,
            json: self.json,
            show_thinking,
            save: self.save,
            no_save: self.no_save,
            images: self.image,
            files: self.file,
        };
        (options, self.prompt)
    }
}

/// Options plus an optional prompt, for `chat` and `ask`.
#[derive(Args, Debug, Clone)]
struct PromptArgs {
    #[command(flatten)]
    args: ChatArgs,
    /// Prompt words (everything after the first word is part of the prompt)
    #[arg(value_name = "PROMPT", trailing_var_arg = true)]
    words: Vec<String>,
}

#[derive(Subcommand, Debug)]
enum Sub {
    /// Interactive chat; with a prompt, ask once and exit
    #[command(aliases = ["repl"], override_usage = "relay-cli chat [OPTIONS] [PROMPT]...")]
    Chat(PromptArgs),
    /// Ask once and print the answer (reads stdin when no prompt is given)
    #[command(aliases = ["say"], override_usage = "relay-cli ask [OPTIONS] [PROMPT]...")]
    Ask(PromptArgs),
    /// List, search, show, new, rename, pin, archive, model, delete, export
    #[command(aliases = ["conversations", "history"], after_help = "Ids may be full UUIDs or unique prefixes.")]
    Sessions(SessionsArgs),
    /// List cloud and local models (ready + installable)
    #[command(aliases = ["model-list"])]
    Models(JsonArgs),
    /// Show or set the default model
    Model {
        /// Model slug to make the default
        slug: Option<String>,
    },
    /// Show, get, set, reset preferences
    #[command(aliases = ["config"], after_help = SETTINGS_KEYS)]
    Settings(SettingsArgs),
    /// List, set, or clear API keys (sealed in the OS keyring)
    #[command(
        aliases = ["key"],
        after_help = "Providers: gemini, anthropic, openai, local.\n\
            Keys are sealed with ChaCha20-Poly1305 and stored in the OS keyring. If no key\n\
            is passed to `set`, Relay prompts without echoing it. Environment variables are\n\
            used as a fallback."
    )]
    Keys(KeysArgs),
    /// List, show, use, create, edit, duplicate, delete personalities
    #[command(
        aliases = ["preset"],
        after_help = "Built-in presets are read-only; duplicate one to customize it."
    )]
    Presets(PresetsArgs),
    /// List, add, delete, or summarize cross-session memories
    #[command(
        aliases = ["memories"],
        after_help = "Automatic summaries use a local model only, at most once every 10 hours."
    )]
    Memory(MemoryArgs),
    /// Inspect the system prompt Relay sends to the model
    Prompt(PromptInspectArgs),
    /// List servers/tools, add/remove servers, call a tool
    #[command(
        after_help = "MCP servers use the same stdio configuration stored in Relay settings."
    )]
    Mcp(McpArgs),
    /// Manage bundled Nemotron (status, prepare, path)
    #[command(
        aliases = ["nemotron"],
        after_help = "Downloads are strictly opt-in. `prepare` starts llama-server and keeps it\n\
            running until Ctrl+C; `prepare --yes` confirms the download non-interactively."
    )]
    Bundled(BundledArgs),
    /// Check Ollama, list or pull models, run the daemon
    #[command(
        after_help = "Relay starts `ollama serve` automatically when a local model is selected and\n\
            the daemon is not already running."
    )]
    Ollama(OllamaArgs),
    /// Search the web (DuckDuckGo, keyless)
    #[command(aliases = ["search"])]
    Web {
        /// Search terms
        #[arg(required = true, value_name = "QUERY")]
        query: Vec<String>,
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
    /// Fetch a URL as readable text
    #[command(aliases = ["url"])]
    Fetch {
        /// Page to fetch
        url: String,
    },
    /// Open your shell (same terminal capability as the app)
    #[command(aliases = ["terminal"])]
    Shell,
    /// Print a shell completion script
    #[command(aliases = ["completion"])]
    Completions {
        /// Shell to generate for (default: powershell on Windows, zsh on macOS, bash elsewhere)
        #[arg(value_enum, ignore_case = true)]
        shell: Option<ShellArg>,
    },
    /// Clear the terminal view (alias: relay-clear)
    #[command(aliases = ["cls", "relay-clear"])]
    Clear,
    /// Connectivity, model, keys, storage, and local runtime status
    Status(JsonArgs),
    /// Version, license, privacy guarantees, project URL
    About(JsonArgs),
    /// Show help; `help <command>` for details
    Help {
        /// Command (and subcommand) to describe
        #[arg(value_name = "COMMAND")]
        topic: Vec<String>,
    },
    /// Print the version
    Version,
    /// Anything else is a prompt, or a mistyped command.
    #[command(external_subcommand)]
    External(Vec<String>),
}

impl Sub {
    /// Convert every variant that is not a prompt into a [`Command`].
    fn into_command(self) -> Command {
        match self {
            Sub::Chat(_) | Sub::Ask(_) | Sub::External(_) => {
                unreachable!("prompt-like commands are resolved in `resolve`")
            }
            Sub::Sessions(args) => Command::Sessions(args.into_command()),
            Sub::Models(args) => Command::Models { json: args.json },
            Sub::Model { slug } => Command::Model { slug },
            Sub::Settings(args) => Command::Settings(args.into_command()),
            Sub::Keys(args) => Command::Keys(args.into_command()),
            Sub::Presets(args) => Command::Presets(args.into_command()),
            Sub::Memory(args) => Command::Memory(args.into_command()),
            Sub::Prompt(args) => args.into_command(),
            Sub::Mcp(args) => Command::Mcp(args.into_command()),
            Sub::Bundled(args) => Command::Bundled(args.into_command()),
            Sub::Ollama(args) => Command::Ollama(args.into_command()),
            Sub::Web { query, json } => Command::Web {
                query: query.join(" "),
                json,
            },
            Sub::Fetch { url } => Command::Fetch { url },
            Sub::Shell => Command::Shell,
            Sub::Completions { shell } => Command::Completions {
                shell: shell.map_or_else(default_shell, Shell::from),
            },
            Sub::Clear => Command::Clear,
            Sub::Status(args) => Command::Status { json: args.json },
            Sub::About(args) => Command::About { json: args.json },
            Sub::Help { topic } => Command::Help(topic),
            Sub::Version => Command::Version,
        }
    }
}

#[derive(Args, Debug, Clone)]
struct JsonArgs {
    /// Machine-readable output
    #[arg(long)]
    json: bool,
}

/// Shell names accepted by `completions` (`pwsh` is an alias of powershell).
#[derive(ValueEnum, Debug, Clone, Copy)]
enum ShellArg {
    Bash,
    Zsh,
    Fish,
    #[value(alias = "pwsh")]
    Powershell,
    Elvish,
}

impl From<ShellArg> for Shell {
    fn from(shell: ShellArg) -> Self {
        match shell {
            ShellArg::Bash => Shell::Bash,
            ShellArg::Zsh => Shell::Zsh,
            ShellArg::Fish => Shell::Fish,
            ShellArg::Powershell => Shell::PowerShell,
            ShellArg::Elvish => Shell::Elvish,
        }
    }
}

fn default_shell() -> Shell {
    if cfg!(windows) {
        Shell::PowerShell
    } else if cfg!(target_os = "macos") {
        Shell::Zsh
    } else {
        Shell::Bash
    }
}

/// Render the completion script for `shell` from the real command tree.
pub fn completions(shell: Shell) -> String {
    let mut buffer = Vec::new();
    clap_complete::generate(shell, &mut command(), "relay-cli", &mut buffer);
    String::from_utf8_lossy(&buffer).into_owned()
}

// MARK: sessions

#[derive(Args, Debug)]
struct SessionsArgs {
    #[command(subcommand)]
    sub: Option<SessionsSub>,
}

#[derive(Subcommand, Debug)]
enum SessionsSub {
    /// List conversations (the default)
    #[command(aliases = ["ls", "recent"])]
    List {
        /// Show archived conversations
        #[arg(long)]
        archived: bool,
        /// Show at most this many
        #[arg(long, value_name = "N")]
        limit: Option<usize>,
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
    /// Search conversation text
    #[command(aliases = ["find"])]
    Search {
        /// Search terms
        #[arg(required = true, value_name = "QUERY")]
        query: Vec<String>,
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
    /// Print a conversation
    #[command(aliases = ["view", "cat"])]
    Show {
        /// Conversation id or unique prefix
        id: String,
        /// Include reasoning summaries
        #[arg(long)]
        thinking: bool,
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
    /// Create an empty conversation
    New {
        /// Model for the new conversation
        #[arg(long, value_name = "SLUG")]
        model: Option<String>,
    },
    /// Rename a conversation
    #[command(aliases = ["title"])]
    Rename {
        /// Conversation id or unique prefix
        id: String,
        /// New title
        #[arg(required = true, value_name = "TITLE")]
        title: Vec<String>,
    },
    /// Pin a conversation
    Pin {
        /// Conversation id or unique prefix
        id: String,
    },
    /// Unpin a conversation
    Unpin {
        /// Conversation id or unique prefix
        id: String,
    },
    /// Archive a conversation
    Archive {
        /// Conversation id or unique prefix
        id: String,
    },
    /// Restore an archived conversation
    Unarchive {
        /// Conversation id or unique prefix
        id: String,
    },
    /// Change a conversation's model
    Model {
        /// Conversation id or unique prefix
        id: String,
        /// Model slug
        slug: String,
    },
    /// Delete conversations (ids, or --all)
    #[command(aliases = ["rm", "remove"])]
    Delete {
        /// Conversation ids or unique prefixes
        #[arg(required_unless_present = "all", value_name = "ID")]
        ids: Vec<String>,
        /// Delete every conversation
        #[arg(long)]
        all: bool,
        /// Skip the confirmation prompt
        #[arg(short, long)]
        yes: bool,
    },
    /// Delete every conversation
    #[command(name = "delete-all", aliases = ["clear"])]
    DeleteAll {
        /// Skip the confirmation prompt
        #[arg(short, long)]
        yes: bool,
    },
    /// Export a conversation (or --all) as Markdown
    #[command(aliases = ["save"])]
    Export {
        /// Conversation id or unique prefix
        #[arg(required_unless_present = "all")]
        id: Option<String>,
        /// Export every conversation
        #[arg(long)]
        all: bool,
        /// Write to this file instead of stdout
        #[arg(long, value_name = "FILE")]
        output: Option<PathBuf>,
        /// Copy the export to the clipboard
        #[arg(long)]
        copy: bool,
    },
}

impl SessionsArgs {
    fn into_command(self) -> SessionsCommand {
        match self.sub {
            None => SessionsCommand::List {
                archived: false,
                json: false,
                limit: None,
            },
            Some(SessionsSub::List {
                archived,
                limit,
                json,
            }) => SessionsCommand::List {
                archived,
                json,
                limit,
            },
            Some(SessionsSub::Search { query, json }) => SessionsCommand::Search {
                query: query.join(" "),
                json,
            },
            Some(SessionsSub::Show { id, thinking, json }) => {
                SessionsCommand::Show { id, json, thinking }
            }
            Some(SessionsSub::New { model }) => SessionsCommand::New { model },
            Some(SessionsSub::Rename { id, title }) => SessionsCommand::Rename {
                id,
                title: title.join(" "),
            },
            Some(SessionsSub::Pin { id }) => SessionsCommand::Pin { id, pinned: true },
            Some(SessionsSub::Unpin { id }) => SessionsCommand::Pin { id, pinned: false },
            Some(SessionsSub::Archive { id }) => SessionsCommand::Archive { id, archived: true },
            Some(SessionsSub::Unarchive { id }) => SessionsCommand::Archive {
                id,
                archived: false,
            },
            Some(SessionsSub::Model { id, slug }) => SessionsCommand::Model { id, slug },
            Some(SessionsSub::Delete { ids, all, yes }) => {
                SessionsCommand::Delete { ids, all, yes }
            }
            Some(SessionsSub::DeleteAll { yes }) => SessionsCommand::Delete {
                ids: Vec::new(),
                all: true,
                yes,
            },
            Some(SessionsSub::Export {
                id,
                all,
                output,
                copy,
            }) => SessionsCommand::Export {
                id,
                all,
                output,
                copy,
            },
        }
    }
}

// MARK: settings

#[derive(Args, Debug)]
struct SettingsArgs {
    #[command(subcommand)]
    sub: Option<SettingsSub>,
}

#[derive(Subcommand, Debug)]
enum SettingsSub {
    /// Show every setting (the default)
    #[command(aliases = ["list"])]
    Show {
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
    /// Print one setting
    Get {
        /// Setting name
        key: String,
    },
    /// Change one setting
    Set {
        /// Setting name
        key: String,
        /// New value (several words are joined with spaces)
        #[arg(required = true, num_args = 1.., allow_hyphen_values = true, value_name = "VALUE")]
        value: Vec<String>,
    },
    /// Restore every setting to its default
    Reset {
        /// Skip the confirmation prompt
        #[arg(short, long)]
        yes: bool,
    },
    /// Print where settings are stored
    Path,
    /// `settings <key> [value]` is shorthand for `get` / `set`.
    #[command(external_subcommand)]
    External(Vec<String>),
}

impl SettingsArgs {
    fn into_command(self) -> SettingsCommand {
        match self.sub {
            None => SettingsCommand::Show { json: false },
            Some(SettingsSub::Show { json }) => SettingsCommand::Show { json },
            Some(SettingsSub::Get { key }) => SettingsCommand::Get { key },
            Some(SettingsSub::Set { key, value }) => SettingsCommand::Set {
                key,
                value: value.join(" "),
            },
            Some(SettingsSub::Reset { yes }) => SettingsCommand::Reset { yes },
            Some(SettingsSub::Path) => SettingsCommand::Path,
            Some(SettingsSub::External(mut words)) => {
                let key = words.remove(0);
                let value = words.join(" ");
                if value.trim().is_empty() {
                    SettingsCommand::Get { key }
                } else {
                    SettingsCommand::Set { key, value }
                }
            }
        }
    }
}

// MARK: keys

#[derive(Args, Debug)]
struct KeysArgs {
    #[command(subcommand)]
    sub: Option<KeysSub>,
}

#[derive(Subcommand, Debug)]
enum KeysSub {
    /// Show which providers have keys (the default)
    #[command(aliases = ["status", "ls"])]
    List,
    /// Store a key (prompts without echo when omitted)
    Set {
        /// gemini, anthropic, openai, or local
        provider: String,
        /// The key itself (avoid: it lands in shell history)
        key: Option<String>,
    },
    /// Remove a stored key
    #[command(aliases = ["delete", "remove"])]
    Clear {
        /// gemini, anthropic, openai, or local
        provider: String,
        /// Skip the confirmation prompt
        #[arg(short, long)]
        yes: bool,
    },
}

impl KeysArgs {
    fn into_command(self) -> KeysCommand {
        match self.sub {
            None | Some(KeysSub::List) => KeysCommand::List,
            Some(KeysSub::Set { provider, key }) => KeysCommand::Set {
                provider,
                value: key,
            },
            Some(KeysSub::Clear { provider, yes }) => KeysCommand::Clear { provider, yes },
        }
    }
}

// MARK: presets

#[derive(Args, Debug)]
struct PresetsArgs {
    #[command(subcommand)]
    sub: Option<PresetsSub>,
}

#[derive(Subcommand, Debug)]
enum PresetsSub {
    /// List personalities (the default)
    #[command(aliases = ["ls"])]
    List {
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
    /// Print one personality
    #[command(aliases = ["cat"])]
    Show {
        /// Preset id or name
        id: String,
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
    /// Make a personality the active one
    Use {
        /// Preset id or name
        id: String,
    },
    /// Create a personality
    #[command(aliases = ["new"])]
    Create {
        /// Display name
        name: String,
        /// Short description
        description: Option<String>,
        /// Instructions text (or use --instructions / --instructions-file)
        #[arg(value_name = "INSTRUCTIONS")]
        body: Option<String>,
        /// Instructions text
        #[arg(long, value_name = "TEXT", conflicts_with = "instructions_file")]
        instructions: Option<String>,
        /// Read the instructions from a file
        #[arg(long, value_name = "FILE", value_parser = read_instructions_file)]
        instructions_file: Option<String>,
    },
    /// Change a personality
    #[command(aliases = ["update"])]
    Edit {
        /// Preset id or name
        id: String,
        /// New display name
        #[arg(long)]
        name: Option<String>,
        /// New description
        #[arg(long)]
        description: Option<String>,
        /// New instructions text
        #[arg(long, value_name = "TEXT", conflicts_with = "instructions_file")]
        instructions: Option<String>,
        /// Read the new instructions from a file
        #[arg(long, value_name = "FILE", value_parser = read_instructions_file)]
        instructions_file: Option<String>,
    },
    /// Copy a personality (built-ins are read-only; copy one to customize it)
    #[command(aliases = ["copy"])]
    Duplicate {
        /// Preset id or name
        id: String,
        /// Name for the copy
        name: Option<String>,
    },
    /// Delete a personality
    #[command(aliases = ["rm"])]
    Delete {
        /// Preset id or name
        id: String,
        /// Skip the confirmation prompt
        #[arg(short, long)]
        yes: bool,
    },
}

impl PresetsArgs {
    fn into_command(self) -> PresetsCommand {
        match self.sub {
            None => PresetsCommand::List { json: false },
            Some(PresetsSub::List { json }) => PresetsCommand::List { json },
            Some(PresetsSub::Show { id, json }) => PresetsCommand::Show { id, json },
            Some(PresetsSub::Use { id }) => PresetsCommand::Use { id },
            Some(PresetsSub::Create {
                name,
                description,
                body,
                instructions,
                instructions_file,
            }) => PresetsCommand::Create {
                name,
                description: description.unwrap_or_default(),
                instructions: instructions
                    .or(instructions_file)
                    .or(body)
                    .unwrap_or_default(),
            },
            Some(PresetsSub::Edit {
                id,
                name,
                description,
                instructions,
                instructions_file,
            }) => PresetsCommand::Edit {
                id,
                name,
                description,
                instructions: instructions.or(instructions_file),
            },
            Some(PresetsSub::Duplicate { id, name }) => PresetsCommand::Duplicate { id, name },
            Some(PresetsSub::Delete { id, yes }) => PresetsCommand::Delete { id, yes },
        }
    }
}

// MARK: memory

#[derive(Args, Debug)]
struct MemoryArgs {
    #[command(subcommand)]
    sub: Option<MemorySub>,
}

#[derive(Subcommand, Debug)]
enum MemorySub {
    /// List memories (the default)
    #[command(aliases = ["ls"])]
    #[command(
        after_help = "By default lists global memories plus the current workspace's. Each line shows\n\
            (scope/kind[, pinned]); --json has every field."
    )]
    List {
        /// Machine-readable output
        #[arg(long)]
        json: bool,
        /// Every memory, in every scope
        #[arg(long, conflicts_with = "workspace")]
        all: bool,
        /// Only the current workspace's memories
        #[arg(short = 'w', long)]
        workspace: bool,
        /// Only memories whose text contains this (case-insensitive)
        #[arg(long, value_name = "TEXT")]
        search: Option<String>,
        /// Workspace directory (default: current directory)
        #[arg(short = 'C', long = "dir", value_name = "DIR", env = "RELAY_WORKSPACE")]
        dir: Option<PathBuf>,
    },
    /// Remember a fact
    #[command(
        aliases = ["remember"],
        after_help = "Memories are global unless --workspace scopes them to the current workspace\n\
            (or the one given with -C). Pinned memories are always included in the prompt."
    )]
    Add {
        /// Text to remember
        #[arg(required = true, value_name = "TEXT")]
        text: Vec<String>,
        /// Remember this only in the current workspace
        #[arg(short = 'w', long)]
        workspace: bool,
        /// Always include this memory in the prompt
        #[arg(long)]
        pin: bool,
        /// What it is about: preference | fact | project | note (default: note)
        #[arg(long, value_name = "KIND", value_parser = parse_memory_kind)]
        kind: Option<MemoryKind>,
        /// Workspace directory (default: current directory)
        #[arg(short = 'C', long = "dir", value_name = "DIR", env = "RELAY_WORKSPACE")]
        dir: Option<PathBuf>,
    },
    /// Forget a memory
    #[command(aliases = ["rm", "forget"])]
    Delete {
        /// Memory id
        id: String,
        /// Skip the confirmation prompt
        #[arg(short, long)]
        yes: bool,
    },
    /// Summarize recent conversations into memories
    #[command(aliases = ["summary"])]
    Summarize {
        /// Run even if one ran recently
        #[arg(short, long)]
        force: bool,
    },
}

impl MemoryArgs {
    fn into_command(self) -> MemoryCommand {
        match self.sub {
            None => MemoryCommand::List {
                json: false,
                all: false,
                workspace: false,
                dir: None,
                search: None,
            },
            Some(MemorySub::List {
                json,
                all,
                workspace,
                search,
                dir,
            }) => MemoryCommand::List {
                json,
                all,
                workspace,
                dir,
                search,
            },
            Some(MemorySub::Add {
                text,
                workspace,
                pin,
                kind,
                dir,
            }) => MemoryCommand::Add {
                text: text.join(" "),
                workspace,
                pin,
                kind,
                dir,
            },
            Some(MemorySub::Delete { id, yes }) => MemoryCommand::Delete { id, yes },
            Some(MemorySub::Summarize { force }) => MemoryCommand::Summarize { force },
        }
    }
}

// MARK: prompt

#[derive(Args, Debug)]
struct PromptInspectArgs {
    #[command(subcommand)]
    sub: PromptSub,
}

#[derive(Subcommand, Debug)]
enum PromptSub {
    /// Print the exact system prompt that would be sent now
    #[command(
        after_help = "Uses your saved settings, presets and memories plus the project files of the\n\
            workspace. MCP tools are listed only in chat, where MCP servers are started."
    )]
    Show {
        /// Agent mode to render: plan | build (default: your saved mode)
        #[arg(long, value_name = "MODE", value_parser = parse_agent_mode)]
        mode: Option<AgentMode>,
        /// Model to render for (default: your saved model)
        #[arg(short, long, value_name = "SLUG")]
        model: Option<String>,
        /// Workspace root (default: current directory)
        #[arg(short = 'C', long, value_name = "DIR", env = "RELAY_WORKSPACE")]
        workspace: Option<PathBuf>,
    },
}

impl PromptInspectArgs {
    fn into_command(self) -> Command {
        match self.sub {
            PromptSub::Show {
                mode,
                model,
                workspace,
            } => Command::ShowPrompt {
                mode,
                model,
                workspace,
            },
        }
    }
}

fn parse_memory_kind(value: &str) -> Result<MemoryKind, String> {
    value.parse()
}

fn parse_agent_mode(value: &str) -> Result<AgentMode, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "plan" => Ok(AgentMode::Plan),
        "build" => Ok(AgentMode::Build),
        _ => Err("Mode must be plan or build".to_owned()),
    }
}

// MARK: mcp

#[derive(Args, Debug)]
struct McpArgs {
    #[command(subcommand)]
    sub: Option<McpSub>,
}

#[derive(Subcommand, Debug)]
enum McpSub {
    /// List configured servers (the default)
    #[command(aliases = ["ls"])]
    List {
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
    /// List the tools the servers expose
    Tools {
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
    /// Call a tool directly
    Call {
        /// Tool name, `mcp__<server>__<tool>`
        tool: String,
        /// JSON arguments (default `{}`)
        arguments: Option<String>,
    },
    /// Add a stdio server
    Add {
        /// Server name
        name: String,
        /// Executable to run
        command: String,
        /// Environment variable `KEY=VALUE` (repeatable)
        #[arg(long, value_name = "KEY=VALUE")]
        env: Vec<String>,
        /// Arguments for the command, after `--`
        #[arg(last = true, value_name = "ARGS")]
        args: Vec<String>,
    },
    /// Remove a server
    #[command(aliases = ["rm"])]
    Remove {
        /// Server name
        name: String,
        /// Skip the confirmation prompt
        #[arg(short, long)]
        yes: bool,
    },
    /// Restart the configured servers
    Reload,
}

impl McpArgs {
    fn into_command(self) -> McpCommand {
        match self.sub {
            None => McpCommand::List { json: false },
            Some(McpSub::List { json }) => McpCommand::List { json },
            Some(McpSub::Tools { json }) => McpCommand::Tools { json },
            Some(McpSub::Call { tool, arguments }) => McpCommand::Call {
                tool,
                arguments: arguments.unwrap_or_else(|| "{}".to_owned()),
            },
            Some(McpSub::Add {
                name,
                command,
                env,
                args,
            }) => McpCommand::Add {
                name,
                command,
                args,
                env,
            },
            Some(McpSub::Remove { name, yes }) => McpCommand::Remove { name, yes },
            Some(McpSub::Reload) => McpCommand::Reload,
        }
    }
}

// MARK: bundled

#[derive(Args, Debug)]
struct BundledArgs {
    #[command(subcommand)]
    sub: Option<BundledSub>,
}

#[derive(Subcommand, Debug)]
enum BundledSub {
    /// Show the bundled runtime state (the default)
    Status {
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
    /// Download (opt-in) and start the bundled model
    #[command(aliases = ["download", "start"])]
    Prepare {
        /// standard or uncensored
        #[arg(default_value = "standard")]
        variant: String,
        /// Confirm the download non-interactively
        #[arg(short, long)]
        yes: bool,
    },
    /// Print the model directory
    #[command(aliases = ["where"])]
    Path,
}

impl BundledArgs {
    fn into_command(self) -> BundledCommand {
        match self.sub {
            None => BundledCommand::Status { json: false },
            Some(BundledSub::Status { json }) => BundledCommand::Status { json },
            Some(BundledSub::Prepare { variant, yes }) => BundledCommand::Prepare { variant, yes },
            Some(BundledSub::Path) => BundledCommand::Path,
        }
    }
}

// MARK: ollama

#[derive(Args, Debug)]
struct OllamaArgs {
    #[command(subcommand)]
    sub: Option<OllamaSub>,
}

#[derive(Subcommand, Debug)]
enum OllamaSub {
    /// Check whether Ollama is running (the default)
    Status {
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
    /// List installed models
    #[command(aliases = ["ls"])]
    List {
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
    /// Download a model
    #[command(aliases = ["install"])]
    Pull {
        /// Model tag, for example `llama3.2`
        tag: String,
        /// Confirm the download non-interactively
        #[arg(short, long)]
        yes: bool,
    },
    /// Run `ollama serve` until Ctrl+C
    #[command(aliases = ["start"])]
    Serve,
}

impl OllamaArgs {
    fn into_command(self) -> OllamaCommand {
        match self.sub {
            None => OllamaCommand::Status { json: false },
            Some(OllamaSub::Status { json }) => OllamaCommand::Status { json },
            Some(OllamaSub::List { json }) => OllamaCommand::List { json },
            Some(OllamaSub::Pull { tag, yes }) => OllamaCommand::Pull { tag, yes },
            Some(OllamaSub::Serve) => OllamaCommand::Serve,
        }
    }
}

// MARK: value parsers

fn parse_reasoning(value: &str) -> Result<ReasoningEffort, String> {
    ReasoningEffort::ALL
        .iter()
        .copied()
        .find(|effort| effort.label().eq_ignore_ascii_case(value.trim()))
        .ok_or_else(|| "Reasoning must be one of: off, low, medium, high, max".to_owned())
}

fn parse_temperature(value: &str) -> Result<f64, String> {
    let parsed: f64 = value
        .trim()
        .parse()
        .map_err(|_| "Temperature must be a number between 0 and 2".to_owned())?;
    if !parsed.is_finite() || !(0.0..=2.0).contains(&parsed) {
        return Err("Temperature must be between 0 and 2".to_owned());
    }
    Ok(parsed)
}

/// A `--compact-at` value: a token count, or `None` for off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CompactAt(Option<u32>);

fn parse_compact_at(value: &str) -> Result<CompactAt, String> {
    relay_core::parse_trigger(value).map(CompactAt)
}

fn parse_max_output_tokens(value: &str) -> Result<u32, String> {
    let parsed: u32 = value
        .trim()
        .parse()
        .map_err(|_| "Max output must be an integer".to_owned())?;
    if parsed > 1_000_000 {
        return Err("Max output must be 1,000,000 or less".to_owned());
    }
    Ok(parsed)
}

fn parse_interaction(value: &str) -> Result<String, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "chat" => Ok("chat".to_owned()),
        "work" => Ok("work".to_owned()),
        _ => Err("Mode must be `chat` or `work`".to_owned()),
    }
}

fn parse_approval(value: &str) -> Result<ToolApproval, String> {
    match value.trim().to_ascii_lowercase().replace('_', "-").as_str() {
        "none" | "ask" => Ok(ToolApproval::None),
        "non-destructive" | "safe" | "nondestructive" => Ok(ToolApproval::NonDestructive),
        "all" | "auto" => Ok(ToolApproval::All),
        _ => Err("Approval must be none, non-destructive, or all".to_owned()),
    }
}

fn read_instructions_file(path: &str) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|error| format!("could not read {path}: {error}"))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_owned()).collect()
    }

    fn parse_tty(words: &[&str]) -> Command {
        match parse_from(argv(words), true).expect("parse") {
            Parsed::Command(command) => *command,
            other => panic!("unexpected {other:?}"),
        }
    }

    fn parse_err(words: &[&str]) -> clap::Error {
        parse_from(argv(words), true).expect_err("should fail")
    }

    fn prompt_of(words: &[&str]) -> (ChatOptions, String) {
        match parse_tty(words) {
            Command::Prompt(options, prompt) => (options, prompt),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn memory_add_parses_scope_pin_and_kind() {
        match parse_tty(&["memory", "add", "likes", "tea"]) {
            Command::Memory(MemoryCommand::Add {
                text,
                workspace,
                pin,
                kind,
                dir,
            }) => {
                assert_eq!(text, "likes tea");
                assert!(!workspace && !pin && kind.is_none() && dir.is_none());
            }
            other => panic!("unexpected {other:?}"),
        }
        match parse_tty(&[
            "memory", "add", "-w", "--pin", "--kind", "project", "-C", "repo", "uses", "cargo",
        ]) {
            Command::Memory(MemoryCommand::Add {
                text,
                workspace,
                pin,
                kind,
                dir,
            }) => {
                assert_eq!(text, "uses cargo");
                assert!(workspace && pin);
                assert_eq!(kind, Some(MemoryKind::Project));
                assert_eq!(dir, Some(PathBuf::from("repo")));
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(
            parse_err(&["memory", "add", "--kind", "bogus", "x"]).exit_code(),
            2
        );
    }

    #[test]
    fn memory_list_parses_filters() {
        match parse_tty(&["memory"]) {
            Command::Memory(MemoryCommand::List {
                json,
                all,
                workspace,
                search,
                ..
            }) => assert!(!json && !all && !workspace && search.is_none()),
            other => panic!("unexpected {other:?}"),
        }
        match parse_tty(&["memory", "list", "--all", "--json", "--search", "tea"]) {
            Command::Memory(MemoryCommand::List {
                json,
                all,
                workspace,
                search,
                ..
            }) => {
                assert!(json && all && !workspace);
                assert_eq!(search.as_deref(), Some("tea"));
            }
            other => panic!("unexpected {other:?}"),
        }
        match parse_tty(&["memory", "ls", "-w"]) {
            Command::Memory(MemoryCommand::List { workspace, all, .. }) => {
                assert!(workspace && !all);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(parse_err(&["memory", "list", "--all", "-w"]).exit_code(), 2);
    }

    #[test]
    fn workspace_flag_has_long_and_short_forms() {
        let (options, _) = prompt_of(&["--workspace", "some/dir", "ask", "hi"]);
        assert_eq!(options.workspace, Some(PathBuf::from("some/dir")));
        let (options, _) = prompt_of(&["-C", "other", "hi there"]);
        assert_eq!(options.workspace, Some(PathBuf::from("other")));
        // Subcommand-level wins over top-level.
        let (options, _) = prompt_of(&["-C", "a", "ask", "--workspace=b", "hi"]);
        assert_eq!(options.workspace, Some(PathBuf::from("b")));
        match parse_tty(&["chat", "-C", "x"]) {
            Command::Chat(options) => assert_eq!(options.workspace, Some(PathBuf::from("x"))),
            other => panic!("unexpected {other:?}"),
        }
        // A missing value is a usage error.
        assert_eq!(parse_err(&["--workspace"]).exit_code(), 2);
    }

    #[test]
    fn legacy_mode_only_counts_in_option_position() {
        // Bare prompt: everything after the first word is prompt text.
        let (options, prompt) = prompt_of(&["how", "does", "git", "--mode", "work"]);
        assert_eq!(prompt, "how does git --mode work");
        assert_eq!(options.deprecated_mode, None);
        let (options, prompt) = prompt_of(&["ask", "how", "--mode", "chat", "works"]);
        assert_eq!(prompt, "how --mode chat works");
        assert_eq!(options.deprecated_mode, None);
        // Option position, before or after chat/ask.
        let (options, prompt) = prompt_of(&["--mode", "chat", "ask", "hi"]);
        assert_eq!(prompt, "hi");
        assert_eq!(options.deprecated_mode.as_deref(), Some("chat"));
        let (options, prompt) = prompt_of(&["ask", "--mode=chat", "hi"]);
        assert_eq!(prompt, "hi");
        assert_eq!(options.deprecated_mode.as_deref(), Some("chat"));
        // Values of other options are left alone.
        let (options, prompt) = prompt_of(&["--instructions=--mode chat", "-p", "hi"]);
        assert_eq!(prompt, "hi");
        assert_eq!(options.instructions.as_deref(), Some("--mode chat"));
        assert_eq!(options.deprecated_mode, None);
        let (options, _) = prompt_of(&["--instructions=--mode", "--mode", "work", "-p", "hi"]);
        assert_eq!(options.instructions.as_deref(), Some("--mode"));
        assert_eq!(options.deprecated_mode.as_deref(), Some("work"));
    }

    // MARK: ported tests

    #[test]
    fn parses_bare_prompt() {
        let (_, prompt) = prompt_of(&["hello", "world"]);
        assert_eq!(prompt, "hello world");
    }

    #[test]
    fn parses_chat_flags() {
        match parse_tty(&["chat", "--mode", "chat", "--reasoning=high", "--new"]) {
            Command::Chat(options) => {
                assert_eq!(options.deprecated_mode.as_deref(), Some("chat"));
                assert_eq!(options.reasoning, Some(ReasoningEffort::High));
                assert!(options.new);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn compact_at_accepts_counts_and_off() {
        for (value, expected) in [
            ("200k", Some(Some(200_000))),
            ("150000", Some(Some(150_000))),
            ("off", Some(None)),
        ] {
            match parse_tty(&["chat", "--compact-at", value]) {
                Command::Chat(options) => assert_eq!(options.compact_at, expected, "{value}"),
                other => panic!("unexpected {other:?}"),
            }
        }
        match parse_tty(&["chat"]) {
            Command::Chat(options) => assert_eq!(options.compact_at, None),
            other => panic!("unexpected {other:?}"),
        }
        assert!(parse_compact_at("100").is_err());
        assert!(parse_compact_at("soon").is_err());
    }

    #[test]
    fn parses_generation_flags() {
        let command = parse_tty(&[
            "chat",
            "--temperature",
            "0.25",
            "--max-output",
            "512",
            "--preset",
            "creative",
            "--instructions",
            "Be concise.",
            "--show-thinking",
        ]);
        match command {
            Command::Chat(options) => {
                assert_eq!(options.temperature, Some(0.25));
                assert_eq!(options.max_output_tokens, Some(512));
                assert_eq!(options.preset.as_deref(), Some("creative"));
                assert_eq!(options.instructions.as_deref(), Some("Be concise."));
                assert_eq!(options.show_thinking, Some(true));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn parses_prompt_flags_after_prompt() {
        let (options, prompt) = prompt_of(&[
            "chat",
            "-p",
            "hello world",
            "--json",
            "--temperature",
            "0.2",
        ]);
        assert_eq!(prompt, "hello world");
        assert!(options.json);
        assert_eq!(options.temperature, Some(0.2));
    }

    #[test]
    fn rejects_invalid_generation_flags() {
        assert!(parse_from(argv(&["chat", "--temperature", "3"]), true).is_err());
        assert!(parse_from(argv(&["chat", "--max-output", "1000001"]), true).is_err());
        assert!(parse_from(argv(&["chat", "--reasoning", "loud"]), true).is_err());
        assert!(parse_from(argv(&["chat", "--mode", "nope"]), true).is_err());
        assert!(parse_from(argv(&["chat", "--approval", "maybe"]), true).is_err());
    }

    #[test]
    fn parses_save_and_no_save() {
        let (options, _) = prompt_of(&["--save", "--approval", "all", "hi"]);
        assert!(options.save && !options.no_save);
        let (options, _) = prompt_of(&["ask", "--no-save", "hi"]);
        assert!(options.no_save && !options.save);
        let (options, _) = prompt_of(&["--ephemeral", "hi"]);
        assert!(options.no_save);
        let (options, _) = prompt_of(&["-p", "hi", "--no-save"]);
        assert!(options.no_save);
        let (options, _) = prompt_of(&["ask", "hi"]);
        assert!(!options.save && !options.no_save);
    }

    #[test]
    fn no_save_conflicts_are_usage_errors() {
        for words in [
            &["--no-save", "--session", "last", "hi"][..],
            &["ask", "--no-save", "-s", "last", "hi"],
            &["--session", "last", "ask", "--no-save", "hi"],
            &["--no-save", "--save", "hi"],
            // The interactive chat cannot be ephemeral.
            &["chat", "--no-save"],
        ] {
            let error = parse_err(words);
            assert_eq!(error.exit_code(), 2, "{words:?}");
        }
        // `--session new` is just a fresh conversation.
        let (options, _) = prompt_of(&["--no-save", "--session", "new", "hi"]);
        assert!(options.no_save && options.session.is_none());
    }

    #[test]
    fn no_save_applies_with_piped_stdin_but_not_a_terminal() {
        let piped = parse_from(argv(&["--no-save"]), false).expect("piped");
        assert!(matches!(piped, Parsed::StdinPrompt(options) if options.no_save));
        assert!(parse_from(argv(&["--no-save"]), true).is_err());
    }

    #[test]
    fn help_documents_save_and_exit_codes() {
        let main = help_for(&[]);
        for needle in [
            "Exit codes:",
            "130",
            "--no-save",
            "--save",
            "apply to this",
            "run only",
        ] {
            assert!(main.contains(needle), "{needle}");
        }
        let chat = help_for(&["chat".to_owned()]);
        assert!(chat.contains("this run only unless --save"));
        assert!(chat.contains("/approval"));
        assert!(chat.contains("--save"));
    }

    #[test]
    fn parses_clear_command() {
        assert!(matches!(parse_tty(&["clear"]), Command::Clear));
        assert!(matches!(parse_tty(&["relay-clear"]), Command::Clear));
        assert!(matches!(parse_tty(&["cls"]), Command::Clear));
    }

    #[test]
    fn parses_session_delete_all() {
        match parse_tty(&["sessions", "delete", "--all", "--yes"]) {
            Command::Sessions(SessionsCommand::Delete { all, yes, .. }) => {
                assert!(all);
                assert!(yes);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    // MARK: help

    #[test]
    fn every_subcommand_supports_help() {
        fn walk(cmd: &clap::Command, path: &mut Vec<String>) {
            for sub in cmd.get_subcommands() {
                if sub.get_name() == "help" {
                    continue;
                }
                path.push(sub.get_name().to_owned());
                for flag in ["--help", "-h"] {
                    let mut args = path.clone();
                    args.push(flag.to_owned());
                    let error = parse_from(args.clone(), true)
                        .expect_err(&format!("{args:?} should show help"));
                    assert_eq!(error.kind(), ErrorKind::DisplayHelp, "{args:?}");
                    assert_eq!(error.exit_code(), 0, "{args:?}");
                }
                walk(sub, path);
                path.pop();
            }
        }
        walk(&command(), &mut Vec::new());
    }

    #[test]
    fn the_previously_broken_help_flags_work() {
        for words in [
            &["sessions", "--help"][..],
            &["settings", "--help"],
            &["models", "--help"],
            &["status", "--help"],
            &["history", "-h"],
            &["settings", "get", "--help"],
            &["mcp", "add", "--help"],
        ] {
            assert_eq!(parse_err(words).kind(), ErrorKind::DisplayHelp, "{words:?}");
        }
    }

    #[test]
    fn version_flag_keeps_its_output() {
        let error = parse_err(&["--version"]);
        assert_eq!(error.kind(), ErrorKind::DisplayVersion);
        assert_eq!(
            error.to_string().trim(),
            format!("relay-cli {}", env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(parse_err(&["-V"]).kind(), ErrorKind::DisplayVersion);
        assert!(matches!(parse_tty(&["version"]), Command::Version));
    }

    #[test]
    fn help_topics_resolve_aliases_and_fall_back() {
        let chat = help_for(&argv(&["chat"]));
        assert!(chat.contains("--temperature"), "{chat}");
        assert!(chat.contains("--instructions-file"), "{chat}");
        for command in crate::slash::COMMANDS {
            assert!(
                chat.contains(&format!("/{}", command.name)),
                "{}",
                command.name
            );
        }
        assert!(help_for(&argv(&["repl"])).contains("/help"));
        let sessions = help_for(&argv(&["history"]));
        assert!(sessions.contains("export"), "{sessions}");
        let nested = help_for(&argv(&["sessions", "list"]));
        assert!(nested.contains("--limit"), "{nested}");
        assert!(nested.contains("relay-cli sessions list"), "{nested}");
        assert_eq!(help_for(&argv(&["no-such-topic"])), help_for(&[]));
        assert!(matches!(
            parse_tty(&["help", "sessions", "list"]),
            Command::Help(topic) if topic == ["sessions", "list"]
        ));
    }

    #[test]
    fn main_help_documents_the_environment() {
        let help = help_for(&[]);
        for needle in [
            "RELAY_DATA_DIR",
            "RELAY_MASTER_KEY",
            "RELAY_NO_EDITOR",
            "RUST_LOG",
            "GEMINI_API_KEY",
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "RELAY_LOCAL_API_KEY",
            "Examples:",
            "sessions",
        ] {
            assert!(help.contains(needle), "missing {needle}");
        }
        assert!(help_for(&argv(&["settings"])).contains("max_agent_iterations"));
    }

    // MARK: typos and prompts

    #[test]
    fn typos_of_subcommands_are_errors_with_a_suggestion() {
        for (typo, expected) in [
            ("sesions", "sessions"),
            ("sesion", "sessions"),
            ("modles", "models"),
            ("stauts", "status"),
            ("Sessions", "sessions"),
        ] {
            let error = parse_err(&[typo, "list"]);
            let message = error.to_string();
            assert_eq!(error.exit_code(), 2, "{typo}");
            assert!(
                message.contains(&format!("Unknown command `{typo}`")),
                "{message}"
            );
            assert!(
                message.contains(&format!("Did you mean `{expected}`?")),
                "{message}"
            );
            assert!(message.contains("relay-cli ask"), "{message}");
        }
    }

    #[test]
    fn prompts_are_not_mistaken_for_typos() {
        let (_, prompt) = prompt_of(&["explain", "this", "codebase"]);
        assert_eq!(prompt, "explain this codebase");
        let (_, prompt) = prompt_of(&["hello world"]);
        assert_eq!(prompt, "hello world");
        let (_, prompt) = prompt_of(&["sesions list please"]);
        assert_eq!(prompt, "sesions list please");
        let (_, prompt) = prompt_of(&["hi"]);
        assert_eq!(prompt, "hi");
        let (_, prompt) = prompt_of(&["why", "is", "the", "sky", "blue"]);
        assert_eq!(prompt, "why is the sky blue");
        let (_, prompt) = prompt_of(&["what", "is", "rust?"]);
        assert_eq!(prompt, "what is rust?");
    }

    #[test]
    fn classify_bare_words_rules() {
        let known = argv(&["sessions", "models", "status", "ask", "web", "mcp"]);
        let classify = |words: &[&str]| classify_bare_words(&argv(words), &known);
        assert_eq!(
            classify(&["sesions"]),
            BareWords::Typo {
                word: "sesions".into(),
                suggestion: "sessions".into()
            }
        );
        // Distance 3 and short words stay prompts.
        assert_eq!(classify(&["sess"]), BareWords::Prompt("sess".into()));
        assert_eq!(classify(&["hi"]), BareWords::Prompt("hi".into()));
        assert_eq!(classify(&["as"]), BareWords::Prompt("as".into()));
        // Words of up to five characters need distance 1.
        assert_eq!(classify(&["why"]), BareWords::Prompt("why".into()));
        assert_eq!(
            classify(&["stats"]),
            BareWords::Typo {
                word: "stats".into(),
                suggestion: "status".into()
            }
        );
        assert_eq!(
            classify(&["modls"]),
            BareWords::Typo {
                word: "modls".into(),
                suggestion: "models".into()
            }
        );
        assert!(matches!(classify(&["wev"]), BareWords::Typo { .. }));
        // Quoted prompts win even when they start with a typo.
        assert_eq!(
            classify(&["modles please"]),
            BareWords::Prompt("modles please".into())
        );
        // Case-insensitive.
        assert!(matches!(classify(&["STATUS"]), BareWords::Typo { .. }));
        assert_eq!(classify(&[]), BareWords::Prompt(String::new()));
    }

    #[test]
    fn edit_distance_basics() {
        assert_eq!(edit_distance("", ""), 0);
        assert_eq!(edit_distance("abc", "abc"), 0);
        assert_eq!(edit_distance("sesions", "sessions"), 1);
        assert_eq!(edit_distance("modles", "models"), 2);
        assert_eq!(edit_distance("kitten", "sitting"), 3);
    }

    // MARK: values and repeated flags

    #[test]
    fn mcp_add_accepts_repeated_env_and_trailing_args() {
        let command = parse_tty(&[
            "mcp",
            "add",
            "files",
            "npx",
            "--env",
            "A=1",
            "--env=B=2",
            "--",
            "-y",
            "server",
        ]);
        match command {
            Command::Mcp(McpCommand::Add {
                name,
                command,
                args,
                env,
            }) => {
                assert_eq!(name, "files");
                assert_eq!(command, "npx");
                assert_eq!(args, ["-y", "server"]);
                assert_eq!(env, ["A=1", "B=2"]);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn bad_limit_is_an_error() {
        let error = parse_err(&["sessions", "list", "--limit", "abc"]);
        assert_eq!(error.exit_code(), 2);
        match parse_tty(&["sessions", "list", "--limit", "5", "--archived", "--json"]) {
            Command::Sessions(SessionsCommand::List {
                archived,
                json,
                limit,
            }) => {
                assert!(archived && json);
                assert_eq!(limit, Some(5));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn unreadable_instructions_file_is_an_error() {
        let missing = "/nonexistent-relay-dir/instructions.txt";
        assert!(
            parse_from(
                argv(&["presets", "create", "x", "--instructions-file", missing]),
                true
            )
            .is_err()
        );
        assert!(
            parse_from(
                argv(&["presets", "edit", "x", "--instructions-file", missing]),
                true
            )
            .is_err()
        );
        assert!(parse_from(argv(&["chat", "--instructions-file", missing]), true).is_err());
    }

    #[test]
    fn instructions_file_is_read() {
        let path = std::env::temp_dir().join(format!("relay-args-{}.txt", std::process::id()));
        std::fs::write(&path, "Be brief.").expect("write");
        let path_text = path.to_string_lossy().into_owned();
        match parse_tty(&[
            "presets",
            "create",
            "Terse",
            "desc",
            "--instructions-file",
            &path_text,
        ]) {
            Command::Presets(PresetsCommand::Create {
                name,
                description,
                instructions,
            }) => {
                assert_eq!(name, "Terse");
                assert_eq!(description, "desc");
                assert_eq!(instructions, "Be brief.");
            }
            other => panic!("unexpected {other:?}"),
        }
        let (options, _) = prompt_of(&["-p", "hi", "--instructions-file", &path_text]);
        assert_eq!(options.instructions.as_deref(), Some("Be brief."));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn presets_create_positional_instructions() {
        match parse_tty(&["presets", "new", "Name", "Desc", "Body text"]) {
            Command::Presets(PresetsCommand::Create { instructions, .. }) => {
                assert_eq!(instructions, "Body text");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn settings_shorthand_and_subcommands() {
        assert!(matches!(
            parse_tty(&["settings"]),
            Command::Settings(SettingsCommand::Show { json: false })
        ));
        match parse_tty(&["config", "temperature"]) {
            Command::Settings(SettingsCommand::Get { key }) => assert_eq!(key, "temperature"),
            other => panic!("unexpected {other:?}"),
        }
        match parse_tty(&["settings", "temperature", "0.4"]) {
            Command::Settings(SettingsCommand::Set { key, value }) => {
                assert_eq!((key.as_str(), value.as_str()), ("temperature", "0.4"));
            }
            other => panic!("unexpected {other:?}"),
        }
        match parse_tty(&["settings", "set", "instructions", "be", "very", "brief"]) {
            Command::Settings(SettingsCommand::Set { key, value }) => {
                assert_eq!(key, "instructions");
                assert_eq!(value, "be very brief");
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(parse_from(argv(&["settings", "set", "temperature"]), true).is_err());
    }

    #[test]
    fn prompt_show_parses_its_options() {
        match parse_tty(&["prompt", "show", "--mode", "plan", "-m", "x", "-C", "d"]) {
            Command::ShowPrompt {
                mode,
                model,
                workspace,
            } => {
                assert_eq!(mode, Some(AgentMode::Plan));
                assert_eq!(model.as_deref(), Some("x"));
                assert_eq!(workspace, Some(PathBuf::from("d")));
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(
            parse_err(&["prompt", "show", "--mode", "nope"]).exit_code(),
            2
        );
    }

    #[test]
    fn aliases_still_resolve() {
        for (alias, expect) in [
            ("conversations", "sessions"),
            ("history", "sessions"),
            ("model-list", "models"),
            ("key", "keys"),
            ("preset", "presets"),
            ("memories", "memory"),
            ("nemotron", "bundled"),
            ("search", "web"),
            ("url", "fetch"),
            ("terminal", "shell"),
            ("completion", "completions"),
            ("repl", "chat"),
            ("say", "ask"),
        ] {
            let cmd = command();
            let found = cmd.find_subcommand(alias).expect(alias);
            assert_eq!(found.get_name(), expect);
        }
        assert!(matches!(
            parse_tty(&["sessions", "rm", "abc"]),
            Command::Sessions(SessionsCommand::Delete { .. })
        ));
        assert!(matches!(
            parse_tty(&["sessions", "unpin", "abc"]),
            Command::Sessions(SessionsCommand::Pin { pinned: false, .. })
        ));
        match parse_tty(&["sessions", "rename", "abc", "My", "title"]) {
            Command::Sessions(SessionsCommand::Rename { title, .. }) => {
                assert_eq!(title, "My title");
            }
            other => panic!("unexpected {other:?}"),
        }
        match parse_tty(&["web", "rust", "lifetimes", "--json"]) {
            Command::Web { query, json } => {
                assert_eq!(query, "rust lifetimes");
                assert!(json);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(matches!(
            parse_tty(&["bundled", "prepare", "--yes"]),
            Command::Bundled(BundledCommand::Prepare { yes: true, .. })
        ));
        match parse_tty(&["bundled", "download"]) {
            Command::Bundled(BundledCommand::Prepare { variant, yes }) => {
                assert_eq!(variant, "standard");
                assert!(!yes);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(parse_from(argv(&["sessions", "delete"]), true).is_err());
        assert!(parse_from(argv(&["sessions", "export"]), true).is_err());
    }

    // MARK: prompts with options

    #[test]
    fn options_before_a_bare_prompt() {
        let (options, prompt) = prompt_of(&["-m", "gpt-5", "hi"]);
        assert_eq!(options.model.as_deref(), Some("gpt-5"));
        assert_eq!(prompt, "hi");
        let (options, prompt) = prompt_of(&["--plan", "--json", "do", "the", "thing"]);
        assert_eq!(options.agent_mode, Some(AgentMode::Plan));
        assert!(options.json);
        assert_eq!(prompt, "do the thing");
        let (_, prompt) = prompt_of(&["-p", "alpha", "beta"]);
        assert_eq!(prompt, "alpha beta");
    }

    #[test]
    fn top_level_options_without_prompt_open_chat() {
        match parse_tty(&["-s", "last", "--plan"]) {
            Command::Chat(options) => {
                assert_eq!(options.session.as_deref(), Some("last"));
                assert_eq!(options.agent_mode, Some(AgentMode::Plan));
            }
            other => panic!("unexpected {other:?}"),
        }
        match parse_tty(&["-s", "new"]) {
            Command::Chat(options) => {
                assert!(options.new);
                assert!(options.session.is_none());
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn options_before_and_after_subcommand_merge() {
        match parse_tty(&[
            "-m", "gpt-5", "--json", "ask", "--temp", "0.3", "hello", "there",
        ]) {
            Command::Prompt(options, prompt) => {
                assert_eq!(options.model.as_deref(), Some("gpt-5"));
                assert_eq!(options.temperature, Some(0.3));
                assert!(options.json);
                assert_eq!(prompt, "hello there");
            }
            other => panic!("unexpected {other:?}"),
        }
        let (options, prompt) = prompt_of(&["chat", "tell", "me", "--json"]);
        assert!(
            !options.json,
            "flags after the first prompt word are prompt text"
        );
        assert_eq!(prompt, "tell me --json");
        match parse_tty(&["ask"]) {
            Command::Prompt(_, prompt) => assert!(prompt.is_empty()),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn flag_aliases_and_last_wins() {
        let (options, _) = prompt_of(&[
            "-p",
            "x",
            "--personality",
            "p",
            "--custom-instructions",
            "c",
            "--attach",
            "a.png",
            "--max-tokens",
            "9",
            "--reasoning-effort",
            "low",
            "-a",
            "safe",
            "-y",
            "-n",
            "--hide-thinking",
            "--thinking",
            "--build",
            "--plan",
        ]);
        assert_eq!(options.preset.as_deref(), Some("p"));
        assert_eq!(options.instructions.as_deref(), Some("c"));
        assert_eq!(options.images, [PathBuf::from("a.png")]);
        assert_eq!(options.max_output_tokens, Some(9));
        assert_eq!(options.reasoning, Some(ReasoningEffort::Low));
        assert_eq!(options.approval, Some(ToolApproval::NonDestructive));
        assert!(options.yes && options.new);
        assert_eq!(options.show_thinking, Some(true));
        assert_eq!(options.agent_mode, Some(AgentMode::Plan));
    }

    #[test]
    fn unknown_options_are_errors() {
        assert_eq!(parse_err(&["--bogus"]).exit_code(), 2);
        assert_eq!(parse_err(&["chat", "--bogus"]).exit_code(), 2);
        assert_eq!(parse_err(&["sessions", "list", "--bogus"]).exit_code(), 2);
        assert_eq!(parse_err(&["sessions", "lst"]).exit_code(), 2);
    }

    // MARK: stdin one-shot

    #[test]
    fn bare_invocation_depends_on_stdin() {
        assert!(matches!(parse_tty(&[]), Command::Chat(_)));
        match parse_from(vec![], false).expect("parse") {
            Parsed::StdinPrompt(options) => assert!(!options.json),
            other => panic!("unexpected {other:?}"),
        }
        match parse_from(argv(&["--json", "-m", "x"]), false).expect("parse") {
            Parsed::StdinPrompt(options) => {
                assert!(options.json);
                assert_eq!(options.model.as_deref(), Some("x"));
            }
            other => panic!("unexpected {other:?}"),
        }
        // Explicit prompts and `chat` ignore the stdin check.
        for words in [&["hello", "world"][..], &["-p", "hi"], &["chat"], &["ask"]] {
            assert!(
                matches!(
                    parse_from(argv(words), false).expect("parse"),
                    Parsed::Command(_)
                ),
                "{words:?}"
            );
        }
        assert!(matches!(
            parse_from(argv(&["chat"]), false).expect("parse"),
            Parsed::Command(command) if matches!(*command, Command::Chat(_))
        ));
    }

    // MARK: completions

    #[test]
    fn completions_cover_nested_subcommands_in_every_shell() {
        for shell in [
            Shell::Bash,
            Shell::Zsh,
            Shell::Fish,
            Shell::PowerShell,
            Shell::Elvish,
        ] {
            let script = completions(shell);
            assert!(!script.trim().is_empty(), "{shell}");
            assert!(script.contains("relay-cli"), "{shell}");
            assert!(script.contains("sessions"), "{shell}");
            assert!(script.contains("unarchive"), "{shell}");
            assert!(script.contains("limit"), "{shell}");
        }
        let bash = completions(Shell::Bash);
        for needle in [
            "sessions",
            "export",
            "delete-all",
            "prepare",
            "--instructions-file",
        ] {
            assert!(bash.contains(needle), "bash missing {needle}");
        }
    }

    #[test]
    fn completions_command_parses_shells() {
        for (name, shell) in [
            ("bash", Shell::Bash),
            ("zsh", Shell::Zsh),
            ("fish", Shell::Fish),
            ("powershell", Shell::PowerShell),
            ("pwsh", Shell::PowerShell),
            ("Elvish", Shell::Elvish),
        ] {
            match parse_tty(&["completions", name]) {
                Command::Completions { shell: parsed } => assert_eq!(parsed, shell, "{name}"),
                other => panic!("unexpected {other:?}"),
            }
        }
        assert!(matches!(
            parse_tty(&["completion"]),
            Command::Completions { .. }
        ));
        assert!(parse_from(argv(&["completions", "tcsh"]), true).is_err());
    }
}
