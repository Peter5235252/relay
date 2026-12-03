//! The single list of REPL slash commands, and pure completion over it.
//!
//! `/help`, the `--help` text and Tab completion are all generated from
//! [`COMMANDS`], so a command cannot be documented without being completable
//! (and a test guards the table against drifting from `run_slash`).

use std::path::MAIN_SEPARATOR;

/// What a command's argument looks like, for completion.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ArgKind {
    /// No argument.
    None,
    /// Free text; nothing to complete.
    Free,
    /// A model slug.
    Model,
    /// A conversation id.
    Session,
    /// A fixed list of words.
    Words(&'static [&'static str]),
    /// A personality preset id.
    Preset,
    /// A file path.
    Path,
    /// `clear`, or `file <path>`.
    Instructions,
}

/// One slash command.
pub struct SlashCommand {
    pub name: &'static str,
    /// Alternative spellings accepted by `run_slash`.
    pub aliases: &'static [&'static str],
    /// Argument synopsis shown in help, e.g. `<id|index>`; empty for none.
    pub usage: &'static str,
    pub description: &'static str,
    pub arg: ArgKind,
}

const fn cmd(
    name: &'static str,
    aliases: &'static [&'static str],
    usage: &'static str,
    description: &'static str,
    arg: ArgKind,
) -> SlashCommand {
    SlashCommand {
        name,
        aliases,
        usage,
        description,
        arg,
    }
}

const APPROVAL_VALUES: &[&str] = &["none", "non-destructive", "all"];
const REASONING_VALUES: &[&str] = &["off", "low", "medium", "high", "max"];
/// Slash commands that still have a `run_slash` arm but only print a removal
/// notice (one-release deprecation shims). Kept out of [`COMMANDS`] so help
/// and completion never offer them; the drift test allows exactly these.
#[cfg(test)]
const REMOVED_COMMANDS: &[&str] = &["mode"];
const ON_OFF: &[&str] = &["on", "off"];
const MEMORY_VALUES: &[&str] = &["list", "add", "delete", "undo", "summarize"];
const APPROVALS_VALUES: &[&str] = &["reset"];

