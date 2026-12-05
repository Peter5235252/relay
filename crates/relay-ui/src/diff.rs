//! Diffs for file-edit tool calls and approval previews: a small parser for
//! the unified diffs the engine produces, and a renderer with a line-number
//! gutter, success/danger tints and a "Show N more lines" cap.
//!
//! `gpui_component::diff` is a virtualized, stateful, self-scrolling viewer
//! sized for whole patches. A diff here is a handful of lines inside a
//! transcript row that already scrolls, so a plain renderer fits better.

use gpui_kit::component::{
    Sizable as _, Theme,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ClickEvent, IntoElement, ParentElement as _, SharedString, Styled as _,
    Window, div, px,
};

use crate::tokens::{RADIUS_XS, RelayPalette};

/// Lines shown before the "Show N more lines" toggle appears.
pub const DEFAULT_CAP: usize = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    Add,
    Del,
    Context,
    Hunk,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: LineKind,
    /// Line number in the old file, when the diff carries real positions.
    pub old: Option<u32>,
    /// Line number in the new file.
    pub new: Option<u32>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Diff {
    pub lines: Vec<DiffLine>,
    /// Whether the line numbers are real file positions. A diff rebuilt from
    /// an edit's old and new strings only knows positions inside the snippet,
    /// so it shows no gutter numbers.
    pub numbered: bool,
    /// Path from the `+++` header, when there is one.
    pub path: Option<String>,
    /// Trailing note such as "… 12 more lines" from a capped preview.
    pub note: Option<String>,
    pub added: usize,
    pub removed: usize,
}

impl Diff {
    /// Parse a unified diff. `None` when the text has no hunk (an error
    /// message, "(no changes)", "file too large").
    pub fn parse(text: &str, numbered: bool) -> Option<Self> {
        let mut diff = Self {
            numbered,
            ..Self::default()
        };
        let (mut old, mut new) = (0u32, 0u32);
        let mut in_hunk = false;
        for line in text.lines() {
            if !in_hunk {
                if let Some(path) = line.strip_prefix("+++ ") {
                    diff.path = Some(path.trim().to_owned()).filter(|p| !p.is_empty());
                    continue;
                }
                if line.starts_with("--- ") {
                    continue;
                }
            }
            if line.starts_with("@@") {
                let (o, n) = hunk_starts(line);
                (old, new) = (o, n);
                in_hunk = true;
                diff.lines.push(DiffLine {
                    kind: LineKind::Hunk,
                    old: None,
                    new: None,
                    text: line.to_owned(),
                });
                continue;
            }
            if !in_hunk {
                continue;
            }
            let (kind, body) = match line.as_bytes().first() {
                Some(b'+') => (LineKind::Add, &line[1..]),
                Some(b'-') => (LineKind::Del, &line[1..]),
                Some(b' ') => (LineKind::Context, &line[1..]),
                Some(b'\\') => continue,
                None => (LineKind::Context, ""),
                Some(_) => {
                    // "… N more lines" from a capped preview.
                    diff.note = Some(line.to_owned());
                    continue;
                }
            };
            let (old_no, new_no) = match kind {
                LineKind::Add => (None, Some(new)),
                LineKind::Del => (Some(old), None),
                _ => (Some(old), Some(new)),
            };
            match kind {
                LineKind::Add => {
                    new += 1;
                    diff.added += 1;
                }
                LineKind::Del => {
                    old += 1;
                    diff.removed += 1;
                }
                _ => {
                    old += 1;
                    new += 1;
                }
            }
            diff.lines.push(DiffLine {
                kind,
                old: old_no,
                new: new_no,
                text: body.to_owned(),
            });
        }
        in_hunk.then_some(diff)
    }

