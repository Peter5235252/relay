//! Terminal output helpers shared by every CLI command.
//!
//! Relay keeps this deliberately small: no terminal UI framework, no ANSI
//! dependency, and no clipboard daemon of its own. When the user asks to copy
//! text, the CLI hands it to whichever native clipboard tool is installed.

use std::io::{IsTerminal as _, Write};
use std::process::{Command, Stdio};
use std::sync::{LazyLock, OnceLock};

use chrono::{DateTime, Local, Utc};
use serde::Serialize;
use syntect::easy::HighlightLines;
use syntect::highlighting::ThemeSet;
use syntect::parsing::SyntaxSet;
use syntect::util::as_24_bit_terminal_escaped;

static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(SyntaxSet::load_defaults_newlines);
static THEMES: LazyLock<ThemeSet> = LazyLock::new(ThemeSet::load_defaults);

/// Print pretty JSON to stdout.
pub fn json<T: Serialize>(value: &T) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value).map_err(|error| error.to_string())?;
    println!("{text}");
    Ok(())
}

/// Replace a leading home directory with `~`. Display only.
pub fn shorten_home(path: &std::path::Path, home: Option<&std::path::Path>) -> String {
    if let Some(home) = home
        && let Ok(rest) = path.strip_prefix(home)
    {
        return if rest.as_os_str().is_empty() {
            "~".to_owned()
        } else {
            format!("~{}{}", std::path::MAIN_SEPARATOR, rest.display())
        };
    }
    path.display().to_string()
}

/// The workspace root for display, with `$HOME` shown as `~`.
pub fn workspace_label(workspace: Option<&relay_core::Workspace>) -> String {
    let Some(workspace) = workspace else {
        return "(none)".to_owned();
    };
    let home = relay_core::platform::home_dir();
    let canonical_home = home.as_deref().and_then(|h| std::fs::canonicalize(h).ok());
    let root = workspace.root();
    for candidate in [canonical_home.as_deref(), home.as_deref()] {
        if let Some(candidate) = candidate
            && root.starts_with(candidate)
        {
            return shorten_home(root, Some(candidate));
        }
    }
    root.display().to_string()
}

/// Print a compact single-line JSON value (used inside tables and messages).
pub fn json_compact<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".to_owned())
}

/// Print an aligned, pipe-free table.
pub fn table(headers: &[&str], rows: &[Vec<String>]) {
    if rows.is_empty() {
        return;
    }
    let columns = headers.len();
    let mut widths: Vec<usize> = headers.iter().map(|header| width(header)).collect();
    for row in rows {
        for (index, cell) in row.iter().take(columns).enumerate() {
            widths[index] = widths[index].max(width(cell));
        }
    }
    let line = |cells: &[String]| {
        let mut out = String::new();
        for (index, cell) in cells.iter().take(columns).enumerate() {
            if index > 0 {
                out.push_str("  ");
            }
            out.push_str(cell);
            if index + 1 < columns {
                let pad = widths[index].saturating_sub(width(cell));
                out.extend(std::iter::repeat_n(' ', pad));
            }
        }
        println!("{}", out.trim_end());
    };
    line(
        &headers
            .iter()
            .map(|header| bold(header))
            .collect::<Vec<_>>(),
    );
    let underline: Vec<String> = widths.iter().map(|size| dim(&"─".repeat(*size))).collect();
    line(&underline);
    for row in rows {
        line(row);
    }
}

fn width(text: &str) -> usize {
    text.chars().count()
}

