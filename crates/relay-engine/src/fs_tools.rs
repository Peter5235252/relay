//! Filesystem tools beyond plain read/write: `edit_file`, `grep`, `glob`, and
//! the diff previews shown in approval prompts.
//!
//! Everything here is synchronous and side-effect free except where noted, so
//! it is cheap to unit-test. The async agent loop calls into it (blocking work
//! runs on `spawn_blocking`).

use globset::{GlobBuilder, GlobMatcher};
use ignore::WalkBuilder;
use relay_core::{ToolCall, Workspace, canonicalize_lenient, is_sensitive_path};
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

/// Files larger than this are skipped by `grep`.
const GREP_MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Bytes inspected for NUL when detecting binary files.
const BINARY_SNIFF_BYTES: usize = 8 * 1024;
/// Matched lines are trimmed to this many characters.
const GREP_LINE_CHARS: usize = 300;
const GREP_DEFAULT_RESULTS: usize = 100;
const GREP_MAX_RESULTS: usize = 1000;
const GLOB_MAX_RESULTS: usize = 500;

/// Preview caps for approval prompts.
pub const PREVIEW_MAX_LINES: usize = 200;
pub const PREVIEW_MAX_BYTES: usize = 16 * 1024;
/// Files bigger than this are not diffed for a preview.
const PREVIEW_MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

// MARK: edit_file

/// Apply an exact-string edit in memory. Returns the new content and the
/// number of replacements made.
pub fn apply_edit(
    content: &str,
    old: &str,
    new: &str,
    replace_all: bool,
) -> Result<(String, usize), String> {
    if old.is_empty() {
        return Err("error: old_string must not be empty".to_owned());
    }
    if old == new {
        return Err("error: old_string and new_string are identical".to_owned());
    }
    let count = content.matches(old).count();
    if count == 0 {
        return Err("error: old_string not found in file".to_owned());
    }
    if count > 1 && !replace_all {
        return Err(format!(
            "error: old_string matches {count} times; add more context or set replace_all"
        ));
    }
    let updated = if replace_all {
        content.replace(old, new)
    } else {
        content.replacen(old, new, 1)
    };
    Ok((updated, if replace_all { count } else { 1 }))
}

struct EditArgs<'a> {
    path: &'a str,
    old: &'a str,
    new: &'a str,
    replace_all: bool,
}

fn edit_args(args: &serde_json::Value) -> Result<EditArgs<'_>, String> {
    let path = args
        .get("path")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if path.is_empty() {
        return Err("error: missing path".to_owned());
    }
    let old = args
        .get("old_string")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "error: missing old_string".to_owned())?;
    let new = args
        .get("new_string")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "error: missing new_string".to_owned())?;
    let replace_all = args
        .get("replace_all")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    Ok(EditArgs {
        path,
        old,
        new,
        replace_all,
    })
}

/// Execute `edit_file` relative to the process working directory.
pub fn run_edit_file(args: &serde_json::Value) -> String {
    run_edit_file_in(args, None)
}

/// Execute `edit_file`, resolving a relative path against the workspace.
/// Plan-mode gating is the caller's job.
pub fn run_edit_file_in(args: &serde_json::Value, workspace: Option<&Workspace>) -> String {
    let a = match edit_args(args) {
        Ok(a) => a,
        Err(e) => return e,
    };
    let target = resolve_in(workspace, a.path);
    let target_str = target.to_string_lossy();
    if let Err(e) = check_symlink_escape(&target_str) {
        return e;
    }
    let content = match std::fs::read_to_string(&target) {
        Ok(c) => c,
        Err(e) => return format!("error: {e}"),
    };
    match apply_edit(&content, a.old, a.new, a.replace_all) {
        Ok((updated, n)) => match std::fs::write(&target, updated) {
            Ok(()) => format!("edited {}: {n} replacement{}", a.path, plural(n)),
            Err(e) => format!("error: {e}"),
        },
        Err(e) => e,
    }
}