/// Every slash command, in the order `/help` lists them.
pub const COMMANDS: &[SlashCommand] = &[
    cmd("help", &["h", "?"], "", "Show chat commands", ArgKind::None),
    cmd("new", &["n"], "", "Start a new conversation", ArgKind::None),
    cmd(
        "sessions",
        &[],
        "[query]",
        "List or search conversations",
        ArgKind::Free,
    ),
    cmd(
        "open",
        &[],
        "<id|index>",
        "Open a conversation (index from /sessions)",
        ArgKind::Session,
    ),
    cmd(
        "show",
        &[],
        "[n|all]",
        "Show transcript (all, or the last n messages)",
        ArgKind::Free,
    ),
    cmd(
        "edit",
        &[],
        "<n> <text>",
        "Edit a user message, delete later turns, regenerate",
        ArgKind::Free,
    ),
    cmd("retry", &[], "", "Regenerate the last turn", ArgKind::None),
    cmd(
        "compact",
        &[],
        "",
        "Summarize older messages now to free context (the full transcript is kept)",
        ArgKind::None,
    ),
    cmd(
        "model",
        &[],
        "[slug] [--save]",
        "Show or switch the model (this session; --save sets the default)",
        ArgKind::Model,
    ),
    cmd("models", &[], "", "List all models", ArgKind::None),
    cmd(
        "plan",
        &[],
        "[--save]",
        "Plan agent mode, read-only (this session; --save sets the default)",
        ArgKind::None,
    ),
    cmd(
        "build",
        &[],
        "[--save]",
        "Build agent mode, tools may write with approval (this session; --save sets the default)",
        ArgKind::None,
    ),
    cmd(
        "reasoning",
        &[],
        "[level] [--save]",
        "Show or set reasoning effort (this session; --save sets the default)",
        ArgKind::Words(REASONING_VALUES),
    ),
    cmd(
        "temperature",
        &["temp"],
        "[value] [--save]",
        "Show or set sampling temperature 0.0-2.0 (this session; --save sets the default)",
        ArgKind::Free,
    ),
    cmd(
        "max-output",
        &["max_output", "max-tokens"],
        "[tokens|default] [--save]",
        "Show or set the output cap (this session; --save sets the default)",
        ArgKind::Words(&["default"]),
    ),
    cmd(
        "compact-at",
        &["compact_at"],
        "[tokens|off] [--save]",
        "Show or set when the context is compacted automatically (this session; --save sets the default)",
        ArgKind::Words(&["off", "default"]),
    ),
    cmd(
        "instructions",
        &[],
        "[text|clear|file <path>] [--save]",
        "Show or set custom instructions (this session; --save sets the default)",
        ArgKind::Instructions,
    ),
    cmd(
        "approval",
        &[],
        "[policy] [--save]",
        "Show or set tool approval policy (this session; --save sets the default)",
        ArgKind::Words(APPROVAL_VALUES),
    ),
    cmd(
        "approvals",
        &[],
        "[reset]",
        "List or clear this session's \"always allow\" tool approvals",
        ArgKind::Words(APPROVALS_VALUES),
    ),
    cmd(
        "workspace",
        &[],
        "[dir]",
        "Show or change the workspace root for this session (clears per-path \"always allow\" approvals)",
        ArgKind::Path,
    ),
    cmd(
        "thinking",
        &["t"],
        "[on|off] [--save]",
        "Show or hide reasoning (this session; --save sets the default)",
        ArgKind::Words(ON_OFF),
    ),
    cmd(
        "rename",
        &[],
        "<title>",
        "Rename the current conversation",
        ArgKind::Free,
    ),
    cmd(
        "pin",
        &[],
        "",
        "Pin the current conversation",
        ArgKind::None,
    ),
    cmd(
        "unpin",
        &[],
        "",
        "Unpin the current conversation",
        ArgKind::None,
    ),
    cmd(
        "archive",
        &[],
        "",
        "Archive the current conversation",
        ArgKind::None,
    ),
    cmd(
        "delete",
        &[],
        "",
        "Delete the current conversation (asks first)",
        ArgKind::None,
    ),
    cmd(
        "export",
        &[],
        "[file]",
        "Export the conversation as Markdown",
        ArgKind::Path,
    ),
    cmd(
        "copy",
        &[],
        "[n|last]",
        "Copy a message to the clipboard",
        ArgKind::Free,
    ),
    cmd(
        "image",
        &[],
        "<path>",
        "Attach an image to your next message",
        ArgKind::Path,
    ),
    cmd(
        "attach",
        &[],
        "<path>",
        "Attach a file to your next message",
        ArgKind::Path,
    ),
    cmd(
        "info",
        &["details"],
        "",
        "Show model, mode and session details",
        ArgKind::None,
    ),
    cmd(
        "clear",
        &["cls"],
        "",
        "Clear the screen and show the header again",
        ArgKind::None,
    ),
    cmd("settings", &[], "", "Show settings", ArgKind::None),
    cmd(
        "presets",
        &[],
        "",
        "List personality presets",
        ArgKind::None,
    ),
    cmd(
        "preset",
        &[],
        "<id> [--save]",
        "Use a personality preset (this session; --save sets the default)",
        ArgKind::Preset,
    ),
    cmd(
        "memory",
        &[],
        "[list|add|delete|undo|summarize]",
        "Manage cross-session memories",
        ArgKind::Words(MEMORY_VALUES),
    ),
    cmd(
        "prompt",
        &[],
        "",
        "Show the system prompt that would be sent now",
        ArgKind::None,
    ),
    cmd(
        "tools",
        &[],
        "",
        "List tools active in this mode",
        ArgKind::None,
    ),
    cmd(
        "web",
        &[],
        "<query>",
        "Search the web directly",
        ArgKind::Free,
    ),
    cmd(
        "fetch",
        &[],
        "<url>",
        "Fetch a page directly",
        ArgKind::Free,
    ),
    cmd("mcp", &[], "", "List configured MCP tools", ArgKind::None),
    cmd(
        "status",
        &[],
        "",
        "Runtime/connectivity status",
        ArgKind::None,
    ),
    cmd(
        "about",
        &[],
        "",
        "Show version and project link",
        ArgKind::None,
    ),
    cmd("quit", &["exit", "q"], "", "Exit", ArgKind::None),
];