    /// The diff of an `edit_file` / `write_file` call as recorded in the
    /// transcript, rebuilt from its arguments (no file positions).
    pub fn from_tool_call(name: &str, args: &serde_json::Value) -> Option<Self> {
        let text = |key: &str| args.get(key).and_then(|v| v.as_str());
        let path = text("path").unwrap_or("").trim();
        let (old, new) = match name {
            "edit_file" => (text("old_string")?, text("new_string")?),
            "write_file" => ("", text("content")?),
            _ => return None,
        };
        let preview = relay_engine::fs_tools::unified_diff_preview(path, old, new);
        let mut diff = Self::parse(&preview, false)?;
        diff.path = Some(path.to_owned()).filter(|p| !p.is_empty());
        Some(diff)
    }
}

/// `@@ -12,5 +14,6 @@` to (12, 14).
fn hunk_starts(header: &str) -> (u32, u32) {
    let mut starts = header
        .split_whitespace()
        .filter_map(|part| {
            let rest = part.strip_prefix('-').or_else(|| part.strip_prefix('+'))?;
            rest.split(',').next()?.parse::<u32>().ok()
        })
        .take(2);
    (starts.next().unwrap_or(1), starts.next().unwrap_or(1))
}

/// `+3 -2` style summary for a row's right-aligned meta.
pub fn summary(diff: &Diff) -> String {
    format!("+{} \u{2212}{}", diff.added, diff.removed)
}

