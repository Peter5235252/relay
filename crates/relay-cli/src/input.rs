//! Terminal input for the REPL, on one dedicated thread.
//!
//! Blocking reads cannot be interrupted, so awaiting them directly would make
//! Ctrl-C unable to cut a prompt short. Instead one thread performs every
//! blocking read on request and hands the result to async code through a
//! channel. Awaiting a read can be abandoned (for example by `select!` against
//! Ctrl-C) without losing input: a read that is still outstanding is reused by
//! the next call, so what the user types next is delivered to the next prompt.
//!
//! Two kinds of read share the thread:
//!
//! - [`read_line`]: a plain cooked-mode line from stdin. Used for piped input,
//!   for approval answers, and whenever the line editor is unavailable.
//! - [`edit_line`]: the `reedline` editor (history, completion, multi-line
//!   input). Only used when stdin and stdout are both terminals. It puts the
//!   terminal in raw mode for the duration of the read, so Ctrl-C and Ctrl-D
//!   arrive as key events handled here instead of as signals.
//!
//! The REPL is strictly sequential: the next prompt is awaited before any
//! other output is produced, and the editor read has returned (raw mode off)
//! before a turn starts streaming, so nothing else writes while the editor
//! owns the terminal.

use std::collections::HashSet;
use std::io::{BufRead as _, IsTerminal as _, Write as _};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock, RwLock, mpsc};

use reedline::{
    ColumnarMenu, Completer, CompletionResult, Emacs, FileBackedHistory, History, HistoryItem,
    KeyCode, KeyModifiers, MenuBuilder as _, Prompt, PromptEditMode, PromptHistorySearch,
    PromptHistorySearchStatus, Reedline, ReedlineEvent, ReedlineMenu, Signal, Span, Suggestion,
    ValidationResult, Validator, default_emacs_keybindings,
};
use tokio::sync::Mutex;
use tokio::sync::mpsc as async_mpsc;

use crate::output;
use crate::slash::{self, CompletionData};

type Line = Result<Option<String>, String>;

/// Result of one editor read.
#[derive(Debug, PartialEq, Eq)]
pub enum Edit {
    /// A submitted message (continuations already joined).
    Line(String),
    /// Ctrl-D on an empty buffer.
    Eof,
    /// Ctrl-C on an empty buffer.
    Interrupted,
}

enum Request {
    Line,
    Edit(String),
}

enum Reply {
    Line(Line),
    /// `Err` carries why the editor became unavailable (probe or runtime).
    Edit(Result<Edit, String>),
}

const NONE: u8 = 0;
const LINE: u8 = 1;
const EDIT: u8 = 2;

struct Reader {
    request: mpsc::Sender<Request>,
    replies: Mutex<async_mpsc::UnboundedReceiver<Reply>>,
    /// Which kind of read the thread is currently performing, if any.
    outstanding: AtomicU8,
}

/// Remembered prompts (oldest first) and completion data for the editor.
struct Setup {
    history: Vec<String>,
}

static SETUP: StdMutex<Option<Setup>> = StdMutex::new(None);
static COMPLETION: OnceLock<Arc<RwLock<CompletionData>>> = OnceLock::new();
static EDITOR_ENABLED: AtomicBool = AtomicBool::new(false);

fn completion() -> &'static Arc<RwLock<CompletionData>> {
    COMPLETION.get_or_init(|| Arc::new(RwLock::new(CompletionData::default())))
}

fn reader() -> &'static Reader {
    static READER: OnceLock<Reader> = OnceLock::new();
    READER.get_or_init(|| {
        let (request, requests) = mpsc::channel::<Request>();
        let (sender, replies) = async_mpsc::unbounded_channel::<Reply>();
        std::thread::Builder::new()
            .name("relay-stdin".to_owned())
            .spawn(move || {
                let mut editor: Option<Reedline> = None;
                while let Ok(request) = requests.recv() {
                    let reply = match request {
                        Request::Line => Reply::Line(plain_read()),
                        Request::Edit(prompt) => Reply::Edit(edit_read(&mut editor, &prompt)),
                    };
                    if sender.send(reply).is_err() {
                        break;
                    }
                }
            })
            .ok();
        Reader {
            request,
            replies: Mutex::new(replies),
            outstanding: AtomicU8::new(NONE),
        }
    })
}