/// Shorten text to `max` characters, adding an ellipsis when clipped.
pub fn truncate(text: &str, max: usize) -> String {
    let single_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if single_line.chars().count() <= max {
        return single_line;
    }
    let mut out: String = single_line.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Ask a yes/no question. Destructive operations never proceed silently.
///
/// `assume_yes` is only set by an explicit `--yes` flag. A non-interactive
/// stdin is treated as "no" so a pipeline can never approve a deletion.
pub fn confirm(question: &str, assume_yes: bool) -> bool {
    ask(question, assume_yes, false)
}

/// Like [`confirm`], but the question is printed to stderr.
///
/// Used for tool approvals while stdout carries a machine-readable answer.
pub fn confirm_stderr(question: &str, assume_yes: bool) -> bool {
    ask(question, assume_yes, true)
}

fn ask(question: &str, assume_yes: bool, stderr: bool) -> bool {
    if assume_yes {
        return true;
    }
    if !std::io::stdin().is_terminal() {
        return false;
    }
    if stderr {
        eprint!("{question} [y/N] ");
        let _ = std::io::stderr().flush();
    } else {
        print!("{question} [y/N] ");
        let _ = std::io::stdout().flush();
    }
    let mut answer = String::new();
    if std::io::stdin().read_line(&mut answer).is_err() {
        return false;
    }
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// Local wall-clock timestamp for message headers.
pub fn local_time(time: DateTime<Utc>) -> String {
    time.with_timezone(&Local)
        .format("%Y-%m-%d %H:%M")
        .to_string()
}

/// Compact identifier used in session lists.
pub fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

/// Format an output cap. Zero means the model's own limit.
pub fn token_limit(count: u32) -> String {
    if count == 0 {
        "model default".to_owned()
    } else {
        relay_core::format_tokens_exact(u64::from(count))
    }
}

fn copy_with(program: &str, args: &[&str], text: &str) -> bool {
    let mut child = match Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return false,
    };
    let wrote = match child.stdin.take() {
        Some(mut stdin) => stdin.write_all(text.as_bytes()).is_ok(),
        None => false,
    };
    matches!(child.wait(), Ok(status) if wrote && status.success())
}

/// Copy text to the system clipboard through a native helper.
pub fn copy_to_clipboard(text: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        if copy_with("pbcopy", &[], text) {
            return Ok(());
        }
        Err("pbcopy could not copy to the clipboard".to_owned())
    }
    #[cfg(target_os = "windows")]
    {
        let shell = relay_core::platform::resolve_program("pwsh")
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "powershell.exe".to_owned());
        let script = "Set-Clipboard -Value ([Console]::In.ReadToEnd())";
        if copy_with(
            &shell,
            &["-NoProfile", "-NonInteractive", "-Command", script],
            text,
        ) {
            return Ok(());
        }
        Err("PowerShell could not copy to the clipboard".to_owned())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let candidates: [(&str, &[&str]); 3] = [
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ];
        for (program, args) in candidates {
            if copy_with(program, args, text) {
                return Ok(());
            }
        }
        Err("no clipboard tool found; install wl-clipboard, xclip, or xsel".to_owned())
    }
}

/// Dim ANSI text when stdout is a terminal.
pub fn dim(text: &str) -> String {
    style(text, "2")
}

/// Print a section heading.
pub fn heading(title: &str) {
    println!("{}", bold(&cyan(title)));
    println!("{}", dim(&"─".repeat(title.chars().count().max(8))));
}

/// Clear the visible screen and the terminal's scrollback.
pub fn clear_screen() {
    print!("\x1b[2J\x1b[3J\x1b[H");
    let _ = std::io::stdout().flush();
}

/// Read one line from stdin without echo when it is a terminal.
///
/// `rpassword` handles the terminal case. Piped input is read normally so
/// scripts can provide keys through stdin without exposing them in `ps`.
pub fn read_secret(prompt: &str) -> Result<String, String> {
    if std::io::stdin().is_terminal() {
        rpassword::prompt_password(prompt).map_err(|error| error.to_string())
    } else {
        eprint!("{prompt}");
        let _ = std::io::stderr().flush();
        let mut value = String::new();
        std::io::stdin()
            .read_line(&mut value)
            .map_err(|error| error.to_string())?;
        Ok(value.trim_end_matches(['\r', '\n']).to_owned())
    }
}

/// Explain why an interactive confirmation was refused.
pub fn cancelled() -> String {
    "cancelled (pass --yes to confirm non-interactively)".to_owned()
}

// MARK: Color and Markdown rendering