/// Commands that change a generation setting. They apply to the running
/// session only, and take a trailing `--save` to also store the new default.
const SAVEABLE: &[&str] = &[
    "model",
    "plan",
    "build",
    "reasoning",
    "temperature",
    "max-output",
    "compact-at",
    "instructions",
    "approval",
    "thinking",
    "preset",
];

/// The flag that makes a session-scoped change the stored default.
pub const SAVE_FLAG: &str = "--save";

/// Whether `name` (or an alias of it) accepts a trailing `--save`.
pub fn is_saveable(name: &str) -> bool {
    find(name).is_some_and(|command| SAVEABLE.contains(&command.name))
}

/// Split a trailing `--save` token off a command's argument.
///
/// `"all --save"` gives `("all", true)`; `"--save"` gives `("", true)`. Only
/// a whole final word counts, so `--saved` or a `--save` in the middle of
/// free text is left alone.
pub fn split_save(rest: &str) -> (&str, bool) {
    let rest = rest.trim();
    if rest == SAVE_FLAG {
        return ("", true);
    }
    match rest.strip_suffix(SAVE_FLAG) {
        Some(before) if before.ends_with(char::is_whitespace) => (before.trim_end(), true),
        _ => (rest, false),
    }
}

/// Find a command by primary name or alias.
pub fn find(name: &str) -> Option<&'static SlashCommand> {
    COMMANDS
        .iter()
        .find(|command| command.name == name || command.aliases.contains(&name))
}

/// The "Interactive commands" block of the chat help, one line per command.
pub fn help_lines() -> String {
    let heads: Vec<String> = COMMANDS
        .iter()
        .map(|command| {
            if command.usage.is_empty() {
                format!("/{}", command.name)
            } else {
                format!("/{} {}", command.name, command.usage)
            }
        })
        .collect();
    let width = heads
        .iter()
        .map(|head| head.chars().count())
        .max()
        .unwrap_or(0)
        .min(34);
    let mut out = String::new();
    for (head, command) in heads.iter().zip(COMMANDS) {
        out.push_str(&format!("  {head:<width$}  {}\n", command.description));
    }
    out
}

// MARK: Completion

/// Data the completer needs that does not come from the command table.
#[derive(Clone, Default, Debug)]
pub struct CompletionData {
    /// `(slug, display name)` of selectable models.
    pub models: Vec<(String, String)>,
    /// `(short id, title)` of recent conversations.
    pub sessions: Vec<(String, String)>,
    /// `(id, name)` of personality presets.
    pub presets: Vec<(String, String)>,
}

/// One completion: replace `line[start..end]` with `value`.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Candidate {
    pub value: String,
    pub description: Option<String>,
    pub start: usize,
    pub end: usize,
    /// Add a space after inserting (not for directories).
    pub append_space: bool,
}

/// A directory entry offered for path completion.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PathEntry {
    pub name: String,
    pub is_dir: bool,
}

const MAX_PATH_CANDIDATES: usize = 200;