fn plain_read() -> Line {
    let mut line = String::new();
    match std::io::stdin().lock().read_line(&mut line) {
        Ok(0) => Ok(None),
        Ok(_) => Ok(Some(line)),
        Err(error) => Err(error.to_string()),
    }
}

/// Start a read of `kind` unless one is already outstanding, then wait for
/// the next reply. Cancel-safe: dropping the future leaves the read
/// outstanding for the next call.
async fn next_reply(kind: u8, request: impl FnOnce() -> Request) -> Result<Reply, String> {
    let reader = reader();
    if reader.outstanding.load(Ordering::SeqCst) == NONE {
        reader.outstanding.store(kind, Ordering::SeqCst);
        if reader.request.send(request()).is_err() {
            reader.outstanding.store(NONE, Ordering::SeqCst);
            return Err("input reader is unavailable".to_owned());
        }
    }
    let mut replies = reader.replies.lock().await;
    let reply = replies.recv().await;
    reader.outstanding.store(NONE, Ordering::SeqCst);
    reply.ok_or_else(|| "input reader stopped".to_owned())
}

/// Read one plain line (including its terminator). `None` means end of input.
///
/// Cancel-safe: dropping the future never loses a line.
pub async fn read_line() -> Result<Option<String>, String> {
    match next_reply(LINE, || Request::Line).await? {
        Reply::Line(line) => line,
        // A stale editor read finished while a plain line was wanted.
        Reply::Edit(Ok(Edit::Line(text))) => Ok(Some(format!("{text}\n"))),
        Reply::Edit(Ok(Edit::Eof)) => Ok(None),
        Reply::Edit(Ok(Edit::Interrupted)) => Ok(Some("\n".to_owned())),
        Reply::Edit(Err(error)) => Err(error),
    }
}

// MARK: Line editor

/// Environment variable that disables the line editor (plain input).
pub const NO_EDITOR_ENV: &str = "RELAY_NO_EDITOR";

const UNAVAILABLE_NOTE: &str = "line editor unavailable in this terminal; using plain input (set RELAY_NO_EDITOR=1 to silence)";

/// Is `RELAY_NO_EDITOR` set to a real value (anything non-empty except "0")?
pub fn env_opts_out(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        let value = value.trim();
        !value.is_empty() && value != "0"
    })
}

/// What the REPL should do about the line editor.
#[derive(Debug, PartialEq, Eq)]
enum Decision {
    /// Plain cooked-mode input, silently (opted out or not a usable terminal).
    Plain,
    /// Use the editor.
    Editor,
    /// Plain input because the editor turned out not to work here; say so.
    Fallback,
}

/// Pure decision logic. `probe` is the raw-mode probe result once it has run
/// (`None` before the first use of the editor).
fn decide_editor(
    env: Option<&str>,
    flag_no_editor: bool,
    term: Option<&str>,
    stdin_tty: bool,
    stdout_tty: bool,
    probe: Option<bool>,
) -> Decision {
    if flag_no_editor || env_opts_out(env) || !stdin_tty || !stdout_tty || term == Some("dumb") {
        return Decision::Plain;
    }
    match probe {
        Some(false) => Decision::Fallback,
        Some(true) | None => Decision::Editor,
    }
}

/// Turn the line editor on when stdin and stdout are terminals and the user
/// has not opted out (`--no-editor`, `RELAY_NO_EDITOR`).
///
/// `history` is the in-memory recall list, oldest first (see
/// [`slash::seed_history`]); it is never written to disk. Returns whether the
/// editor will be tried; the first read still probes that the terminal can
/// really enter raw mode and falls back to plain input if not.
pub fn configure_editor(history: Vec<String>, data: CompletionData, no_editor: bool) -> bool {
    let decision = decide_editor(
        std::env::var(NO_EDITOR_ENV).ok().as_deref(),
        no_editor,
        std::env::var("TERM").ok().as_deref(),
        std::io::stdin().is_terminal(),
        std::io::stdout().is_terminal(),
        None,
    );
    if decision != Decision::Editor {
        return false;
    }
    update_completion(data);
    if let Ok(mut setup) = SETUP.lock() {
        *setup = Some(Setup { history });
    }
    install_panic_hook();
    EDITOR_ENABLED.store(true, Ordering::SeqCst);
    true
}