/// Pure color decision from environment values and the stream's TTY state.
///
/// Precedence: a non-empty `NO_COLOR` disables color, then a non-empty,
/// non-`0` `FORCE_COLOR` or `CLICOLOR_FORCE` enables it, then `TERM=dumb`
/// disables it, and otherwise color follows `is_terminal`.
pub fn color_decision(
    no_color: Option<&str>,
    force_color: Option<&str>,
    clicolor_force: Option<&str>,
    term: Option<&str>,
    is_terminal: bool,
) -> bool {
    let set = |value: Option<&str>| value.is_some_and(|value| !value.is_empty());
    let forced = |value: Option<&str>| value.is_some_and(|value| !value.is_empty() && value != "0");
    if set(no_color) {
        return false;
    }
    if forced(force_color) || forced(clicolor_force) {
        return true;
    }
    if term == Some("dumb") {
        return false;
    }
    is_terminal
}

fn color_for(is_terminal: bool) -> bool {
    let var = |name: &str| std::env::var(name).ok();
    color_decision(
        var("NO_COLOR").as_deref(),
        var("FORCE_COLOR").as_deref(),
        var("CLICOLOR_FORCE").as_deref(),
        var("TERM").as_deref(),
        is_terminal,
    )
}

/// Whether ANSI color should be emitted on stdout (answers, tables).
pub fn color_stdout() -> bool {
    static VALUE: OnceLock<bool> = OnceLock::new();
    *VALUE.get_or_init(|| color_for(std::io::stdout().is_terminal()))
}

/// Whether ANSI color should be emitted on stderr (chrome, notices).
pub fn color_stderr() -> bool {
    static VALUE: OnceLock<bool> = OnceLock::new();
    *VALUE.get_or_init(|| color_for(std::io::stderr().is_terminal()))
}

/// ANSI styling bound to one color decision.
#[derive(Clone, Copy)]
struct Ansi(bool);

impl Ansi {
    fn paint(self, text: &str, code: &str) -> String {
        if self.0 {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_owned()
        }
    }
    fn bold(self, text: &str) -> String {
        self.paint(text, "1")
    }
    fn dim(self, text: &str) -> String {
        self.paint(text, "2")
    }
    fn italic(self, text: &str) -> String {
        self.paint(text, "3")
    }
    fn blue(self, text: &str) -> String {
        self.paint(text, "34")
    }
    fn magenta(self, text: &str) -> String {
        self.paint(text, "35")
    }
    fn cyan(self, text: &str) -> String {
        self.paint(text, "36")
    }
}

/// Wrap text in an ANSI style when stdout colors are enabled.
pub fn style(text: &str, code: &str) -> String {
    Ansi(color_stdout()).paint(text, code)
}

pub fn bold(text: &str) -> String {
    style(text, "1")
}

pub fn red(text: &str) -> String {
    style(text, "31")
}

pub fn green(text: &str) -> String {
    style(text, "32")
}

pub fn cyan(text: &str) -> String {
    style(text, "36")
}

/// Styling for text written to stderr, decided by stderr's own TTY state.
pub mod err {
    use super::{Ansi, color_stderr};

    pub fn bold(text: &str) -> String {
        Ansi(color_stderr()).bold(text)
    }
    pub fn dim(text: &str) -> String {
        Ansi(color_stderr()).dim(text)
    }
    pub fn red(text: &str) -> String {
        Ansi(color_stderr()).paint(text, "31")
    }
    pub fn green(text: &str) -> String {
        Ansi(color_stderr()).paint(text, "32")
    }
    pub fn cyan(text: &str) -> String {
        Ansi(color_stderr()).cyan(text)
    }
}

/// Render Markdown to terminal-friendly text with syntax highlighting.
///
/// Implemented on top of [`MarkdownStream`] so streaming and one-shot
/// rendering can never diverge.
pub fn render_markdown(input: &str) -> String {
    let mut stream = MarkdownStream::new();
    let mut out = stream.push(input);
    out.push_str(&stream.finish());
    out
}