/// Resolve a tool path against the workspace root (when there is one).
pub fn resolve_in(workspace: Option<&Workspace>, path: &str) -> PathBuf {
    match workspace {
        Some(ws) => ws.resolve(path),
        None => PathBuf::from(path),
    }
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

// MARK: diff preview

/// Unified diff of `old` -> `new` with `--- path` / `+++ path` headers,
/// capped at [`PREVIEW_MAX_LINES`] lines / [`PREVIEW_MAX_BYTES`] bytes.
pub fn unified_diff_preview(path: &str, old: &str, new: &str) -> String {
    let diff = similar::TextDiff::from_lines(old, new);
    let text = diff
        .unified_diff()
        .context_radius(3)
        .header(path, path)
        .to_string();
    if text.is_empty() {
        return "(no changes)".to_owned();
    }
    cap_preview(&text)
}

fn cap_preview(text: &str) -> String {
    let total = text.lines().count();
    let mut out = String::new();
    let mut shown = 0usize;
    for line in text.lines() {
        if shown >= PREVIEW_MAX_LINES || out.len() + line.len() + 1 > PREVIEW_MAX_BYTES {
            break;
        }
        out.push_str(line);
        out.push('\n');
        shown += 1;
    }
    if shown < total {
        out.push_str(&format!("… {} more lines", total - shown));
    } else {
        out.pop();
    }
    out
}

/// Pure preview computation. `current` is the file's present contents, or
/// `None` when it does not exist. Returns `None` for tools without a preview.
pub fn preview_for(name: &str, args: &serde_json::Value, current: Option<&str>) -> Option<String> {
    match name {
        "write_file" => {
            let path = args
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let content = args.get("content").and_then(|v| v.as_str()).unwrap_or("");
            Some(unified_diff_preview(path, current.unwrap_or(""), content))
        }
        "edit_file" => {
            let a = match edit_args(args) {
                Ok(a) => a,
                Err(e) => return Some(e),
            };
            let Some(current) = current else {
                return Some("error: file not found".to_owned());
            };
            Some(match apply_edit(current, a.old, a.new, a.replace_all) {
                Ok((updated, _)) => unified_diff_preview(a.path, current, &updated),
                Err(e) => e,
            })
        }
        _ => None,
    }
}

/// Preview for an approval prompt: reads the target file from disk and defers
/// to [`preview_for`]. `None` for tools that have no preview.
pub fn approval_preview(call: &ToolCall, workspace: Option<&Workspace>) -> Option<String> {
    if !matches!(call.name.as_str(), "write_file" | "edit_file") {
        return None;
    }
    let path = call
        .arguments
        .get("path")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if path.is_empty() {
        return preview_for(&call.name, &call.arguments, None);
    }
    let path = resolve_in(workspace, path);
    match std::fs::metadata(&path) {
        Ok(m) if m.len() > PREVIEW_MAX_FILE_BYTES => Some("(file too large to preview)".to_owned()),
        Ok(_) => match std::fs::read_to_string(&path) {
            Ok(content) => preview_for(&call.name, &call.arguments, Some(&content)),
            Err(e) => Some(format!("error: {e}")),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            preview_for(&call.name, &call.arguments, None)
        }
        Err(e) => Some(format!("error: {e}")),
    }
}

// MARK: walking

/// Resolved search root: the path as the model gave it (for display) plus its
/// canonical form (for sensitivity checks).
struct SearchRoot {
    given: PathBuf,
    canonical: PathBuf,
    /// Workspace root to strip from displayed paths when the model gave a
    /// relative path (so output stays relative, as before).
    display_base: Option<PathBuf>,
}

/// Refuse a path that looks harmless but resolves (through symlinks) to a
/// protected location. `should_auto_approve` only sees the string the model
/// gave; this closes the gap at execution time. A path that is itself
/// sensitive is left alone (it can only get here through explicit approval),
/// and a path that cannot be resolved falls through to the normal I/O error.
pub fn check_symlink_escape(given: &str) -> Result<(), String> {
    if is_sensitive_path(given) {
        return Ok(());
    }
    // A file that does not exist yet (write_file) is judged by its nearest
    // existing ancestor, so a symlinked parent directory is caught too.
    let Some(canonical) = canonicalize_lenient(Path::new(given)) else {
        return Ok(());
    };
    if is_sensitive_entry(&canonical) {
        return Err(format!(
            "error: {given} resolves to a protected location ({}); pass the real path to request explicit approval",
            canonical.display()
        ));
    }
    Ok(())
}

fn search_root(
    args: &serde_json::Value,
    workspace: Option<&Workspace>,
) -> Result<SearchRoot, String> {
    let given = args
        .get("path")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .unwrap_or(".");
    let resolved = resolve_in(workspace, given);
    let resolved_str = resolved.to_string_lossy();
    check_symlink_escape(&resolved_str)?;
    let canonical = std::fs::canonicalize(&resolved).map_err(|e| format!("error: {given}: {e}"))?;
    let display_base = workspace
        .filter(|_| Path::new(given).is_relative())
        .map(|ws| ws.root().to_path_buf());
    Ok(SearchRoot {
        given: resolved,
        canonical,
        display_base,
    })
}

/// Is this (absolute) path off limits to searches?
fn is_sensitive_entry(path: &Path) -> bool {
    is_sensitive_path(&path.to_string_lossy())
}

/// A walker over `root` that respects ignore files (even outside git repos),
/// skips hidden entries, does not follow symlinks, and prunes sensitive paths.
fn build_walker(root: &SearchRoot) -> ignore::Walk {
    let given = root.given.clone();
    let canonical = root.canonical.clone();
    WalkBuilder::new(&root.given)
        .require_git(false)
        .follow_links(false)
        .filter_entry(move |entry| {
            if entry.depth() == 0 {
                return true;
            }
            let abs = match entry.path().strip_prefix(&given) {
                Ok(rel) => canonical.join(rel),
                Err(_) => entry.path().to_path_buf(),
            };
            !is_sensitive_entry(&abs)
        })
        .build()
}

fn display_path(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    s.strip_prefix("./").map(str::to_owned).unwrap_or(s)
}

fn compile_glob(pattern: &str, literal_separator: bool) -> Result<GlobMatcher, String> {
    GlobBuilder::new(pattern)
        .literal_separator(literal_separator)
        .build()
        .map(|g| g.compile_matcher())
        .map_err(|e| format!("error: invalid glob `{pattern}`: {e}"))
}

// MARK: grep

/// Execute `grep` relative to the process working directory.
pub fn run_grep(args: &serde_json::Value, cancel: &CancellationToken) -> String {
    run_grep_in(args, cancel, None)
}

/// Execute `grep`; `path` defaults to the workspace root. Blocking; call from
/// `spawn_blocking`.
pub fn run_grep_in(
    args: &serde_json::Value,
    cancel: &CancellationToken,
    workspace: Option<&Workspace>,
) -> String {
    let pattern = args.get("pattern").and_then(|v| v.as_str()).unwrap_or("");
    if pattern.is_empty() {
        return "error: missing pattern".to_owned();
    }
    let case_insensitive = args
        .get("case_insensitive")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let re = match regex::RegexBuilder::new(pattern)
        .case_insensitive(case_insensitive)
        .build()
    {
        Ok(re) => re,
        Err(e) => return format!("error: invalid regex: {e}"),
    };
    let max = args
        .get("max_results")
        .and_then(|v| v.as_u64())
        .map(|n| n.clamp(1, GREP_MAX_RESULTS as u64) as usize)
        .unwrap_or(GREP_DEFAULT_RESULTS);
    let file_glob = match args
        .get("glob")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|g| !g.is_empty())
    {
        Some(g) => match compile_glob(g, false) {
            Ok(m) => Some((m, g.contains('/'))),
            Err(e) => return e,
        },
        None => None,
    };
    let root = match search_root(args, workspace) {
        Ok(r) => r,
        Err(e) => return e,
    };

    let mut lines: Vec<String> = Vec::new();
    let mut truncated = false;
    'walk: for entry in build_walker(&root).flatten() {
        if cancel.is_cancelled() {
            return "error: cancelled".to_owned();
        }
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let path = entry.path();
        if let Some((matcher, whole_path)) = &file_glob {
            let rel = path.strip_prefix(&root.given).unwrap_or(path);
            let hit = if *whole_path {
                matcher.is_match(display_path(rel))
            } else {
                path.file_name().is_some_and(|n| matcher.is_match(n))
            };
            if !hit {
                continue;
            }
        }
        if entry.metadata().map(|m| m.len()).unwrap_or(0) > GREP_MAX_FILE_BYTES {
            continue;
        }
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        if bytes.len() as u64 > GREP_MAX_FILE_BYTES
            || bytes[..bytes.len().min(BINARY_SNIFF_BYTES)].contains(&0)
        {
            continue;
        }
        let shown = display_path(match &root.display_base {
            Some(base) => path.strip_prefix(base).unwrap_or(path),
            None => path,
        });
        for (idx, raw) in bytes.split(|b| *b == b'\n').enumerate() {
            let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
            let text = String::from_utf8_lossy(raw);
            if re.is_match(&text) {
                if lines.len() >= max {
                    truncated = true;
                    break 'walk;
                }
                lines.push(format!(
                    "{shown}:{}: {}",
                    idx + 1,
                    trim_line(text.trim_end(), GREP_LINE_CHARS)
                ));
            }
        }
    }
    if lines.is_empty() {
        return "no matches".to_owned();
    }
    let mut out = lines.join("\n");
    if truncated {
        out.push_str(&format!(
            "\n[results limited to {max}; narrow the pattern or path, or raise max_results]"
        ));
    }
    out
}