/// Replace the data used for argument completion.
pub fn update_completion(data: CompletionData) {
    if let Ok(mut current) = completion().write() {
        *current = data;
    }
}

/// Read one message with the line editor.
///
/// `Ok(None)` means the editor is not in use (not configured, failed, or a
/// plain read is still pending from an abandoned approval prompt) and the
/// caller should read a plain line instead. Ctrl-C and Ctrl-D are handled
/// inside the editor read, so this future has nothing to race against.
pub async fn edit_line(prompt: &str) -> Result<Option<Edit>, String> {
    if !EDITOR_ENABLED.load(Ordering::SeqCst) {
        return Ok(None);
    }
    if reader().outstanding.load(Ordering::SeqCst) == LINE {
        // The pending cooked-mode read owns stdin; let the plain path take it.
        return Ok(None);
    }
    match next_reply(EDIT, || Request::Edit(prompt.to_owned())).await? {
        Reply::Edit(Ok(edit)) => Ok(Some(edit)),
        Reply::Edit(Err(error)) => {
            // The input thread already restored the terminal. From here on
            // every prompt uses plain input; nothing is left outstanding
            // (`next_reply` cleared it when this reply arrived).
            EDITOR_ENABLED.store(false, Ordering::SeqCst);
            tracing::warn!(%error, "line editor disabled");
            eprintln!("{}", output::err::dim(UNAVAILABLE_NOTE));
            Ok(None)
        }
        // A stale plain read finished; it is the user's line.
        Reply::Line(Ok(Some(line))) => Ok(Some(Edit::Line(
            line.trim_end_matches(['\r', '\n']).to_owned(),
        ))),
        Reply::Line(Ok(None)) => Ok(Some(Edit::Eof)),
        Reply::Line(Err(error)) => Err(error),
    }
}

/// Put the terminal back into its normal mode. Safe to call at any time.
pub fn restore_terminal() {
    if !EDITOR_ENABLED.load(Ordering::SeqCst) {
        return;
    }
    let _ = crossterm::terminal::disable_raw_mode();
}

/// Restores the terminal when dropped (normal return, `?`, or unwinding).
pub struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

fn install_panic_hook() {
    static INSTALLED: AtomicBool = AtomicBool::new(false);
    if INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }
    // Release builds abort on panic, which skips destructors, so the hook is
    // what guarantees the terminal is usable for the panic message and after.
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        reset_terminal_modes();
        previous(info);
    }));
}

/// Raw mode off, bracketed paste off, cursor visible.
fn reset_terminal_modes() {
    let _ = crossterm::terminal::disable_raw_mode();
    let mut stdout = std::io::stdout();
    let _ = stdout.write_all(b"\x1b[?2004l\x1b[?25h");
    let _ = stdout.flush();
}

/// Can the terminal really enter raw mode? Runs on the input thread before
/// the editor's first use and always restores the previous mode.
///
/// Some terminals accept the request without error yet never switch modes;
/// a read-back of the real mode catches the ones that visibly did not change.
fn probe_raw_mode() -> Result<(), String> {
    crossterm::terminal::enable_raw_mode().map_err(|error| format!("raw mode: {error}"))?;
    let effective = raw_mode_in_effect();
    let _ = crossterm::terminal::disable_raw_mode();
    match effective {
        Ok(true) => Ok(()),
        Ok(false) => Err("raw mode did not take effect".to_owned()),
        Err(error) => Err(format!("cannot read terminal mode: {error}")),
    }
}

/// Read the terminal state back and check line buffering and echo are off.
#[cfg(unix)]
fn raw_mode_in_effect() -> Result<bool, String> {
    use rustix::termios::{LocalModes, tcgetattr};
    let attrs = tcgetattr(std::io::stdin()).map_err(|error| error.to_string())?;
    Ok(!attrs
        .local_modes
        .intersects(LocalModes::ICANON | LocalModes::ECHO))
}

/// Read the console input mode back and check line input and echo are off.
#[cfg(windows)]
fn raw_mode_in_effect() -> Result<bool, String> {
    use crossterm_winapi::{ConsoleMode, Handle};
    const ENABLE_LINE_INPUT: u32 = 0x0002;
    const ENABLE_ECHO_INPUT: u32 = 0x0004;
    let handle = Handle::current_in_handle().map_err(|error| error.to_string())?;
    let mode = ConsoleMode::from(handle)
        .mode()
        .map_err(|error| error.to_string())?;
    Ok(mode & (ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT) == 0)
}