/// Complete the slash command or argument under the cursor.
///
/// `line` is the whole buffer, `pos` the cursor as a byte offset. Only the
/// first line of the buffer is considered. `list_dir` returns the entries of a
/// directory (injected so tests need no file system).
pub fn complete(
    line: &str,
    pos: usize,
    data: &CompletionData,
    list_dir: &dyn Fn(&str) -> Vec<PathEntry>,
) -> Vec<Candidate> {
    let pos = pos.min(line.len());
    if !line.is_char_boundary(pos) {
        return Vec::new();
    }
    let before = &line[..pos];
    if !before.starts_with('/') || before.contains('\n') {
        return Vec::new();
    }
    let Some(space) = before.find(char::is_whitespace) else {
        return complete_command(&before[1..], pos);
    };
    let name = before[1..space].to_ascii_lowercase();
    let Some(command) = find(&name) else {
        return Vec::new();
    };
    let arg_start = space
        + before[space..]
            .find(|ch: char| !ch.is_whitespace())
            .unwrap_or(before.len() - space);
    let arg = &before[arg_start..];
    if is_saveable(command.name) {
        // Typing `-` after a value (or alone) completes the flag.
        let word_start = arg.rfind(char::is_whitespace).map_or(0, |i| i + 1);
        let word = &arg[word_start..];
        if word.starts_with('-') && SAVE_FLAG.starts_with(word) && (word_start > 0 || arg == word) {
            return vec![Candidate {
                value: SAVE_FLAG.to_owned(),
                description: Some("also store as the default".to_owned()),
                start: arg_start + word_start,
                end: pos,
                append_space: false,
            }];
        }
    }
    match command.arg {
        ArgKind::None | ArgKind::Free => Vec::new(),
        ArgKind::Words(words) => complete_words(arg, arg_start, pos, words),
        ArgKind::Model => {
            let items = data
                .models
                .iter()
                .map(|(slug, name)| (slug.as_str(), name.as_str()));
            complete_items(arg, arg_start, pos, items)
        }
        ArgKind::Session => {
            let items = data
                .sessions
                .iter()
                .map(|(id, title)| (id.as_str(), title.as_str()));
            complete_items(arg, arg_start, pos, items)
        }
        ArgKind::Preset => {
            let items = data
                .presets
                .iter()
                .map(|(id, name)| (id.as_str(), name.as_str()));
            complete_items(arg, arg_start, pos, items)
        }
        ArgKind::Path => complete_path(arg, arg_start, pos, list_dir),
        ArgKind::Instructions => {
            if let Some(path) = arg.strip_prefix("file ") {
                let offset = arg_start + "file ".len();
                let trimmed = path.trim_start();
                let offset = offset + (path.len() - trimmed.len());
                complete_path(trimmed, offset, pos, list_dir)
            } else {
                complete_words(arg, arg_start, pos, &["clear", "file"])
            }
        }
    }
}

fn complete_command(typed: &str, pos: usize) -> Vec<Candidate> {
    let typed = typed.to_ascii_lowercase();
    COMMANDS
        .iter()
        .filter(|command| command.name.starts_with(&typed))
        .map(|command| Candidate {
            value: format!("/{}", command.name),
            description: Some(command.description.to_owned()),
            start: 0,
            end: pos,
            append_space: command.arg != ArgKind::None,
        })
        .collect()
}

fn complete_words(arg: &str, start: usize, end: usize, words: &[&str]) -> Vec<Candidate> {
    complete_items(arg, start, end, words.iter().map(|word| (*word, "")))
}

fn complete_items<'a>(
    arg: &str,
    start: usize,
    end: usize,
    items: impl Iterator<Item = (&'a str, &'a str)>,
) -> Vec<Candidate> {
    let typed = arg.to_lowercase();
    items
        .filter(|(value, _)| value.to_lowercase().starts_with(&typed))
        .map(|(value, description)| Candidate {
            value: value.to_owned(),
            description: (!description.is_empty()).then(|| description.to_owned()),
            start,
            end,
            append_space: false,
        })
        .collect()
}

fn complete_path(
    arg: &str,
    start: usize,
    end: usize,
    list_dir: &dyn Fn(&str) -> Vec<PathEntry>,
) -> Vec<Candidate> {
    let split = arg
        .rfind(['/', MAIN_SEPARATOR])
        .map_or(0, |index| index + 1);
    let (dir, prefix) = arg.split_at(split);
    let mut entries = list_dir(if dir.is_empty() { "." } else { dir });
    entries.retain(|entry| {
        entry.name.starts_with(prefix) && (prefix.starts_with('.') || !entry.name.starts_with('.'))
    });
    entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
    entries.truncate(MAX_PATH_CANDIDATES);
    entries
        .into_iter()
        .map(|entry| Candidate {
            value: format!("{dir}{}{}", entry.name, if entry.is_dir { "/" } else { "" }),
            description: None,
            start,
            end,
            append_space: false,
        })
        .collect()
}

