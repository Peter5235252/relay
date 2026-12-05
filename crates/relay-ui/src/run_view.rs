//! The agent run view: a turn's tool calls as a timeline with a status rail,
//! a run header, collapsible outputs, file-edit diffs and the inline approval
//! card.
//!
//! The pure parts (tool classification, headlines, previews) sit at the top
//! and are unit tested; the element builders follow.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    spinner::Spinner,
    v_flex,
};
use gpui_kit::prelude::{FluentBuilder as _, StatefulInteractiveElement as _};
use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, App, ClickEvent, ClipboardItem, Context, Hsla,
    InteractiveElement as _, IntoElement, ParentElement as _, SharedString, Styled as _, Window,
    div, px,
};
use relay_core::{ChatMessage, ContentBlock};

use crate::app::RelayApp;
use crate::diff::{self, Diff};
use crate::tokens::{self, RADIUS_SM, RADIUS_XS, RelayPalette};

/// Where one tool call stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StepState {
    Running,
    /// Blocked on the user's approval.
    Awaiting,
    Done,
    Failed,
    /// No result, and nothing is running (an interrupted turn).
    Stopped,
}

/// Lucide icon for a tool kind.
pub(crate) fn tool_icon(name: &str) -> IconName {
    match name {
        "run_command" => IconName::Terminal,
        "read_file" => IconName::FileText,
        "edit_file" => IconName::FilePen,
        "write_file" => IconName::FilePlus,
        "grep" => IconName::Search,
        "glob" => IconName::FolderSearch,
        "list_dir" => IconName::FolderOpen,
        "web_search" | "fetch_url" => IconName::Globe,
        "delegate" => IconName::Bot,
        n if n.starts_with("memory_") => IconName::Brain,
        _ => IconName::Wrench,
    }
}

/// Human title for a tool row.
pub(crate) fn tool_title(name: &str) -> String {
    match name {
        "run_command" => "Run command".to_owned(),
        "read_file" => "Read file".to_owned(),
        "edit_file" => "Edit file".to_owned(),
        "write_file" => "Write file".to_owned(),
        "grep" => "Search".to_owned(),
        "glob" => "Find files".to_owned(),
        "list_dir" => "List folder".to_owned(),
        "web_search" => "Web search".to_owned(),
        "fetch_url" => "Fetch page".to_owned(),
        "delegate" => "Delegate".to_owned(),
        "memory_save" => "Save memory".to_owned(),
        "memory_update" => "Update memory".to_owned(),
        "memory_forget" => "Forget memory".to_owned(),
        "memory_search" => "Search memory".to_owned(),
        other => other.replace('_', " "),
    }
}

/// Title of the approval card.
pub(crate) fn approval_title(name: &str) -> String {
    match name {
        "run_command" => "Relay wants to run a command".to_owned(),
        "edit_file" => "Relay wants to edit a file".to_owned(),
        "write_file" => "Relay wants to write a file".to_owned(),
        "fetch_url" => "Relay wants to fetch a page".to_owned(),
        "web_search" => "Relay wants to search the web".to_owned(),
        "delegate" => "Relay wants to delegate a task".to_owned(),
        other => format!("Relay wants to use {}", tool_title(other).to_lowercase()),
    }
}

/// The argument that says what a call is about: the command, path, pattern.
pub(crate) fn primary_arg(name: &str, args: &serde_json::Value) -> String {
    let field = |key: &str| {
        args.get(key)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_owned()
    };
    match name {
        "run_command" => field("command"),
        "grep" | "glob" => field("pattern"),
        "read_file" | "list_dir" | "write_file" | "edit_file" => field("path"),
        "web_search" | "memory_search" => field("query"),
        "fetch_url" => field("url"),
        "memory_save" => field("content"),
        "memory_update" => {
            let content = field("content");
            if content.is_empty() {
                field("id")
            } else {
                content
            }
        }
        "memory_forget" => field("id"),
        "delegate" => field("prompt"),
        _ => {
            let s = args.to_string();
            if s == "{}" || s == "null" {
                String::new()
            } else {
                truncate_preview(&s, 80)
            }
        }
    }
}