/// Disables raw mode when dropped, even if the editor unwinds.
struct RawModeGuard;

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

const HISTORY_CAPACITY: usize = 1000;
const MENU_NAME: &str = "completion_menu";

/// Build the in-memory history from seed entries (oldest first).
fn seeded_history(entries: &[String]) -> Result<FileBackedHistory, String> {
    // `new` has no backing file: nothing is ever written to disk.
    let mut history = FileBackedHistory::new(HISTORY_CAPACITY).map_err(|e| e.to_string())?;
    for entry in entries {
        history
            .save(HistoryItem::from_command_line(entry.clone()))
            .map_err(|error| error.to_string())?;
    }
    Ok(history)
}

fn build_editor(
    setup: Setup,
    continued: Arc<StdMutex<HashSet<String>>>,
) -> Result<Reedline, String> {
    let history = seeded_history(&setup.history)?;
    let mut keybindings = default_emacs_keybindings();
    keybindings.add_binding(
        KeyModifiers::NONE,
        KeyCode::Tab,
        ReedlineEvent::UntilFound(vec![
            ReedlineEvent::Menu(MENU_NAME.to_owned()),
            ReedlineEvent::MenuNext,
        ]),
    );
    keybindings.add_binding(
        KeyModifiers::SHIFT,
        KeyCode::BackTab,
        ReedlineEvent::MenuPrevious,
    );
    // The default keybindings already map Alt-Enter and Shift-Enter to
    // "insert newline" and Ctrl-R to reverse history search.
    let menu = ColumnarMenu::default().with_name(MENU_NAME);
    Ok(Reedline::create()
        .use_bracketed_paste(true)
        .with_ansi_colors(output::color_stdout())
        .with_history(Box::new(history))
        .with_completer(Box::new(ReplCompleter {
            data: Arc::clone(completion()),
        }))
        .with_menu(ReedlineMenu::EngineCompleter(Box::new(menu)))
        .with_quick_completions(true)
        .with_partial_completions(true)
        .with_validator(Box::new(ContinuationValidator { continued }))
        .with_edit_mode(Box::new(Emacs::new(keybindings))))
}

/// Runs on the input thread: one editor read, re-prompting after Ctrl-C on a
/// non-empty buffer.
fn edit_read(editor: &mut Option<Reedline>, prompt: &str) -> Result<Edit, String> {
    let continued = continued_lines();
    if editor.is_none() {
        probe_raw_mode()?;
        let setup = SETUP
            .lock()
            .ok()
            .and_then(|mut setup| setup.take())
            .ok_or_else(|| "line editor is not configured".to_owned())?;
        *editor = Some(build_editor(setup, Arc::clone(&continued))?);
    }
    let Some(editor) = editor.as_mut() else {
        return Err("line editor is not configured".to_owned());
    };
    let prompt = ReplPrompt::new(prompt);
    loop {
        if let Ok(mut lines) = continued.lock() {
            lines.clear();
        }
        let signal = {
            let _raw = RawModeGuard;
            editor.read_line(&prompt)
        };
        match signal {
            Ok(Signal::Success(text)) => {
                let lines = continued.lock().map(|set| set.clone()).unwrap_or_default();
                return Ok(Edit::Line(join_continuations(&text, &lines)));
            }
            // Non-empty: the editor already dropped the buffer; prompt again.
            Ok(Signal::CtrlC(buffer)) if !buffer.is_empty() => {}
            Ok(Signal::CtrlC(_)) => return Ok(Edit::Interrupted),
            Ok(Signal::CtrlD) => return Ok(Edit::Eof),
            Ok(_) => {}
            Err(error) => {
                // reedline may have left bracketed paste on or the cursor hidden.
                reset_terminal_modes();
                return Err(error.to_string());
            }
        }
    }
}

/// Lines the user continued with a trailing `\` during the current read.
///
/// Shared between the validator (which records them) and the joiner, so a
/// backslash that was merely pasted at the end of a line is left alone.
fn continued_lines() -> Arc<StdMutex<HashSet<String>>> {
    static LINES: OnceLock<Arc<StdMutex<HashSet<String>>>> = OnceLock::new();
    Arc::clone(LINES.get_or_init(|| Arc::new(StdMutex::new(HashSet::new()))))
}