/// List a directory for path completion; unreadable directories yield nothing.
pub fn read_dir_entries(dir: &str) -> Vec<PathEntry> {
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    read.filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let is_dir = entry.metadata().map(|meta| meta.is_dir()).unwrap_or(false)
                || std::fs::metadata(entry.path()).is_ok_and(|meta| meta.is_dir());
            Some(PathEntry { name, is_dir })
        })
        .take(5000)
        .collect()
}

/// Seed prompt-recall history from stored user messages (oldest first).
///
/// Entries that are blank or longer than [`HISTORY_MAX_BYTES`] are skipped,
/// consecutive duplicates collapse, and only the newest `capacity` remain.
/// Multi-line messages are kept: the editor recalls them as multi-line.
pub fn seed_history(texts: impl IntoIterator<Item = String>, capacity: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for text in texts {
        let text = text.trim_end().to_owned();
        if text.trim().is_empty() || text.len() > HISTORY_MAX_BYTES || out.last() == Some(&text) {
            continue;
        }
        out.push(text);
    }
    if out.len() > capacity {
        out.drain(..out.len() - capacity);
    }
    out
}

/// Longest stored message that is offered for recall.
pub const HISTORY_MAX_BYTES: usize = 4096;

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]
    use super::*;

    fn data() -> CompletionData {
        CompletionData {
            models: vec![
                ("claude-sonnet-5-5".to_owned(), "Claude Sonnet".to_owned()),
                ("gpt-5".to_owned(), "GPT".to_owned()),
            ],
            sessions: vec![("1a2b3c4d".to_owned(), "Trip plan".to_owned())],
            presets: vec![("balanced".to_owned(), "Balanced".to_owned())],
        }
    }

    fn no_fs(_: &str) -> Vec<PathEntry> {
        Vec::new()
    }

    fn values(candidates: &[Candidate]) -> Vec<&str> {
        candidates
            .iter()
            .map(|candidate| candidate.value.as_str())
            .collect()
    }

    #[test]
    fn completes_command_names() {
        let found = complete("/mo", 3, &data(), &no_fs);
        assert_eq!(values(&found), ["/model", "/models"]);
        assert!(found.iter().all(|c| c.start == 0 && c.end == 3));
        let model = &found[0];
        assert!(model.append_space);
        // Commands without arguments do not get a trailing space.
        let new = complete("/ne", 3, &data(), &no_fs);
        assert_eq!(values(&new), ["/new"]);
        assert!(!new[0].append_space);
        assert_eq!(complete("/", 1, &data(), &no_fs).len(), COMMANDS.len());
    }

    #[test]
    fn only_completes_slash_lines_at_the_cursor() {
        assert!(complete("hello", 5, &data(), &no_fs).is_empty());
        assert!(complete("/model x\nfoo", 12, &data(), &no_fs).is_empty());
        // Cursor in the middle: only the text before it counts.
        let found = complete("/modxyz", 4, &data(), &no_fs);
        assert_eq!(values(&found), ["/model", "/models"]);
        assert_eq!((found[0].start, found[0].end), (0, 4));
        assert!(complete("/nope ", 6, &data(), &no_fs).is_empty());
    }

    #[test]
    fn completes_model_session_and_preset_arguments() {
        let found = complete("/model cl", 9, &data(), &no_fs);
        assert_eq!(values(&found), ["claude-sonnet-5-5"]);
        assert_eq!((found[0].start, found[0].end), (7, 9));
        assert_eq!(found[0].description.as_deref(), Some("Claude Sonnet"));
        assert_eq!(complete("/model ", 7, &data(), &no_fs).len(), 2);
        assert_eq!(
            values(&complete("/open 1a", 8, &data(), &no_fs)),
            ["1a2b3c4d"]
        );
        assert_eq!(
            values(&complete("/preset ba", 10, &data(), &no_fs)),
            ["balanced"]
        );
    }

    #[test]
    fn completes_word_arguments() {
        let approval = complete("/approval non-", 14, &data(), &no_fs);
        assert_eq!(values(&approval), ["non-destructive"]);
        assert_eq!(
            values(&complete("/reasoning ", 11, &data(), &no_fs)),
            ["off", "low", "medium", "high", "max"]
        );
        assert_eq!(
            values(&complete("/approvals r", 12, &data(), &no_fs)),
            ["reset"]
        );
        // Aliases resolve to their command.
        assert_eq!(values(&complete("/t o", 4, &data(), &no_fs)), ["on", "off"]);
    }

    #[test]
    fn splits_a_trailing_save_flag() {
        assert_eq!(split_save("all --save"), ("all", true));
        assert_eq!(split_save("--save"), ("", true));
        assert_eq!(split_save("  all   --save  "), ("all", true));
        assert_eq!(split_save("all"), ("all", false));
        assert_eq!(split_save(""), ("", false));
        // Whole words only, and only at the end.
        assert_eq!(split_save("all --saved"), ("all --saved", false));
        assert_eq!(split_save("x--save"), ("x--save", false));
        assert_eq!(split_save("--save all"), ("--save all", false));
        assert_eq!(
            split_save("be brief and kind --save"),
            ("be brief and kind", true)
        );
    }

    #[test]
    fn generation_commands_are_saveable_and_documented() {
        for name in [
            "model",
            "plan",
            "build",
            "reasoning",
            "temperature",
            "temp",
            "max-output",
            "max-tokens",
            "instructions",
            "approval",
            "thinking",
            "t",
            "preset",
        ] {
            assert!(is_saveable(name), "{name}");
        }
        for name in ["new", "open", "approvals", "presets", "memory", "nope"] {
            assert!(!is_saveable(name), "{name}");
        }
        for name in SAVEABLE {
            let command = find(name).expect("saveable command exists");
            assert!(command.usage.contains(SAVE_FLAG), "{name} usage");
            assert!(command.description.contains(SAVE_FLAG), "{name} help");
        }
    }

    #[test]
    fn completes_the_save_flag() {
        let found = complete("/approval all --s", 17, &data(), &no_fs);
        assert_eq!(values(&found), ["--save"]);
        assert_eq!((found[0].start, found[0].end), (14, 17));
        assert_eq!(values(&complete("/plan -", 7, &data(), &no_fs)), ["--save"]);
        assert_eq!(
            values(&complete("/model gpt-5 --", 15, &data(), &no_fs)),
            ["--save"]
        );
        // Values still complete, and other commands never offer the flag.
        assert_eq!(
            values(&complete("/approval non-", 14, &data(), &no_fs)),
            ["non-destructive"]
        );
        assert!(complete("/approvals -", 12, &data(), &no_fs).is_empty());
    }

    #[test]
    fn completes_paths_for_file_commands() {
        let fs = |dir: &str| -> Vec<PathEntry> {
            let entry = |name: &str, is_dir| PathEntry {
                name: name.to_owned(),
                is_dir,
            };
            match dir {
                "." => vec![
                    entry("notes.md", false),
                    entry("src", true),
                    entry(".git", true),
                ],
                "src/" => vec![entry("main.rs", false), entry("module", true)],
                _ => Vec::new(),
            }
        };
        let top = complete("/image ", 7, &data(), &fs);
        assert_eq!(values(&top), ["src/", "notes.md"]);
        assert!(!top[0].append_space);
        let nested = complete("/attach src/m", 13, &data(), &fs);
        assert_eq!(values(&nested), ["src/module/", "src/main.rs"]);
        assert_eq!((nested[0].start, nested[0].end), (8, 13));
        let hidden = complete("/export .g", 10, &data(), &fs);
        assert_eq!(values(&hidden), [".git/"]);
        let instructions = complete("/instructions file no", 21, &data(), &fs);
        assert_eq!(values(&instructions), ["notes.md"]);
        assert_eq!(instructions[0].start, 19);
        assert_eq!(
            values(&complete("/instructions c", 15, &data(), &fs)),
            ["clear"]
        );
    }

    #[test]
    fn real_directory_listing_works() {
        let entries = read_dir_entries(env!("CARGO_MANIFEST_DIR"));
        assert!(entries.iter().any(|e| e.name == "src" && e.is_dir));
        assert!(entries.iter().any(|e| e.name == "Cargo.toml" && !e.is_dir));
        assert!(read_dir_entries("/definitely/not/a/dir").is_empty());
    }

    #[test]
    fn history_seed_filters_and_caps() {
        let long = "x".repeat(HISTORY_MAX_BYTES + 1);
        let seeded = seed_history(
            [
                "a".to_owned(),
                "a".to_owned(),
                "  ".to_owned(),
                long,
                "multi\nline  \n".to_owned(),
                "b".to_owned(),
            ],
            3,
        );
        assert_eq!(seeded, ["a", "multi\nline", "b"]);
        let capped = seed_history(["1".to_owned(), "2".to_owned(), "3".to_owned()], 2);
        assert_eq!(capped, ["2", "3"]);
    }

    #[test]
    fn help_lists_every_command_with_its_description() {
        let help = help_lines();
        for command in COMMANDS {
            assert!(
                help.contains(&format!("/{}", command.name)),
                "{}",
                command.name
            );
            assert!(help.contains(command.description));
        }
        for undocumented in ["/image", "/attach", "/info", "/about", "/approvals"] {
            assert!(help.contains(undocumented));
        }
    }

    #[test]
    fn table_has_no_duplicate_names() {
        let mut seen = std::collections::HashSet::new();
        for command in COMMANDS {
            for name in std::iter::once(&command.name).chain(command.aliases) {
                assert!(seen.insert(*name), "duplicate command name {name}");
            }
        }
    }

    /// Every arm of `run_slash`'s `match name` must be a name or alias in
    /// [`COMMANDS`], and every command in the table must have an arm, so the
    /// help/completion list cannot drift from the dispatcher.
    #[test]
    fn table_matches_run_slash_arms() {
        // Windows checkouts may use CRLF line endings.
        let source = include_str!("chat.rs").replace("\r\n", "\n");
        let start = source
            .find("async fn run_slash(")
            .expect("run_slash exists");
        let body = &source[start..];
        let arms_start = body.find("    match name {\n").expect("dispatch match");
        let arms = &body[arms_start..];
        let end = arms
            .find("other => return Err(format!(\"Unknown command")
            .expect("fallback arm");
        let mut handled = std::collections::HashSet::new();
        for line in arms[..end].lines() {
            // Arm heads sit at exactly eight spaces of indentation.
            if !line.starts_with("        \"") {
                continue;
            }
            let Some((head, _)) = line.split_once("=>") else {
                continue;
            };
            for literal in head.split('|') {
                let literal = literal.trim().trim_matches('"');
                if !literal.is_empty() {
                    handled.insert(literal.to_owned());
                }
            }
        }
        assert!(handled.len() > 30, "parsed too few arms: {handled:?}");
        let mut known = std::collections::HashSet::new();
        for command in COMMANDS {
            known.insert(command.name.to_owned());
            known.extend(command.aliases.iter().map(|alias| (*alias).to_owned()));
        }
        for name in &handled {
            assert!(
                known.contains(name) || REMOVED_COMMANDS.contains(&name.as_str()),
                "/{name} is handled but not in COMMANDS"
            );
        }
        for command in COMMANDS {
            assert!(
                handled.contains(command.name),
                "/{} is listed but has no run_slash arm",
                command.name
            );
        }
    }
}