fn trim_line(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(max_chars).collect();
    out.push('…');
    out
}

// MARK: glob

/// Execute `glob` relative to the process working directory.
pub fn run_glob(args: &serde_json::Value, cancel: &CancellationToken) -> String {
    run_glob_in(args, cancel, None)
}

/// Execute `glob`; `path` defaults to the workspace root. Blocking; call from
/// `spawn_blocking`.
pub fn run_glob_in(
    args: &serde_json::Value,
    cancel: &CancellationToken,
    workspace: Option<&Workspace>,
) -> String {
    let pattern = args
        .get("pattern")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    if pattern.is_empty() {
        return "error: missing pattern".to_owned();
    }
    let matcher = match compile_glob(pattern, true) {
        Ok(m) => m,
        Err(e) => return e,
    };
    let root = match search_root(args, workspace) {
        Ok(r) => r,
        Err(e) => return e,
    };
    let mut found: Vec<String> = Vec::new();
    for entry in build_walker(&root).flatten() {
        if cancel.is_cancelled() {
            return "error: cancelled".to_owned();
        }
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let rel = display_path(
            entry
                .path()
                .strip_prefix(&root.given)
                .unwrap_or(entry.path()),
        );
        if matcher.is_match(&rel) {
            found.push(rel);
        }
    }
    if found.is_empty() {
        return "no matches".to_owned();
    }
    found.sort();
    let total = found.len();
    found.truncate(GLOB_MAX_RESULTS);
    let mut out = found.join("\n");
    if total > GLOB_MAX_RESULTS {
        out.push_str(&format!(
            "\n[{} more matches not shown; showing first {GLOB_MAX_RESULTS}]",
            total - GLOB_MAX_RESULTS
        ));
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tmp() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("relay-fs")
            .tempdir()
            .unwrap()
    }

    fn write(dir: &Path, rel: &str, content: impl AsRef<[u8]>) {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    fn grep(dir: &Path, extra: serde_json::Value) -> String {
        let mut args = json!({"path": dir.to_str().unwrap()});
        for (k, v) in extra.as_object().unwrap() {
            args[k] = v.clone();
        }
        run_grep(&args, &CancellationToken::new())
    }

    fn glob(dir: &Path, pattern: &str) -> String {
        run_glob(
            &json!({"pattern": pattern, "path": dir.to_str().unwrap()}),
            &CancellationToken::new(),
        )
    }

    // edit_file

    #[test]
    fn apply_edit_cases() {
        let (s, n) = apply_edit("a b c", "b", "X", false).unwrap();
        assert_eq!((s.as_str(), n), ("a X c", 1));
        assert!(
            apply_edit("a b c", "z", "X", false)
                .unwrap_err()
                .contains("not found")
        );
        let e = apply_edit("b b b", "b", "X", false).unwrap_err();
        assert!(
            e.contains("matches 3 times") && e.contains("replace_all"),
            "{e}"
        );
        let (s, n) = apply_edit("b b b", "b", "X", true).unwrap();
        assert_eq!((s.as_str(), n), ("X X X", 3));
        assert!(
            apply_edit("a", "a", "a", false)
                .unwrap_err()
                .contains("identical")
        );
        assert!(
            apply_edit("a", "", "x", false)
                .unwrap_err()
                .contains("empty")
        );
    }

    #[test]
    fn edit_file_preserves_rest_of_file() {
        let d = tmp();
        let content = "line1\r\nfoo bar\r\n\tindented é\r\nno newline at end";
        write(d.path(), "f.txt", content);
        let p = d.path().join("f.txt");
        let out = run_edit_file(&json!({
            "path": p.to_str().unwrap(), "old_string": "foo bar", "new_string": "baz"
        }));
        assert!(out.contains("1 replacement"), "{out}");
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "line1\r\nbaz\r\n\tindented é\r\nno newline at end"
        );
    }

    #[test]
    fn edit_file_errors_leave_file_untouched() {
        let d = tmp();
        write(d.path(), "f.txt", "x y x");
        let p = d.path().join("f.txt");
        let path = p.to_str().unwrap();
        let out = run_edit_file(&json!({"path": path, "old_string": "x", "new_string": "z"}));
        assert!(out.contains("matches 2 times"), "{out}");
        let out = run_edit_file(&json!({"path": path, "old_string": "q", "new_string": "z"}));
        assert!(out.contains("not found"), "{out}");
        let out = run_edit_file(&json!({"path": path, "old_string": "x", "new_string": "x"}));
        assert!(out.contains("identical"), "{out}");
        let out =
            run_edit_file(&json!({"path": "/no/such/file", "old_string": "x", "new_string": "z"}));
        assert!(out.starts_with("error:"), "{out}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "x y x");
        let out = run_edit_file(
            &json!({"path": path, "old_string": "x", "new_string": "z", "replace_all": true}),
        );
        assert!(out.contains("2 replacements"), "{out}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "z y z");
    }

    // grep

    #[test]
    fn grep_lines_and_numbers() {
        let d = tmp();
        write(d.path(), "a.rs", "fn main() {}\nlet foo = 1;\nfoo()\n");
        write(d.path(), "sub/b.txt", "nothing\nfoo here\n");
        let out = grep(d.path(), json!({"pattern": "foo"}));
        let root = d.path().to_str().unwrap().replace('\\', "/");
        assert!(
            out.contains(&format!("{root}/a.rs:2: let foo = 1;")),
            "{out}"
        );
        assert!(out.contains(&format!("{root}/a.rs:3: foo()")), "{out}");
        assert!(
            out.contains(&format!("{root}/sub/b.txt:2: foo here")),
            "{out}"
        );
        assert_eq!(out.lines().count(), 3);
        assert_eq!(grep(d.path(), json!({"pattern": "zzz"})), "no matches");
    }

    #[test]
    fn grep_glob_filter_and_case() {
        let d = tmp();
        write(d.path(), "a.rs", "Hello\n");
        write(d.path(), "b.txt", "Hello\n");
        write(d.path(), "sub/c.rs", "hello\n");
        let out = grep(d.path(), json!({"pattern": "Hello", "glob": "*.rs"}));
        assert!(
            out.contains("a.rs:1") && !out.contains("b.txt") && !out.contains("c.rs"),
            "{out}"
        );
        let out = grep(
            d.path(),
            json!({"pattern": "hello", "glob": "*.rs", "case_insensitive": true}),
        );
        assert!(out.contains("a.rs:1") && out.contains("c.rs:1"), "{out}");
    }

    #[test]
    fn grep_max_results_cap() {
        let d = tmp();
        write(d.path(), "a.txt", "hit\n".repeat(10));
        let out = grep(d.path(), json!({"pattern": "hit", "max_results": 3}));
        assert_eq!(
            out.lines().filter(|l| l.contains("a.txt:")).count(),
            3,
            "{out}"
        );
        assert!(out.contains("results limited to 3"), "{out}");
        // Exactly at the limit: no note.
        let out = grep(d.path(), json!({"pattern": "hit", "max_results": 10}));
        assert!(!out.contains("limited"), "{out}");
        // Clamped to at least one.
        let out = grep(d.path(), json!({"pattern": "hit", "max_results": 0}));
        assert_eq!(
            out.lines().filter(|l| l.contains("a.txt:")).count(),
            1,
            "{out}"
        );
    }

    #[test]
    fn grep_invalid_regex_and_missing_pattern() {
        let d = tmp();
        let out = grep(d.path(), json!({"pattern": "("}));
        assert!(out.starts_with("error: invalid regex"), "{out}");
        let out = grep(d.path(), json!({"pattern": ""}));
        assert!(out.starts_with("error:"), "{out}");
        let out = run_grep(
            &json!({"pattern": "x", "path": "/definitely/not/here"}),
            &CancellationToken::new(),
        );
        assert!(out.starts_with("error:"), "{out}");
    }

    #[test]
    fn grep_skips_binary_and_large_files() {
        let d = tmp();
        write(d.path(), "bin.dat", b"needle\0\x01\x02");
        write(d.path(), "ok.txt", "needle\n");
        let big = format!("needle\n{}", "x".repeat(2 * 1024 * 1024 + 10));
        write(d.path(), "big.txt", big);
        let out = grep(d.path(), json!({"pattern": "needle"}));
        assert!(out.contains("ok.txt:1"), "{out}");
        assert!(
            !out.contains("bin.dat") && !out.contains("big.txt"),
            "{out}"
        );
    }

    #[test]
    fn grep_respects_gitignore_and_hidden() {
        let d = tmp();
        write(d.path(), ".gitignore", "ignored.txt\nbuild/\n");
        write(d.path(), "ignored.txt", "needle\n");
        write(d.path(), "build/out.txt", "needle\n");
        write(d.path(), ".hidden", "needle\n");
        write(d.path(), "kept.txt", "needle\n");
        let out = grep(d.path(), json!({"pattern": "needle"}));
        assert!(out.contains("kept.txt:1"), "{out}");
        assert!(
            !out.contains("ignored.txt") && !out.contains("build") && !out.contains(".hidden"),
            "{out}"
        );
    }

    #[test]
    fn grep_trims_long_lines() {
        let d = tmp();
        write(d.path(), "a.txt", format!("needle{}\n", "y".repeat(1000)));
        let out = grep(d.path(), json!({"pattern": "needle"}));
        let line = out.lines().next().unwrap();
        assert!(line.ends_with('…'), "{line}");
        assert!(line.chars().count() < d.path().to_str().unwrap().len() + 330);
    }

    #[test]
    fn grep_skips_sensitive_files() {
        let d = tmp();
        write(d.path(), "ok.txt", "secret-token\n");
        write(d.path(), "server.pem", "secret-token\n");
        write(d.path(), "tls.key", "secret-token\n");
        write(d.path(), "keys/id_rsa", "secret-token\n");
        write(d.path(), "keys/id_ed25519", "secret-token\n");
        write(d.path(), "home/.ssh/config", "secret-token\n");
        write(d.path(), "home/.aws/credentials", "secret-token\n");
        write(d.path(), "home/.local/share/relay/db", "secret-token\n");
        write(d.path(), ".env", "secret-token\n");
        let out = grep(d.path(), json!({"pattern": "secret-token"}));
        assert!(out.contains("ok.txt:1"), "{out}");
        assert_eq!(out.lines().count(), 1, "{out}");
    }

    #[test]
    fn grep_skips_sensitive_dirs_even_when_not_hidden() {
        // `.ssh` and friends are hidden, but `keychains` and the Relay data
        // dir path are caught only by the sensitive-path check.
        let d = tmp();
        write(d.path(), "ok.txt", "tok\n");
        write(d.path(), "Library/Keychains/login", "tok\n");
        let out = grep(d.path(), json!({"pattern": "tok"}));
        assert_eq!(out.lines().count(), 1, "{out}");
    }

    // glob

    #[test]
    fn glob_matches_and_sorts() {
        let d = tmp();
        write(d.path(), "z.rs", "");
        write(d.path(), "a.rs", "");
        write(d.path(), "sub/m.rs", "");
        write(d.path(), "sub/deep/n.rs", "");
        write(d.path(), "readme.md", "");
        assert_eq!(
            glob(d.path(), "**/*.rs"),
            "a.rs\nsub/deep/n.rs\nsub/m.rs\nz.rs"
        );
        assert_eq!(glob(d.path(), "*.rs"), "a.rs\nz.rs");
        assert_eq!(glob(d.path(), "sub/*.rs"), "sub/m.rs");
        assert_eq!(glob(d.path(), "*.nope"), "no matches");
        assert!(glob(d.path(), "[").starts_with("error: invalid glob"));
    }

    #[test]
    fn glob_cap_with_note() {
        let d = tmp();
        for i in 0..(GLOB_MAX_RESULTS + 5) {
            write(d.path(), &format!("f{i:04}.txt"), "");
        }
        let out = glob(d.path(), "*.txt");
        assert_eq!(out.lines().count(), GLOB_MAX_RESULTS + 1);
        assert!(out.contains("5 more matches"), "{out}");
        assert!(out.starts_with("f0000.txt"));
    }

    #[test]
    fn glob_skips_sensitive_and_ignored() {
        let d = tmp();
        write(d.path(), ".gitignore", "skipme.txt\n");
        write(d.path(), "skipme.txt", "");
        write(d.path(), "a.txt", "");
        write(d.path(), "server.pem", "");
        write(d.path(), "tls.key", "");
        write(d.path(), "keys/id_rsa", "");
        write(d.path(), "home/.ssh/id_rsa", "");
        write(d.path(), ".env.local", "");
        assert_eq!(glob(d.path(), "**/*"), "a.txt");
    }

    #[cfg(unix)]
    #[test]
    fn walks_do_not_follow_symlinks() {
        let d = tmp();
        let outside = tmp();
        write(outside.path(), "secret.txt", "needle\n");
        write(d.path(), "ok.txt", "needle\n");
        std::os::unix::fs::symlink(outside.path(), d.path().join("link")).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("secret.txt"),
            d.path().join("flink.txt"),
        )
        .unwrap();
        let out = grep(d.path(), json!({"pattern": "needle"}));
        assert_eq!(out.lines().count(), 1, "{out}");
        assert_eq!(glob(d.path(), "**/*"), "ok.txt");
    }

    #[test]
    fn cancelled_walk_returns_error() {
        let d = tmp();
        write(d.path(), "a.txt", "x\n");
        let tok = CancellationToken::new();
        tok.cancel();
        let args = json!({"pattern": "x", "path": d.path().to_str().unwrap()});
        assert_eq!(run_grep(&args, &tok), "error: cancelled");
        assert_eq!(run_glob(&args, &tok), "error: cancelled");
    }

    #[cfg(unix)]
    #[test]
    fn symlink_to_protected_location_is_refused() {
        let d = tmp();
        write(d.path(), "real/.ssh/id_rsa", "needle\n");
        write(d.path(), "real/.ssh/config", "needle\n");
        let base = d.path();
        let link_dir = base.join("innocent");
        let link_file = base.join("x");
        std::os::unix::fs::symlink(base.join("real/.ssh"), &link_dir).unwrap();
        std::os::unix::fs::symlink(base.join("real/.ssh/id_rsa"), &link_file).unwrap();
        let tok = CancellationToken::new();
        for link in [&link_dir, &link_file] {
            let a = json!({"pattern": "needle", "path": link.to_str().unwrap()});
            for out in [run_grep(&a, &tok), run_glob(&a, &tok)] {
                assert!(out.contains("resolves to a protected location"), "{out}");
            }
            assert!(check_symlink_escape(link.to_str().unwrap()).is_err());
        }
        // The real, explicitly sensitive path still works.
        let real = base.join("real/.ssh/id_rsa");
        let a = json!({"pattern": "needle", "path": real.to_str().unwrap()});
        assert!(run_grep(&a, &tok).contains("id_rsa:1"));
        assert!(check_symlink_escape(base.join("real/.ssh").to_str().unwrap()).is_ok());
        assert!(check_symlink_escape(real.to_str().unwrap()).is_ok());
        // Non-existent paths fall through to the normal error.
        assert!(check_symlink_escape("/no/such/path").is_ok());
    }

    // previews

    #[test]
    fn preview_edit_diff() {
        let current = "one\ntwo\nthree\nfour\n";
        let args = json!({"path": "f.txt", "old_string": "two", "new_string": "TWO"});
        let p = preview_for("edit_file", &args, Some(current)).unwrap();
        assert!(p.starts_with("--- f.txt\n+++ f.txt\n"), "{p}");
        assert!(p.contains("-two\n") && p.contains("+TWO"), "{p}");
        assert!(p.contains(" one\n") && p.contains(" three"), "{p}");
    }

    #[test]
    fn preview_new_file_diffs_against_empty() {
        let args = json!({"path": "new.txt", "content": "a\nb\n"});
        let p = preview_for("write_file", &args, None).unwrap();
        assert!(p.contains("+a\n+b"), "{p}");
        assert!(!p.contains("\n-"), "{p}");
        let same = preview_for(
            "write_file",
            &json!({"path":"n","content":"x\n"}),
            Some("x\n"),
        );
        assert_eq!(same.unwrap(), "(no changes)");
    }

    #[test]
    fn preview_failed_edit_shows_error() {
        let base = json!({"path": "f.txt", "old_string": "zzz", "new_string": "y"});
        let p = preview_for("edit_file", &base, Some("abc")).unwrap();
        assert!(p.contains("not found"), "{p}");
        let multi = json!({"path": "f.txt", "old_string": "a", "new_string": "y"});
        let p = preview_for("edit_file", &multi, Some("a a")).unwrap();
        assert!(p.contains("matches 2 times"), "{p}");
        let p = preview_for("edit_file", &base, None).unwrap();
        assert!(p.contains("not found"), "{p}");
        assert!(preview_for("read_file", &base, None).is_none());
    }

    #[test]
    fn preview_truncates_by_lines_and_bytes() {
        let new: String = (0..1000).map(|i| format!("line {i}\n")).collect();
        let p = unified_diff_preview("f", "", &new);
        assert_eq!(
            p.lines().count(),
            PREVIEW_MAX_LINES + 1,
            "{}",
            p.lines().count()
        );
        assert!(p.contains("more lines"), "{}", p.lines().last().unwrap());
        let wide: String = (0..100)
            .map(|_| format!("{}\n", "w".repeat(1000)))
            .collect();
        let p = unified_diff_preview("f", "", &wide);
        assert!(p.len() <= PREVIEW_MAX_BYTES + 64, "{}", p.len());
        assert!(p.contains("more lines"));
    }

    #[test]
    fn approval_preview_reads_disk() {
        let d = tmp();
        write(d.path(), "f.txt", "hello\nworld\n");
        let path = d.path().join("f.txt");
        let call = ToolCall {
            id: "1".into(),
            name: "edit_file".into(),
            arguments: json!({"path": path.to_str().unwrap(), "old_string": "world", "new_string": "there"}),
        };
        let p = approval_preview(&call, None).unwrap();
        assert!(p.contains("-world") && p.contains("+there"), "{p}");
        let call = ToolCall {
            id: "2".into(),
            name: "write_file".into(),
            arguments: json!({"path": d.path().join("none.txt").to_str().unwrap(), "content": "q\n"}),
        };
        assert!(approval_preview(&call, None).unwrap().contains("+q"));
        let call = ToolCall {
            id: "3".into(),
            name: "run_command".into(),
            arguments: json!({"command": "ls"}),
        };
        assert!(approval_preview(&call, None).is_none());
    }

    #[test]
    fn approval_preview_resolves_against_the_root() {
        let d = tmp();
        let ws = Workspace::new(d.path()).unwrap();
        write(d.path(), "p.txt", "old\n");
        let call = ToolCall {
            id: "1".into(),
            name: "edit_file".into(),
            arguments: json!({"path": "p.txt", "old_string": "old", "new_string": "new"}),
        };
        let p = approval_preview(&call, Some(&ws)).unwrap();
        assert!(p.contains("-old") && p.contains("+new"), "{p}");
        // Not found relative to the process cwd, so no workspace means error.
        assert!(approval_preview(&call, None).unwrap().starts_with("error"));
    }
}