pub(crate) fn truncate_preview(s: &str, max: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= max {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

/// A short fact about a finished call for the row's right edge.
pub(crate) fn output_meta(name: &str, output: &str, is_error: bool) -> String {
    if is_error {
        return "failed".to_owned();
    }
    let lines = output.lines().filter(|l| !l.trim().is_empty()).count();
    let counted = |singular: &str, plural: &str| {
        format!("{lines} {}", if lines == 1 { singular } else { plural })
    };
    match name {
        "read_file" => counted("line", "lines"),
        "grep" if lines > 0 => counted("match", "matches"),
        "glob" if lines > 0 => counted("file", "files"),
        "list_dir" if lines > 0 => counted("entry", "entries"),
        _ => String::new(),
    }
}

/// The first `max_lines` lines of an error, each clipped, plus how many lines
/// were left out.
pub(crate) fn error_preview(output: &str, max_lines: usize) -> (String, usize) {
    let lines: Vec<&str> = output.lines().filter(|l| !l.trim().is_empty()).collect();
    let shown: Vec<String> = lines
        .iter()
        .take(max_lines)
        .map(|l| truncate_preview(l, 160))
        .collect();
    (shown.join("\n"), lines.len().saturating_sub(max_lines))
}

/// Overall state and one-line caption for a run of steps.
pub(crate) fn run_headline(states: &[StepState]) -> (StepState, String) {
    let total = states.len();
    let failed = states.iter().filter(|s| **s == StepState::Failed).count();
    let active = states
        .iter()
        .position(|s| matches!(s, StepState::Running | StepState::Awaiting));
    let steps = |n: usize| format!("{n} {}", if n == 1 { "step" } else { "steps" });
    if states.contains(&StepState::Awaiting) {
        let at = active.map_or(1, |i| i + 1);
        return (
            StepState::Awaiting,
            format!("Waiting for approval, step {at} of {total}"),
        );
    }
    if let Some(index) = active {
        return (
            StepState::Running,
            format!("Working, step {} of {total}", index + 1),
        );
    }
    if failed > 0 {
        return (
            StepState::Failed,
            format!("{}, {failed} failed", steps(total)),
        );
    }
    if states.contains(&StepState::Stopped) {
        return (StepState::Stopped, format!("{}, stopped", steps(total)));
    }
    (StepState::Done, steps(total))
}

/// Keep a long output from stalling layout; the full text still copies.
fn clip_output(output: &str) -> String {
    const MAX: usize = 20_000;
    if output.len() <= MAX {
        return output.to_owned();
    }
    let mut end = MAX;
    while !output.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n… output clipped", &output[..end])
}

/// One tool call, ready to render.
struct Step {
    id: String,
    name: String,
    args: serde_json::Value,
    /// `None` until the call finishes.
    output: Option<String>,
    state: StepState,
}

impl RelayApp {
    /// Whether the pending approval belongs to a tool call visible in the
    /// transcript, so its card renders there instead of above the composer.
    pub(crate) fn approval_is_inline(&self) -> bool {
        let Some(req) = &self.pending_approval else {
            return false;
        };
        self.messages.last().is_some_and(|message| {
            message.blocks.iter().any(
                |block| matches!(block, ContentBlock::ToolUse { id, .. } if *id == req.call.id),
            ) && !message.blocks.iter().any(
                |block| matches!(block, ContentBlock::ToolResult { id, .. } if *id == req.call.id),
            )
        })
    }

    fn toggle_listener(
        key: String,
        cx: &mut Context<Self>,
    ) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
        cx.listener(move |this, _, _, cx| {
            if !this.chat.expanded.remove(&key) {
                this.chat.expanded.insert(key.clone());
            }
            cx.notify();
        })
    }

    fn copy_button(id: String, text: String, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        Button::new(SharedString::from(id))
            .ghost()
            .xsmall()
            .icon(Icon::new(IconName::Copy))
            .tooltip("Copy")
            .on_click(cx.listener(move |_, _, window, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                window.push_notification("Copied to clipboard", cx);
            }))
    }

    /// Render the diff of a finished edit, rebuilt once and cached.
    fn step_diff(&mut self, message_id: &str, step: &Step) -> Option<Arc<Diff>> {
        let output = step.output.as_ref()?;
        let key = format!("{message_id}#diff-{}", step.id);
        if let Some(cached) = self.chat.diffs.get(&key) {
            return cached.clone();
        }
        let diff = if output.starts_with("error") {
            None
        } else {
            Diff::from_tool_call(&step.name, &step.args).map(Arc::new)
        };
        self.chat.diffs.insert(key, diff.clone());
        diff
    }

    /// A turn's run of tool calls: a muted caption and a plain list of rows.
    pub(crate) fn render_run(
        &mut self,
        message: &ChatMessage,
        indices: &[usize],
        results: &HashMap<String, (String, bool)>,
        streaming: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = tokens::palette(cx);
        let pending_id = self
            .pending_approval
            .as_ref()
            .map(|req| req.call.id.clone());
        let steps: Vec<Step> = indices
            .iter()
            .filter_map(|&index| match message.blocks.get(index)? {
                ContentBlock::ToolUse {
                    id,
                    name,
                    arguments,
                } => {
                    let result = results.get(id);
                    let state = match result {
                        Some((_, true)) => StepState::Failed,
                        Some(_) => StepState::Done,
                        None if !streaming => StepState::Stopped,
                        None if pending_id.as_deref() == Some(id.as_str()) => StepState::Awaiting,
                        None => StepState::Running,
                    };
                    Some(Step {
                        id: id.clone(),
                        name: name.clone(),
                        args: arguments.clone(),
                        output: result.map(|(output, _)| output.clone()),
                        state,
                    })
                }
                _ => None,
            })
            .collect();
        if steps.is_empty() {
            return div().into_any_element();
        }

        let states: Vec<StepState> = steps.iter().map(|s| s.state).collect();
        let (_, caption) = run_headline(&states);
        let mut rows = v_flex().w_full().gap(px(2.));
        for step in &steps {
            let row = self.render_step(&message.id, step, &p, cx);
            rows = rows.child(row);
        }
        v_flex()
            .w_full()
            .gap_1()
            .child(
                div()
                    .text_xs()
                    .text_color(p.text_muted)
                    .child(SharedString::from(caption)),
            )
            .child(rows)
            .into_any_element()
    }

    fn render_step(
        &mut self,
        message_id: &str,
        step: &Step,
        p: &RelayPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let key = format!("{message_id}#tool-{}", step.id);
        let awaiting = step.state == StepState::Awaiting;
        let failed = step.state == StepState::Failed;
        let expanded = self.chat.expanded.contains(&key);
        let diff = if failed {
            None
        } else {
            self.step_diff(message_id, step)
        };
        let output = step.output.clone().unwrap_or_default();
        let arg = primary_arg(&step.name, &step.args);

        let meta = match (&diff, step.output.as_ref(), step.state) {
            (_, _, StepState::Running) => "running".to_owned(),
            (_, _, StepState::Awaiting) => "waiting".to_owned(),
            (Some(diff), _, _) => diff::summary(diff),
            (None, Some(output), _) => output_meta(&step.name, output, false),
            _ => String::new(),
        };

        let has_body = diff.is_some() || !output.is_empty() || step.name == "run_command";
        let toggles = has_body && !awaiting;
        let header = h_flex()
            .id(SharedString::from(format!("step-{key}")))
            .w_full()
            .h(px(26.))
            .gap_2()
            .items_center()
            .rounded(RADIUS_XS)
            .when(toggles, |row| {
                row.cursor_pointer()
                    .hover(|row| row.bg(p.sunken.opacity(0.5)))
                    .on_click(Self::toggle_listener(key.clone(), cx))
            })
            .child(
                Icon::new(tool_icon(&step.name))
                    .small()
                    .text_color(p.text_muted),
            )
            .child(
                div()
                    .flex_none()
                    .text_sm()
                    .child(SharedString::from(tool_title(&step.name))),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_family(theme.mono_font_family.clone())
                    .text_sm()
                    .text_color(p.text_muted)
                    .child(SharedString::from(
                        arg.lines().next().unwrap_or("").to_owned(),
                    )),
            )
            .when(step.state == StepState::Running, |row| {
                row.child(
                    // The spinner animates only while the step runs.
                    Spinner::new().xsmall().color(p.text_muted),
                )
            })
            .when(failed, |row| {
                row.child(
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(p.danger)
                        .child("failed"),
                )
            })
            .when(!failed && !meta.is_empty(), |row| {
                row.child(
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(p.text_muted)
                        .child(SharedString::from(meta)),
                )
            })
            .when(toggles, |row| {
                row.child(
                    Icon::new(if expanded {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .size(px(12.))
                    .text_color(p.text_muted.opacity(0.7)),
                )
            });

        let mut body = v_flex().w_full().gap_2().pl(px(22.)).pb_1();
        let mut has_content = false;
        if awaiting {
            if let Some(card) = self.render_approval_card(false, cx) {
                body = body.child(card);
                has_content = true;
            }
        } else if expanded {
            has_content = true;
            if let Some(diff) = &diff {
                let toggle_key = format!("{key}#all");
                let show_all = self.chat.expanded.contains(&toggle_key);
                body = body.child(diff::render(
                    diff,
                    SharedString::from(format!("diff-toggle-{key}")),
                    show_all,
                    diff::DEFAULT_CAP,
                    &theme,
                    p,
                    Self::toggle_listener(toggle_key, cx),
                ));
            } else {
                if step.name == "run_command" && !arg.is_empty() {
                    // Command and output share one rule and one copy button.
                    body = body.child(self.code_box(
                        format!("cmd-{key}"),
                        &arg,
                        Some("$"),
                        (!output.is_empty()).then_some(output.as_str()),
                        p,
                        cx,
                    ));
                } else if !output.is_empty() {
                    body =
                        body.child(self.code_box(format!("out-{key}"), &output, None, None, p, cx));
                }
            }
        } else if failed && !output.is_empty() {
            has_content = true;
            let (preview, more) = error_preview(&output, 2);
            body = body.child(
                v_flex()
                    .w_full()
                    .border_l_1()
                    .border_color(p.danger.opacity(0.5))
                    .pl_3()
                    .font_family(theme.mono_font_family.clone())
                    .text_xs()
                    .text_color(p.text_muted)
                    .child(SharedString::from(preview))
                    .when(more > 0, |this| {
                        this.child(SharedString::from(format!("\u{2026} {more} more lines")))
                    }),
            );
        }

        v_flex()
            .w_full()
            .child(header)
            .when(has_content, |col| col.child(body))
            .into_any_element()
    }

    /// Mono text with a hairline on its left edge and a copy button.
    fn code_box(
        &mut self,
        id: String,
        text: &str,
        prompt: Option<&str>,
        output: Option<&str>,
        p: &RelayPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let color = if prompt.is_some() {
            p.text
        } else {
            p.text_muted
        };
        let shown = clip_output(text);
        let copy_text = output.unwrap_or(text).to_owned();
        let output = output.map(clip_output);
        div()
            .relative()
            .w_full()
            .child(
                div()
                    .id(SharedString::from(id.clone()))
                    .w_full()
                    .max_h(px(260.))
                    .overflow_y_scroll()
                    .border_l_1()
                    .border_color(p.border_strong)
                    .pl_3()
                    .pr_8()
                    .font_family(theme.mono_font_family.clone())
                    .text_size(px(12.))
                    .line_height(px(18.))
                    .text_color(color)
                    .whitespace_normal()
                    .when(output.is_some(), |this| this.gap_2().flex().flex_col())
                    .child(match prompt {
                        Some(prompt) => h_flex()
                            .gap_2()
                            .items_start()
                            .child(
                                div()
                                    .flex_none()
                                    .text_color(p.text_muted)
                                    .child(SharedString::from(prompt.to_owned())),
                            )
                            .child(div().flex_1().min_w_0().child(SharedString::from(shown)))
                            .into_any_element(),
                        None => div().child(SharedString::from(shown)).into_any_element(),
                    })
                    .when_some(output, |this, output| {
                        this.child(
                            div()
                                .text_color(p.text_muted)
                                .child(SharedString::from(output)),
                        )
                    }),
            )
            .child(
                div()
                    .absolute()
                    .top_0()
                    .right_0()
                    .opacity(0.6)
                    .child(Self::copy_button(format!("copy-{id}"), copy_text, cx)),
            )
            .into_any_element()
    }

    /// The pending approval as one hairline card, or `None` when nothing is
    /// pending. `show_target` adds the path line above a file diff; the
    /// timeline row already shows it.
    pub(crate) fn render_approval_card(
        &mut self,
        show_target: bool,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let theme = cx.theme().clone();
        let p = tokens::palette(cx);
        let req = self.pending_approval.as_ref()?;
        let name = req.call.name.clone();
        let args = req.call.arguments.clone();
        let preview = req.preview.clone();
        let agent = req.agent.clone();
        let arg = primary_arg(&name, &args);

        let mono_muted = |text: String, color: Hsla| {
            div()
                .font_family(theme.mono_font_family.clone())
                .text_xs()
                .text_color(color)
                .whitespace_normal()
                .child(SharedString::from(text))
        };

        let mut content = v_flex().w_full().gap_3().p_3().child(
            h_flex()
                .gap_2()
                .items_center()
                .child(div().size(px(6.)).flex_none().rounded_full().bg(p.warning))
                .child(
                    div()
                        .text_sm()
                        .child(SharedString::from(approval_title(&name))),
                )
                .when_some(agent, |this, agent| {
                    this.child(
                        div()
                            .text_xs()
                            .text_color(p.text_muted)
                            .child(SharedString::from(agent)),
                    )
                }),
        );

        let parsed = preview.as_deref().and_then(|text| Diff::parse(text, true));
        if let Some(diff) = parsed {
            if show_target && !arg.is_empty() {
                content = content.child(mono_muted(arg.clone(), p.text_muted));
            }
            let toggle_key = "approval#diff".to_owned();
            let show_all = self.chat.expanded.contains(&toggle_key);
            content = content.child(diff::render(
                &diff,
                SharedString::from("approval-diff-toggle"),
                show_all,
                diff::DEFAULT_CAP,
                &theme,
                &p,
                Self::toggle_listener(toggle_key, cx),
            ));
        } else if name == "run_command" {
            content = content.child(self.code_box(
                "approval-cmd".to_owned(),
                &arg,
                Some("$"),
                None,
                &p,
                cx,
            ));
        } else {
            if !arg.is_empty() {
                content = content.child(mono_muted(truncate_preview(&arg, 400), p.text_muted));
            }
            if let Some(text) = preview {
                let color = if text.starts_with("error") {
                    p.danger
                } else {
                    p.text_muted
                };
                content = content.child(mono_muted(truncate_preview(&text, 400), color));
            }
        }

        content = content.child(
            h_flex()
                .w_full()
                .justify_end()
                .gap_2()
                .child(
                    Button::new("deny-tool")
                        .ghost()
                        .small()
                        .label("Deny")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.respond_tool_approval(false, cx);
                        })),
                )
                .child(
                    Button::new("approve-tool")
                        .primary()
                        .small()
                        .label("Approve")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.respond_tool_approval(true, cx);
                        })),
                ),
        );

        // A short ease-out fade when the card appears (static under reduce-motion).
        Some(
            div()
                .w_full()
                .rounded(RADIUS_SM)
                .border_1()
                .border_color(p.border_strong)
                .bg(tokens::surface(&theme))
                .child(content)
                .with_animation(
                    "approval-card-in",
                    Animation::new(Duration::from_millis(140))
                        .with_easing(gpui_kit::ease_out_quint()),
                    |card, t| card.opacity(t),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn every_tool_kind_has_an_icon_and_a_title() {
        for name in [
            "run_command",
            "read_file",
            "edit_file",
            "write_file",
            "grep",
            "glob",
            "list_dir",
            "web_search",
            "fetch_url",
            "delegate",
            "memory_save",
            "memory_update",
            "memory_forget",
            "memory_search",
        ] {
            assert_ne!(tool_icon(name), IconName::Wrench, "{name}");
            assert!(!tool_title(name).is_empty());
            assert!(approval_title(name).starts_with("Relay wants to"));
        }
        assert_eq!(tool_icon("mystery"), IconName::Wrench);
        assert_eq!(tool_title("my_tool"), "my tool");
    }

    #[test]
    fn approval_titles_name_the_action() {
        assert_eq!(
            approval_title("run_command"),
            "Relay wants to run a command"
        );
        assert_eq!(approval_title("edit_file"), "Relay wants to edit a file");
    }

    #[test]
    fn primary_args_pick_the_defining_field() {
        assert_eq!(
            primary_arg("run_command", &json!({"command": " ls -la "})),
            "ls -la"
        );
        assert_eq!(
            primary_arg("grep", &json!({"pattern": "fn x", "path": "src"})),
            "fn x"
        );
        assert_eq!(primary_arg("edit_file", &json!({"path": "a.rs"})), "a.rs");
        assert_eq!(
            primary_arg("memory_save", &json!({"content": "Prefers tabs"})),
            "Prefers tabs"
        );
        assert_eq!(primary_arg("web_search", &json!({"query": "gpui"})), "gpui");
        assert_eq!(primary_arg("mystery", &json!({})), "");
        assert_eq!(primary_arg("mystery", &json!({"a": 1})), "{\"a\":1}");
    }

    #[test]
    fn meta_counts_results_and_flags_failures() {
        assert_eq!(output_meta("read_file", "a\nb\nc\n", false), "3 lines");
        assert_eq!(output_meta("grep", "one match", false), "1 match");
        assert_eq!(output_meta("grep", "", false), "");
        assert_eq!(output_meta("glob", "a\nb", false), "2 files");
        assert_eq!(output_meta("run_command", "ok", false), "");
        assert_eq!(output_meta("run_command", "boom", true), "failed");
    }

    #[test]
    fn error_previews_keep_the_first_lines() {
        let (text, more) = error_preview("a\n\nb\nc\nd\ne", 3);
        assert_eq!(text, "a\nb\nc");
        assert_eq!(more, 2);
        assert_eq!(error_preview("one", 3), ("one".to_owned(), 0));
    }

    #[test]
    fn headlines_track_the_run() {
        use StepState::*;
        assert_eq!(
            run_headline(&[Done, Done, Done]),
            (Done, "3 steps".to_owned())
        );
        assert_eq!(run_headline(&[Done]), (Done, "1 step".to_owned()));
        assert_eq!(
            run_headline(&[Done, Running, Running]),
            (Running, "Working, step 2 of 3".to_owned())
        );
        assert_eq!(
            run_headline(&[Done, Awaiting]),
            (Awaiting, "Waiting for approval, step 2 of 2".to_owned())
        );
        assert_eq!(
            run_headline(&[Done, Failed]),
            (Failed, "2 steps, 1 failed".to_owned())
        );
        assert_eq!(
            run_headline(&[Done, Stopped]),
            (Stopped, "2 steps, stopped".to_owned())
        );
    }

    #[test]
    fn long_output_is_clipped_on_a_char_boundary() {
        let long = "é".repeat(30_000);
        let clipped = clip_output(&long);
        assert!(clipped.len() < long.len());
        assert!(clipped.ends_with("output clipped"));
        assert_eq!(clip_output("short"), "short");
    }
}