/// An open fenced code block waiting for its closing fence.
struct Fence {
    language: String,
    code: String,
}

/// Incremental Markdown renderer.
///
/// Text is buffered until a line is complete; complete lines are rendered
/// immediately. Fenced code blocks are buffered until the closing fence so
/// they can be highlighted as a unit. Everything returned by
/// [`push`](Self::push) ends in a newline, so the caller's output is always
/// at the start of a line between calls.
pub struct MarkdownStream {
    ansi: Ansi,
    partial: String,
    fence: Option<Fence>,
}

impl Default for MarkdownStream {
    fn default() -> Self {
        Self::new()
    }
}

impl MarkdownStream {
    /// A renderer using the stdout color decision.
    pub fn new() -> Self {
        Self::with_color(color_stdout())
    }

    /// A renderer with an explicit color choice.
    pub fn with_color(color: bool) -> Self {
        Self {
            ansi: Ansi(color),
            partial: String::new(),
            fence: None,
        }
    }

    /// Feed more text; returns the rendering of every line it completed.
    pub fn push(&mut self, chunk: &str) -> String {
        self.partial.push_str(chunk);
        let mut out = String::new();
        while let Some(newline) = self.partial.find('\n') {
            let rest = self.partial.split_off(newline + 1);
            let mut line = std::mem::replace(&mut self.partial, rest);
            line.pop();
            if line.ends_with('\r') {
                line.pop();
            }
            self.render_line(&line, &mut out);
        }
        out
    }

    /// Render a pending partial line now (terminated with a newline).
    ///
    /// Used before printing other output mid-stream. A partial line inside an
    /// open code fence stays buffered until the fence completes.
    pub fn flush_line(&mut self) -> String {
        let mut out = String::new();
        if self.fence.is_none() && !self.partial.is_empty() {
            let line = std::mem::take(&mut self.partial);
            self.render_line(&line, &mut out);
        }
        out
    }

    /// Flush the final partial line and any unterminated code fence.
    pub fn finish(&mut self) -> String {
        let mut out = String::new();
        if !self.partial.is_empty() {
            let line = std::mem::take(&mut self.partial);
            self.render_line(&line, &mut out);
        }
        if let Some(fence) = self.fence.take() {
            out.push_str(&fence.code);
        }
        out
    }

    fn render_line(&mut self, line: &str, out: &mut String) {
        let a = self.ansi;
        if let Some(rest) = line.strip_prefix("```") {
            match self.fence.take() {
                None => {
                    self.fence = Some(Fence {
                        language: rest.trim().to_owned(),
                        code: String::new(),
                    });
                }
                Some(fence) => out.push_str(&render_code_block(&fence.code, &fence.language, a)),
            }
            return;
        }
        if let Some(fence) = &mut self.fence {
            fence.code.push_str(line);
            fence.code.push('\n');
            return;
        }

        let trimmed = line.trim();
        if trimmed.is_empty() {
            out.push('\n');
            return;
        }
        if trimmed == "---" || trimmed == "***" || trimmed == "___" {
            out.push_str(&a.dim(&"─".repeat(48)));
            out.push('\n');
            return;
        }
        if let Some(rest) = trimmed.strip_prefix("### ") {
            out.push_str(&a.bold(&a.cyan(rest)));
            out.push('\n');
            return;
        }
        if let Some(rest) = trimmed.strip_prefix("## ") {
            out.push_str(&a.bold(&a.blue(rest)));
            out.push('\n');
            return;
        }
        if let Some(rest) = trimmed.strip_prefix("# ") {
            out.push_str(&a.bold(&a.magenta(rest)));
            out.push('\n');
            return;
        }
        if let Some(rest) = line.strip_prefix("> ") {
            out.push_str(&format!("{} {}\n", a.dim("│"), a.dim(rest)));
            return;
        }
        if let Some(rest) = line.strip_prefix(">") {
            out.push_str(&format!("{}{}\n", a.dim("│"), a.dim(rest)));
            return;
        }

        let indent = line.len() - line.trim_start().len();
        let indent_str = " ".repeat(indent);
        let body = line.trim_start();
        for marker in ["- ", "* ", "+ "] {
            if let Some(rest) = body.strip_prefix(marker) {
                out.push_str(&format!(
                    "{indent_str}{} {}\n",
                    a.cyan("•"),
                    format_inline(rest, a)
                ));
                return;
            }
        }
        // Numbered list.
        let mut number_end = 0;
        for (offset, ch) in body.char_indices() {
            if ch.is_ascii_digit() {
                number_end = offset + ch.len_utf8();
            } else if ch == '.' && number_end > 0 {
                let rest = body[number_end + 1..].trim_start();
                out.push_str(&format!(
                    "{indent_str}{} {}\n",
                    a.cyan(&body[..number_end + 1]),
                    format_inline(rest, a)
                ));
                return;
            } else {
                break;
            }
        }

        out.push_str(&format_inline(line, a));
        out.push('\n');
    }
}