/// Does the last line of the buffer end with a continuation backslash?
fn ends_with_continuation(buffer: &str) -> bool {
    buffer
        .rsplit('\n')
        .next()
        .is_some_and(|last| last.ends_with('\\'))
}

/// Drop the backslash from each line the user continued by hand.
fn join_continuations(text: &str, continued: &HashSet<String>) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out = String::with_capacity(text.len());
    for (index, line) in lines.iter().enumerate() {
        let has_next = index + 1 < lines.len();
        match line.strip_suffix('\\') {
            Some(stripped) if has_next && continued.contains(*line) => out.push_str(stripped),
            _ => out.push_str(line),
        }
        if has_next {
            out.push('\n');
        }
    }
    out
}

struct ContinuationValidator {
    continued: Arc<StdMutex<HashSet<String>>>,
}

impl Validator for ContinuationValidator {
    fn validate(&self, line: &str) -> ValidationResult {
        if !ends_with_continuation(line) {
            return ValidationResult::Complete;
        }
        if let (Ok(mut lines), Some(last)) = (self.continued.lock(), line.rsplit('\n').next()) {
            lines.insert(last.to_owned());
        }
        ValidationResult::Incomplete
    }
}

struct ReplCompleter {
    data: Arc<RwLock<CompletionData>>,
}

impl Completer for ReplCompleter {
    fn complete(&mut self, line: &str, pos: usize) -> CompletionResult {
        let candidates = match self.data.read() {
            Ok(data) => slash::complete(line, pos, &data, &slash::read_dir_entries),
            Err(_) => Vec::new(),
        };
        let suggestions: Vec<Suggestion> = candidates
            .into_iter()
            .map(|candidate| Suggestion {
                value: candidate.value,
                display_override: None,
                description: candidate.description,
                style: None,
                extra: None,
                span: Span {
                    start: candidate.start,
                    end: candidate.end,
                },
                append_whitespace: candidate.append_space,
                match_indices: None,
            })
            .collect();
        CompletionResult::fresh(suggestions)
    }
}

/// The `You ❯` prompt, coloured with the same helpers as the plain prompt.
struct ReplPrompt {
    left: String,
}

impl ReplPrompt {
    fn new(prompt: &str) -> Self {
        Self {
            left: output::bold(&output::cyan(prompt)),
        }
    }
}

impl Prompt for ReplPrompt {
    fn render_prompt_left(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed(&self.left)
    }

    fn render_prompt_right(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed("")
    }