/// Render `diff`, showing `cap` lines unless `show_all`. `on_toggle` flips
/// the caller's expanded state when the toggle is clicked.
pub fn render(
    diff: &Diff,
    id: SharedString,
    show_all: bool,
    cap: usize,
    theme: &Theme,
    p: &RelayPalette,
    on_toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let total = diff.lines.len();
    let shown = if show_all { total } else { total.min(cap) };
    let hidden = total - shown;
    let gutter_width = if diff.numbered {
        let widest = diff
            .lines
            .iter()
            .flat_map(|line| [line.old, line.new])
            .flatten()
            .max()
            .unwrap_or(0);
        px(10. + 7. * widest.to_string().len().max(2) as f32)
    } else {
        px(0.)
    };

    let rows = diff.lines.iter().take(shown).map(|line| {
        let (tint, sign, sign_color) = match line.kind {
            LineKind::Add => (Some(p.success_soft()), "+", p.success),
            LineKind::Del => (Some(p.danger_soft()), "\u{2212}", p.danger),
            LineKind::Context => (None, " ", p.text_muted),
            LineKind::Hunk => (None, "", p.text_muted),
        };
        let number = |value: Option<u32>| {
            div()
                .flex_none()
                .w(gutter_width)
                .pr_2()
                .text_right()
                .text_color(p.text_muted.opacity(0.75))
                .child(SharedString::from(
                    value.map(|n| n.to_string()).unwrap_or_default(),
                ))
        };
        if line.kind == LineKind::Hunk {
            return h_flex()
                .w_full()
                .px_2()
                .py(px(2.))
                .text_color(p.text_muted)
                .child(SharedString::from(line.text.clone()))
                .into_any_element();
        }
        h_flex()
            .w_full()
            .items_start()
            .when_some(tint, |row, tint| row.bg(tint))
            .when(diff.numbered, |row| {
                row.child(number(line.old)).child(number(line.new))
            })
            .child(
                div()
                    .flex_none()
                    .w(px(18.))
                    .text_center()
                    .text_color(sign_color)
                    .child(sign),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .pr_2()
                    .whitespace_normal()
                    .text_color(p.text)
                    .child(SharedString::from(if line.text.is_empty() {
                        " ".to_owned()
                    } else {
                        line.text.clone()
                    })),
            )
            .into_any_element()
    });

    let toggle_label = if show_all {
        "Show less".to_owned()
    } else {
        format!("Show {hidden} more lines")
    };
    v_flex()
        .w_full()
        .min_w_0()
        .rounded(RADIUS_XS)
        .border_1()
        .border_color(p.border)
        .overflow_hidden()
        .font_family(theme.mono_font_family.clone())
        .text_size(px(12.))
        .line_height(px(18.))
        .child(v_flex().w_full().py_1().children(rows))
        .when_some(
            diff.note.clone().filter(|_| show_all || hidden == 0),
            |this, note| {
                this.child(
                    div()
                        .px_2()
                        .pb_1()
                        .text_color(p.text_muted)
                        .child(SharedString::from(note)),
                )
            },
        )
        .when(hidden > 0 || (show_all && total > cap), |this| {
            this.child(
                h_flex()
                    .px_1()
                    .py_0p5()
                    .border_t_1()
                    .border_color(p.border)
                    .child(
                        Button::new(id)
                            .ghost()
                            .xsmall()
                            .text_color(p.text_muted)
                            .label(toggle_label)
                            .on_click(on_toggle),
                    ),
            )
        })
        .into_any_element()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const SAMPLE: &str = "--- src/lib.rs\n+++ src/lib.rs\n@@ -10,4 +10,5 @@\n fn a() {}\n-    old();\n+    new();\n+    extra();\n fn b() {}\n… 3 more lines";

    #[test]
    fn parses_hunks_with_real_line_numbers() {
        let diff = Diff::parse(SAMPLE, true).unwrap();
        assert_eq!(diff.path.as_deref(), Some("src/lib.rs"));
        assert_eq!((diff.added, diff.removed), (2, 1));
        assert_eq!(diff.note.as_deref(), Some("… 3 more lines"));
        let kinds: Vec<_> = diff.lines.iter().map(|l| l.kind).collect();
        assert_eq!(
            kinds,
            [
                LineKind::Hunk,
                LineKind::Context,
                LineKind::Del,
                LineKind::Add,
                LineKind::Add,
                LineKind::Context
            ]
        );
        assert_eq!(diff.lines[1].old, Some(10));
        assert_eq!(diff.lines[1].new, Some(10));
        assert_eq!((diff.lines[2].old, diff.lines[2].new), (Some(11), None));
        assert_eq!((diff.lines[3].old, diff.lines[3].new), (None, Some(11)));
        assert_eq!((diff.lines[4].old, diff.lines[4].new), (None, Some(12)));
        assert_eq!((diff.lines[5].old, diff.lines[5].new), (Some(12), Some(13)));
    }

    #[test]
    fn text_without_a_hunk_is_not_a_diff() {
        assert!(Diff::parse("error: file not found", true).is_none());
        assert!(Diff::parse("(no changes)", true).is_none());
    }

    #[test]
    fn a_removed_line_that_looks_like_a_header_stays_a_removal() {
        let diff = Diff::parse("@@ -1,2 +1,1 @@\n--- not a header\n keep", true).unwrap();
        assert_eq!(diff.removed, 1);
        assert_eq!(diff.lines[1].text, "-- not a header");
    }

    #[test]
    fn edit_calls_rebuild_an_unnumbered_diff() {
        let args = serde_json::json!({
            "path": "a.rs",
            "old_string": "let x = 1;\n",
            "new_string": "let x = 2;\nlet y = 3;\n",
        });
        let diff = Diff::from_tool_call("edit_file", &args).unwrap();
        assert!(!diff.numbered);
        assert_eq!((diff.added, diff.removed), (2, 1));
        assert_eq!(diff.path.as_deref(), Some("a.rs"));
        assert!(Diff::from_tool_call("grep", &args).is_none());
    }

    #[test]
    fn write_calls_are_all_additions() {
        let args = serde_json::json!({ "path": "n.txt", "content": "a\nb\n" });
        let diff = Diff::from_tool_call("write_file", &args).unwrap();
        assert_eq!((diff.added, diff.removed), (2, 0));
    }

    #[test]
    fn summary_uses_a_real_minus() {
        let diff = Diff::parse(SAMPLE, true).unwrap();
        assert_eq!(summary(&diff), "+2 \u{2212}1");
    }
}