fn render_code_block(code: &str, language: &str, a: Ansi) -> String {
    if !a.0 {
        let mut out = String::new();
        out.push_str(code);
        if !code.ends_with('\n') {
            out.push('\n');
        }
        return out;
    }
    let syntax_set = &*SYNTAXES;
    let theme_set = &*THEMES;
    let syntax = if language.is_empty() {
        syntax_set.find_syntax_plain_text()
    } else {
        syntax_set
            .find_syntax_by_token(language)
            .or_else(|| syntax_set.find_syntax_by_extension(language))
            .unwrap_or_else(|| syntax_set.find_syntax_plain_text())
    };
    let Some(theme) = theme_set
        .themes
        .get("base16-ocean.dark")
        .or_else(|| theme_set.themes.values().next())
    else {
        return format!("{code}\n");
    };
    let mut highlighter = HighlightLines::new(syntax, theme);
    let mut out = String::new();
    out.push_str(&a.dim("┌─"));
    if !language.is_empty() {
        out.push_str(&format!(" {} ", language));
    }
    out.push_str(&a.dim(&"─".repeat(36)));
    out.push('\n');
    for line in code.lines() {
        let ranges = highlighter
            .highlight_line(line, syntax_set)
            .unwrap_or_default();
        out.push_str("│ ");
        out.push_str(&as_24_bit_terminal_escaped(&ranges, true));
        out.push('\n');
    }
    out.push_str(&a.dim("└─"));
    out.push('\n');
    out.push_str("\x1b[0m");
    out
}

/// Find the closing `_` run for an underscore emphasis opened before `start`.
///
/// The closer must not follow whitespace and must not be followed by an
/// alphanumeric character, so `snake_case_name` never opens emphasis.
fn find_underscore_close(chars: &[char], needle: &[char], start: usize) -> Option<usize> {
    let mut from = start;
    while let Some(pos) = find_str(chars, needle, from) {
        let before_ok = pos > start && !chars[pos - 1].is_whitespace();
        let after = chars.get(pos + needle.len());
        if before_ok && !after.is_some_and(|ch| ch.is_alphanumeric() || *ch == '_') {
            return Some(pos);
        }
        from = pos + 1;
    }
    None
}