    fn render_prompt_indicator(&self, _mode: PromptEditMode) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed("")
    }

    fn render_prompt_multiline_indicator(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Owned(output::style("… ", "2"))
    }

    fn render_prompt_history_search_indicator(
        &self,
        search: PromptHistorySearch,
    ) -> std::borrow::Cow<'_, str> {
        let label = match search.status {
            PromptHistorySearchStatus::Passing => "reverse-search",
            PromptHistorySearchStatus::Failing => "failing reverse-search",
        };
        std::borrow::Cow::Owned(output::style(&format!("({label}: {}) ", search.term), "2"))
    }

    // The prompt strings carry their own styling.
    fn get_prompt_color(&self) -> reedline::Color {
        reedline::Color::Default
    }

    fn get_indicator_color(&self) -> reedline::Color {
        reedline::Color::Default
    }

    fn get_prompt_multiline_color(&self) -> reedline::Color {
        reedline::Color::Default
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]
    use super::*;
    use reedline::{SearchDirection, SearchQuery};

    fn decide(
        env: Option<&str>,
        flag: bool,
        term: Option<&str>,
        tty: bool,
        probe: Option<bool>,
    ) -> Decision {
        decide_editor(env, flag, term, tty, tty, probe)
    }

    #[test]
    fn env_opt_out_accepts_any_value_but_empty_and_zero() {
        assert!(!env_opts_out(None));
        assert!(!env_opts_out(Some("")));
        assert!(!env_opts_out(Some("  ")));
        assert!(!env_opts_out(Some("0")));
        assert!(env_opts_out(Some("1")));
        assert!(env_opts_out(Some("true")));
    }

    #[test]
    fn editor_decision_covers_flag_env_term_tty_and_probe() {
        let xterm = Some("xterm-256color");
        assert_eq!(decide(None, false, xterm, true, None), Decision::Editor);
        assert_eq!(decide(None, false, None, true, None), Decision::Editor);
        assert_eq!(
            decide(None, false, xterm, true, Some(true)),
            Decision::Editor
        );
        assert_eq!(
            decide(None, false, xterm, true, Some(false)),
            Decision::Fallback
        );
        assert_eq!(decide(Some("1"), false, xterm, true, None), Decision::Plain);
        assert_eq!(
            decide(Some("0"), false, xterm, true, None),
            Decision::Editor
        );
        assert_eq!(decide(Some(""), false, xterm, true, None), Decision::Editor);
        assert_eq!(decide(None, true, xterm, true, None), Decision::Plain);
        // Opt-outs stay silent even if a probe had failed.
        assert_eq!(
            decide(Some("1"), false, xterm, true, Some(false)),
            Decision::Plain
        );
        assert_eq!(
            decide(None, false, Some("dumb"), true, None),
            Decision::Plain
        );
        assert_eq!(decide(None, false, xterm, false, None), Decision::Plain);
        assert_eq!(
            decide_editor(None, false, xterm, true, false, None),
            Decision::Plain
        );
    }

    #[test]
    fn continuation_detection_looks_at_the_last_line_only() {
        assert!(ends_with_continuation("abc \\"));
        assert!(ends_with_continuation("first\nsecond \\"));
        assert!(!ends_with_continuation("first \\\nsecond"));
        assert!(!ends_with_continuation(""));
    }

    #[test]
    fn typed_continuations_are_joined_and_pasted_backslashes_kept() {
        let mut continued = HashSet::new();
        continued.insert("typed \\".to_owned());
        assert_eq!(
            join_continuations("typed \\\nnext", &continued),
            "typed \nnext"
        );
        // A pasted shell snippet keeps its backslashes.
        assert_eq!(
            join_continuations("cmd \\\n  --flag", &continued),
            "cmd \\\n  --flag"
        );
        // A trailing backslash on the last line is never a continuation.
        assert_eq!(join_continuations("typed \\", &continued), "typed \\");
        assert_eq!(join_continuations("plain", &continued), "plain");
    }

    #[test]
    fn validator_asks_for_more_after_a_backslash_and_records_it() {
        let continued = Arc::new(StdMutex::new(HashSet::new()));
        let validator = ContinuationValidator {
            continued: Arc::clone(&continued),
        };
        assert!(matches!(
            validator.validate("hello"),
            ValidationResult::Complete
        ));
        assert!(matches!(
            validator.validate("a\nhello \\"),
            ValidationResult::Incomplete
        ));
        assert!(continued.lock().expect("lock").contains("hello \\"));
    }

    #[test]
    fn history_is_seeded_in_memory_oldest_first() {
        let entries = vec![
            "one".to_owned(),
            "two\nlines".to_owned(),
            "three".to_owned(),
        ];
        let history = seeded_history(&entries).expect("history");
        assert_eq!(history.count_all().expect("count"), 3);
        let all = history
            .search(SearchQuery::everything(SearchDirection::Forward, None))
            .expect("search");
        let lines: Vec<&str> = all.iter().map(|item| item.command_line.as_str()).collect();
        assert_eq!(lines, ["one", "two\nlines", "three"]);
    }

    #[test]
    fn seeding_from_a_store_feeds_the_history() {
        use relay_core::ChatMessage;
        use relay_store::{DatabaseKey, Store};
        let store = Store::open_in_memory(&DatabaseKey::new([7; 32])).expect("store");
        let id = store.create_conversation("claude-sonnet-5-5").expect("id");
        for text in ["first", "second", "second", "third"] {
            store
                .append_message(&id, &ChatMessage::user(text))
                .expect("append");
        }
        let texts = store.recent_user_texts(500).expect("texts");
        let seeded = slash::seed_history(texts, 500);
        assert_eq!(seeded, ["first", "second", "third"]);
        let history = seeded_history(&seeded).expect("history");
        assert_eq!(history.count_all().expect("count"), 3);
    }
}