fn format_inline(text: &str, a: Ansi) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        // `_` may only open emphasis at a non-alphanumeric boundary.
        let underscore_open = chars[i] == '_' && (i == 0 || !chars[i - 1].is_alphanumeric());
        // Inline code.
        if chars[i] == '`'
            && let Some(end) = find_char(&chars, '`', i + 1)
        {
            let code: String = chars[i + 1..end].iter().collect();
            out.push_str(&a.cyan(&code));
            i = end + 1;
            continue;
        }
        // Bold with **.
        if i + 1 < chars.len()
            && chars[i] == '*'
            && chars[i + 1] == '*'
            && let Some(end) = find_str(&chars, &['*', '*'], i + 2)
        {
            let inner: String = chars[i + 2..end].iter().collect();
            out.push_str(&a.bold(&format_inline(&inner, a)));
            i = end + 2;
            continue;
        }
        // Bold with __.
        if underscore_open
            && i + 1 < chars.len()
            && chars[i + 1] == '_'
            && let Some(end) = find_underscore_close(&chars, &['_', '_'], i + 2)
        {
            let inner: String = chars[i + 2..end].iter().collect();
            out.push_str(&a.bold(&format_inline(&inner, a)));
            i = end + 2;
            continue;
        }
        // Italic with *.
        if chars[i] == '*'
            && let Some(end) = find_char(&chars, '*', i + 1)
        {
            let inner: String = chars[i + 1..end].iter().collect();
            out.push_str(&a.italic(&format_inline(&inner, a)));
            i = end + 1;
            continue;
        }
        // Italic with _.
        if underscore_open
            && chars
                .get(i + 1)
                .is_some_and(|ch| !ch.is_whitespace() && *ch != '_')
            && let Some(end) = find_underscore_close(&chars, &['_'], i + 1)
        {
            let inner: String = chars[i + 1..end].iter().collect();
            out.push_str(&a.italic(&format_inline(&inner, a)));
            i = end + 1;
            continue;
        }
        // Link [text](url).
        if chars[i] == '['
            && let Some(close) = find_char(&chars, ']', i + 1)
            && close + 1 < chars.len()
            && chars[close + 1] == '('
            && let Some(end) = find_char(&chars, ')', close + 2)
        {
            let text: String = chars[i + 1..close].iter().collect();
            let url: String = chars[close + 2..end].iter().collect();
            out.push_str(&format!(
                "{} {}",
                format_inline(&text, a),
                a.dim(&format!("({url})"))
            ));
            i = end + 1;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn find_char(chars: &[char], needle: char, start: usize) -> Option<usize> {
    chars[start..]
        .iter()
        .position(|&ch| ch == needle)
        .map(|pos| start + pos)
}

fn find_str(chars: &[char], needle: &[char], start: usize) -> Option<usize> {
    if needle.is_empty() || start + needle.len() > chars.len() {
        return None;
    }
    for pos in start..=chars.len() - needle.len() {
        if chars[pos..pos + needle.len()] == *needle {
            return Some(pos);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLES: &[&str] = &[
        "plain text\nsecond line",
        "# Title\n\nSome **bold** and `code` and *it*.\n\n- a\n- b\n  - nested\n1. one\n2. two\n",
        "intro\n```rust\nfn main() {}\n```\noutro\n",
        "> quote\n>tight\n---\n[link](http://x.y) end",
        "unterminated\n```py\nprint(1)\nprint(2)",
        "crlf line\r\nnext\r\n",
        "snake_case_name and _real_ italic",
        "",
        "\n\n",
    ];

    fn stream_in_chunks(input: &str, color: bool, size: usize) -> String {
        let mut stream = MarkdownStream::with_color(color);
        let chars: Vec<char> = input.chars().collect();
        let mut out = String::new();
        for chunk in chars.chunks(size) {
            out.push_str(&stream.push(&chunk.iter().collect::<String>()));
        }
        out.push_str(&stream.finish());
        out
    }

    fn whole(input: &str, color: bool) -> String {
        let mut stream = MarkdownStream::with_color(color);
        let mut out = stream.push(input);
        out.push_str(&stream.finish());
        out
    }

    #[test]
    fn chunking_never_changes_output() {
        for color in [false, true] {
            for sample in SAMPLES {
                let expected = whole(sample, color);
                for size in [1, 2, 3, 5, 7, 64] {
                    assert_eq!(
                        stream_in_chunks(sample, color, size),
                        expected,
                        "sample {sample:?} chunk {size} color {color}"
                    );
                }
            }
        }
    }

    #[test]
    fn render_markdown_matches_stream() {
        for sample in SAMPLES {
            assert_eq!(render_markdown(sample), whole(sample, color_stdout()));
        }
    }

    #[test]
    fn partial_line_is_buffered() {
        let mut stream = MarkdownStream::with_color(false);
        assert_eq!(stream.push("- hel"), "");
        assert_eq!(stream.push("lo\nwor"), "• hello\n");
        assert_eq!(stream.finish(), "wor\n");
    }

    #[test]
    fn mid_inline_code_split() {
        let mut stream = MarkdownStream::with_color(false);
        assert_eq!(stream.push("use `fo"), "");
        assert_eq!(stream.push("o` now\n"), "use foo now\n");
    }

    #[test]
    fn fence_is_held_until_closed() {
        let mut stream = MarkdownStream::with_color(false);
        assert_eq!(stream.push("```rust\nlet x"), "");
        assert_eq!(stream.push(" = 1;\n"), "");
        assert_eq!(stream.push("``"), "");
        assert_eq!(stream.push("`\nafter\n"), "let x = 1;\nafter\n");
        assert_eq!(stream.finish(), "");
    }

    #[test]
    fn unterminated_fence_flushes_on_finish() {
        let mut stream = MarkdownStream::with_color(false);
        assert_eq!(stream.push("```\nabc\ndef"), "");
        assert_eq!(stream.finish(), "abc\ndef\n");
        let mut stream = MarkdownStream::with_color(false);
        assert_eq!(stream.push("```\nabc\n"), "");
        assert_eq!(stream.finish(), "abc\n");
    }

    #[test]
    fn flush_line_terminates_partial_text() {
        let mut stream = MarkdownStream::with_color(false);
        assert_eq!(stream.push("Let me check"), "");
        assert_eq!(stream.flush_line(), "Let me check\n");
        assert_eq!(stream.flush_line(), "");
        assert_eq!(stream.push("more\n"), "more\n");
    }

    #[test]
    fn snake_case_is_not_italic() {
        let a = Ansi(true);
        assert_eq!(format_inline("snake_case_name", a), "snake_case_name");
        assert_eq!(format_inline("a_b_ c", a), "a_b_ c");
        assert_eq!(format_inline("self.__dict__x", a), "self.__dict__x");
        assert_eq!(format_inline("my__dunder__var", a), "my__dunder__var");
    }

    #[test]
    fn real_underscore_emphasis_still_works() {
        let a = Ansi(true);
        assert_eq!(
            format_inline("an _emphasised_ word", a),
            "an \x1b[3memphasised\x1b[0m word"
        );
        assert_eq!(format_inline("_x_.", a), "\x1b[3mx\x1b[0m.");
        assert_eq!(format_inline("a __bold__ b", a), "a \x1b[1mbold\x1b[0m b");
        assert_eq!(format_inline("_ spaced _", a), "_ spaced _");
    }

    #[test]
    fn color_decision_rules() {
        let d = color_decision;
        assert!(d(None, None, None, Some("xterm"), true));
        assert!(!d(None, None, None, Some("xterm"), false));
        assert!(!d(Some("1"), None, None, None, true));
        assert!(d(Some(""), None, None, None, true));
        assert!(!d(Some("1"), Some("1"), None, None, false));
        assert!(d(None, Some("1"), None, None, false));
        assert!(!d(None, Some("0"), None, None, false));
        assert!(!d(None, Some(""), None, None, false));
        assert!(d(None, None, Some("1"), Some("dumb"), false));
        assert!(!d(None, None, Some("0"), None, false));
        assert!(!d(None, None, None, Some("dumb"), true));
        assert!(d(None, None, None, None, true));
    }
}

#[cfg(test)]
mod workspace_label_tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn home_prefix_becomes_a_tilde() {
        let home = Path::new("home").join("me");
        let inside = home.join("proj");
        let sep = std::path::MAIN_SEPARATOR;
        assert_eq!(shorten_home(&inside, Some(&home)), format!("~{sep}proj"));
        assert_eq!(shorten_home(&home, Some(&home)), "~");
        let outside = Path::new("elsewhere").join("proj");
        assert_eq!(
            shorten_home(&outside, Some(&home)),
            outside.display().to_string()
        );
        assert_eq!(shorten_home(&inside, None), inside.display().to_string());
    }
}
