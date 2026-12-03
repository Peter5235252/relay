//! Chat surface: header pickers, transcript, welcome panel, and composer.

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, WindowExt as _,
    button::{Button, ButtonVariants as _, Toggle},
    dialog::DialogFooter,
    h_flex,
    input::{Input, InputState, Textarea, TextareaState},
    select::Select,
    spinner::Spinner,
    text::{TextView, TextViewState},
    v_flex,
};
use gpui_kit::prelude::{FluentBuilder as _, StatefulInteractiveElement as _};
use gpui_kit::{
    AnyElement, AppContext as _, ClipboardItem, Context, InteractiveElement as _, IntoElement,
    KeyDownEvent, ListSizingBehavior, ListState, ParentElement as _, SharedString, Styled as _,
    Window, div, list, px,
};
use relay_core::{AgentMode, ChatMessage, ContentBlock, Role, ToolApproval, format_tokens_exact};
use relay_engine::turn::context::{context_usage, session_tokens};

use crate::app::RelayApp;
use crate::models;

/// Key of the render state (Markdown view, reasoning toggle) for one block of
/// an assistant message. Blocks only ever grow at the end while streaming, so
/// the index is stable for the life of the message.
pub(crate) fn block_key(message_id: &str, index: usize) -> String {
    format!("{message_id}#{index}")
}

/// One visual piece of an assistant message, in stored order. Indices point
/// into the message's `blocks`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Segment {
    /// A reasoning block.
    Thinking(usize),
    /// A block of answer text.
    Text(usize),
    /// A run of tool calls with nothing visible between them. Each index is a
    /// `ToolUse` block; its result is looked up by id, so `ToolResult` blocks
    /// get no segment of their own.
    Tools(Vec<usize>),
}

/// Lay an assistant message's blocks out in the order they were produced.
///
/// Old messages hold a single merged text block, which becomes a single
/// segment. Blank text and reasoning blocks are skipped. Images and unknown
/// blocks are not part of an assistant turn's body.
pub(crate) fn assistant_segments(blocks: &[ContentBlock]) -> Vec<Segment> {
    let mut segments: Vec<Segment> = Vec::new();
    for (index, block) in blocks.iter().enumerate() {
        match block {
            ContentBlock::Text { text } if !text.trim().is_empty() => {
                segments.push(Segment::Text(index));
            }
            ContentBlock::Thinking { text, .. } if !text.trim().is_empty() => {
                segments.push(Segment::Thinking(index));
            }
            ContentBlock::ToolUse { .. } => match segments.last_mut() {
                Some(Segment::Tools(indices)) => indices.push(index),
                _ => segments.push(Segment::Tools(vec![index])),
            },
            _ => {}
        }
    }
    segments
}

/// Keep the list's item count equal to the number of messages, preserving the
/// scroll position when messages are appended or trimmed from the end.
pub(crate) fn sync_list_len(state: &ListState, len: usize) {
    let current = state.item_count();
    if current < len {
        state.splice(current..current, len - current);
    } else if current > len {
        state.splice(len..current, 0);
    }
}

/// A cheap fingerprint of the transcript: which message allocations it holds,
/// and how much the newest one has grown. It changes whenever a message is
/// added, removed, replaced, or (for the one still streaming) extended.
pub(crate) fn messages_fingerprint(messages: &[std::sync::Arc<ChatMessage>]) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    messages.len().hash(&mut hasher);
    for message in messages {
        (std::sync::Arc::as_ptr(message) as usize).hash(&mut hasher);
    }
    if let Some(last) = messages.last() {
        last.blocks.len().hash(&mut hasher);
        last.usage.is_some().hash(&mut hasher);
        last.error.is_some().hash(&mut hasher);
        let mut grown = 0usize;
        for block in &last.blocks {
            grown += match block {
                ContentBlock::Text { text } | ContentBlock::Thinking { text, .. } => text.len(),
                ContentBlock::ToolResult { output, .. } => output.len(),
                _ => 0,
            };
        }
        grown.hash(&mut hasher);
    }
    hasher.finish()
}

/// Cache key for a staged (not yet sent) image attachment: the allocation and
/// size of its data plus a sample of its head and tail, so changing the staged
/// set never serves a stale thumbnail and large images are not hashed whole.
pub(crate) fn staged_image_key(data: &std::sync::Arc<String>) -> (String, usize) {
    use std::hash::{Hash as _, Hasher as _};
    let bytes = data.as_bytes();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes[..bytes.len().min(64)].hash(&mut hasher);
    bytes[bytes.len().saturating_sub(64)..].hash(&mut hasher);
    let pointer = std::sync::Arc::as_ptr(data) as usize;
    (
        format!("staged:{pointer:x}:{}:{:x}", bytes.len(), hasher.finish()),
        0,
    )
}

impl RelayApp {
    pub(crate) fn render_chat(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme().clone();
        let title = self.conversation_title.clone();
        let streaming = self.is_streaming();
        let model_select = self.chat.model_select.clone();
        let reasoning_select = self.chat.reasoning_select.clone();
        let composer = self.chat.composer.clone();
        let can_send =
            !composer.read(cx).value().trim().is_empty() || !self.pending_attachments.is_empty();
        let notice = self.notice.clone();
        let compacting = self.compacting;
        let no_messages = self.messages.is_empty();
        let transcript_title = title.clone();

        let transcript = if no_messages && self.restoring {
            // The last conversation is being read; show a blank pane rather
            // than flashing the welcome screen.
            div().flex_1().min_h_0().into_any_element()
        } else if no_messages {
            self.render_welcome(window, cx).into_any_element()
        } else {
            let state = self.chat.transcript.clone();
            sync_list_len(&state, self.messages.len());
            div()
                .id("transcript")
                .flex_1()
                .min_h_0()
                .child(
                    list(
                        state,
                        cx.processor(|this, index, _window, cx| this.render_transcript_item(index, cx)),
                    )
                    // `Auto` sizes the list from the flex layout instead of
                    // laying every row out an extra time to measure it.
                    .with_sizing_behavior(ListSizingBehavior::Auto)
                    .size_full(),
                )
                .into_any_element()
        };

        v_flex()
            .size_full()
            .child(
                h_flex()
                    .flex_none()
                    .h(px(54.))
                    .px_4()
                    .gap_2()
                    .items_center()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        // The title gives way first: it shrinks to an ellipsis
                        // (and to nothing) before any control is squeezed.
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_sm()
                            .font_medium()
                            .text_ellipsis()
                            .child(SharedString::from(transcript_title)),
                    )
                    .child(
                        h_flex()
                            .min_w_0()
                            .items_center()
                            .gap_2()
                            .child(
                                // Fixed at a comfortable width, but it may
                                // shrink on a very narrow window.
                                div()
                                    .w(px(244.))
                                    .min_w(px(140.))
                                    .child(Select::new(&model_select).w_full()),
                            )
                            .when_some(reasoning_select, |this, select| {
                                this.child(
                                    div()
                                        .w(px(124.))
                                        .flex_shrink_0()
                                        .child(Select::new(&select).w_full()),
                                )
                            })
                            .child(
                                Button::new("copy-conversation")
                                    .ghost()
                                    .small()
                                    .icon(Icon::new(IconName::Copy))
                                    .tooltip("Copy conversation as Markdown")
                                    .disabled(no_messages)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.copy_conversation(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("compact-context")
                                    .ghost()
                                    .small()
                                    .label(if compacting { "Compacting…" } else { "Compact" })
                                    .tooltip("Compact context: summarize older messages to free up room (the full conversation is kept)")
                                    .disabled(no_messages || streaming || compacting)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.compact_context(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("view-system-prompt")
                                    .ghost()
                                    .small()
                                    .icon(Icon::new(IconName::Info))
                                    .label("System prompt")
                                    .tooltip("View the system prompt sent with each turn")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.view_system_prompt(window, cx);
                                    })),
                            ),
                    ),
            )
            .child(transcript)
            .when_some(self.pending_ollama_install.clone(), |this, tag| {
                this.child(
                    div()
                        .max_w(px(900.))
                        .w_full()
                        .mx_auto()
                        .px_6()
                        .py_3()
                        .rounded(theme.radius)
                        .border_1()
                        .border_color(theme.primary)
                        .bg(theme.input)
                        .child(
                            v_flex()
                                .gap_2()
                                .child(div().text_sm().font_medium().child(format!(
                                    "Install {} via Ollama? (ollama pull {})",
                                    tag, tag
                                )))
                                .child(
                                    v_flex()
                                        .gap_1()
                                        .child(guarantee_item("Local & private", "Runs on your machine; prompts never leave it.", &theme))
                                        .child(guarantee_item("Open weights", "Licensed for local use; see model card.", &theme)),
                                )
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .child(
                                            Button::new("confirm-ollama-install")
                                                .primary()
                                                .label("Install")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    let t = tag.clone();
                                                    this.runtime.spawn(async move {
                                                        let _ = relay_engine::local::pull(&t);
                                                    });
                                                    this.pending_ollama_install = None;
                                                    cx.notify();
                                                })),
                                        )
                                        .child(
                                            Button::new("cancel-ollama-install")
                                                .ghost()
                                                .label("Cancel")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.pending_ollama_install = None;
                                                    cx.notify();
                                                })),
                                        ),
                                ),
                        )
                )
            })
            .when_some(self.pending_bundled_download, |this, variant| {
                this.child(
                    div()
                        .max_w(px(900.))
                        .w_full()
                        .mx_auto()
                        .px_6()
                        .py_3()
                        .rounded(theme.radius)
                        .border_1()
                        .border_color(theme.primary)
                        .bg(theme.input)
                        .child(
                            v_flex()
                                .gap_2()
                                .child(div().text_sm().font_medium().child(format!(
                                    "Download {}? (~4-5 GB, one-time)",
                                    variant.display_name()
                                )))
                                .child(
                                    v_flex()
                                        .gap_1()
                                        .child(guarantee_item("No telemetry", "No analytics, crash reporting, or usage pings.", &theme))
                                        .child(guarantee_item("Local model stays local", "The model runs on this machine; prompts never leave it.", &theme))
                                        .child(guarantee_item("Your data stays with you", "History is a local SQLCipher-encrypted database.", &theme))
                                        .child(guarantee_item("No middleman", "No Relay server; requests go straight to the provider.", &theme)),
                                )
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .child(
                                            Button::new("confirm-bundled-download")
                                                .primary()
                                                .label("Download")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.ensure_bundled_variant(variant, cx);
                                                    this.pending_bundled_download = None;
                                                    cx.notify();
                                                })),
                                        )
                                        .child(
                                            Button::new("cancel-bundled-download")
                                                .ghost()
                                                .label("Cancel")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.pending_bundled_download = None;
                                                    cx.notify();
                                                })),
                                        ),
                                ),
                        )
                )
            })
            .child(self.render_composer(window, cx, &composer, can_send, streaming, notice))
            .child(self.render_usage_footer(cx))
    }

    /// Persistent bottom strip with the current context meter and session totals.
    ///
    /// The context figure prefers provider-reported usage and falls back to a
    /// character-based estimate while a response is still in flight.
    fn render_usage_footer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let model = self.current_model();
        let window = relay_engine::agent::context_window(&self.settings, &model);

        // The estimates walk every message's text, so they are recomputed only
        // when the transcript or the window size changed.
        let fingerprint = messages_fingerprint(&self.messages) ^ u64::from(window);
        let cached = self
            .usage_cache
            .get()
            .filter(|(key, ..)| *key == fingerprint);
        let (meter, totals) = match cached {
            Some((_, meter, totals)) => (meter, totals),
            None => {
                let meter = context_usage(self.messages.iter().map(|m| &**m), window);
                let totals = session_tokens(self.messages.iter().map(|m| &**m));
                self.usage_cache.set(Some((fingerprint, meter, totals)));
                (meter, totals)
            }
        };
        let used = meter.used;
        let percent = meter.percent;
        let total_in = totals.input;
        let total_out = totals.output;
        let session_total = totals.total();
        let ratio = (percent / 100.0).clamp(0.0, 1.0);
        let percent_label = format!("{percent:.2}%");
        let bar_color = if percent >= 90.0 {
            theme.danger
        } else {
            theme.primary
        };
        let has_usage = totals.has_reported();

        h_flex()
            .flex_none()
            .h(px(32.))
            .px_6()
            .gap_2()
            .items_center()
            .border_t_1()
            .border_color(theme.border)
            .text_xs()
            .text_color(theme.muted_foreground)
            .child(div().size(px(6.)).rounded_full().bg(if percent >= 90.0 {
                theme.danger
            } else {
                theme.success
            }))
            .child(div().child(SharedString::from(format!(
                "Context {} / {} tokens ({percent_label})",
                format_tokens_exact(used),
                format_tokens_exact(u64::from(window))
            ))))
            .child(
                div()
                    .w(px(72.))
                    .h(px(4.))
                    .rounded_full()
                    .bg(theme.muted)
                    .overflow_hidden()
                    .child(
                        div()
                            .h_full()
                            .w(gpui_kit::relative(ratio as f32))
                            .bg(bar_color)
                            .rounded_full(),
                    ),
            )
            .child(div().flex_1())
            .child(div().child(SharedString::from(if has_usage {
                format!(
                    "Session {} tokens · {} in / {} out",
                    format_tokens_exact(session_total),
                    format_tokens_exact(total_in),
                    format_tokens_exact(total_out)
                )
            } else {
                format!("Session {} tokens", format_tokens_exact(session_total))
            })))
    }

    fn render_welcome(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let keys_ready = self.cloud_keys_ready;
        let local_ready = !self.settings.ollama_model.trim().is_empty()
            || !self.settings.local_model.trim().is_empty();

        v_flex()
            .flex_1()
            .min_h_0()
            .items_center()
            .justify_center()
            .gap_5()
            .p_8()
            .child(
                div()
                    .size(px(56.))
                    .rounded(px(16.))
                    .bg(theme.primary)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        Icon::new(IconName::Sparkles)
                            .size_7()
                            .text_color(theme.primary_foreground),
                    ),
            )
            .child(
                div()
                    .text_2xl()
                    .font_semibold()
                    .text_center()
                    .child("Put your models to work in a folder."),
            )
            .child(
                div()
                    .max_w(px(540.))
                    .text_sm()
                    .text_center()
                    .text_color(theme.muted_foreground)
                    .child(
                        "The agent works in the folder shown below. Plan looks around and \
                         proposes; Build makes changes and asks before anything risky. Your \
                         history stays encrypted on this machine.",
                    ),
            )
            .when(!keys_ready && !local_ready, |this| {
                this.child(
                    h_flex()
                        .gap_3()
                        .items_center()
                        .rounded(theme.radius_lg)
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.input)
                        .px_4()
                        .py_3()
                        .child(Icon::new(IconName::KeyRound).text_color(theme.primary))
                        .child(
                            v_flex()
                                .gap_0p5()
                                .child(div().text_sm().font_medium().child("Add an API key"))
                                .child(div().text_xs().text_color(theme.muted_foreground).child(
                                    "Keys are encrypted in your desktop keyring, never in Relay's \
                                     database. History is encrypted locally.",
                                )),
                        )
                        .child(
                            Button::new("welcome-settings")
                                .outline()
                                .small()
                                .label("Open settings")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_settings(window, cx);
                                })),
                        ),
                )
            })
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_3()
                    .justify_center()
                    .max_w(px(660.))
                    .children(
                        crate::welcome::cards(self.folder_kind)
                            .iter()
                            .map(|card| suggestion(card, &theme, cx)),
                    ),
            )
    }

    /// One transcript row: the message in the centered 900 px column, with the
    /// spacing the old single column gave it.
    fn render_transcript_item(&mut self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(message) = self.messages.get(index).cloned() else {
            return div().into_any_element();
        };
        let last = index + 1 == self.messages.len();
        let body = self.render_message(&message, cx);
        let dividers: Vec<AnyElement> = self
            .compactions
            .iter()
            .filter(|compaction| compaction.covers_through_message_id == message.id)
            .map(|compaction| compaction_divider(compaction, cx))
            .collect();
        div()
            .w_full()
            .flex()
            .justify_center()
            .child(
                div()
                    .w_full()
                    .max_w(px(900.))
                    .px_6()
                    .when(index == 0, |this| this.pt_6())
                    .when(last, |this| this.pb_6())
                    .when(!last, |this| this.pb_8())
                    .child(body)
                    .children(dividers),
            )
            .into_any_element()
    }

    fn render_message(&mut self, message: &ChatMessage, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        if let Some((id, input)) = &self.editing
            && id == &message.id
        {
            let input = input.clone();
            let msg_id = message.id.clone();
            return v_flex()
                .w_full()
                .items_end()
                .gap_2()
                .child(Input::new(&input).w(px(480.)))
                .child(
                    h_flex()
                        .gap_2()
                        .child(Button::new("save-edit").primary().label("Save").on_click(
                            cx.listener(move |this, _, window, cx| {
                                let text = input.read(cx).value().to_string();
                                this.editing = None;
                                this.edit_user_message(msg_id.clone(), text, window, cx);
                            }),
                        ))
                        .child(Button::new("cancel-edit").ghost().label("Cancel").on_click(
                            cx.listener(|this, _, _, cx| {
                                this.editing = None;
                                cx.notify();
                            }),
                        )),
                )
                .into_any_element();
        }
        match message.role {
            Role::User => {
                let images: Vec<std::sync::Arc<gpui_kit::Image>> = message
                    .images()
                    .iter()
                    .enumerate()
                    .map(|(index, image)| {
                        self.cached_image(
                            (message.id.clone(), index),
                            &image.media_type,
                            &image.data,
                            cx,
                        )
                    })
                    .collect();
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap_2()
                    .items_end()
                    .child(
                        v_flex()
                            .gap_1()
                            .items_end()
                            .child(
                                h_flex()
                                    .gap_1()
                                    .child(
                                        Button::new(SharedString::from(format!(
                                            "copy-{}",
                                            message.id
                                        )))
                                        .ghost()
                                        .xsmall()
                                        .icon(Icon::new(IconName::Copy))
                                        .on_click(
                                            cx.listener({
                                                let text = message.text();
                                                move |_, _, _, cx| {
                                                    cx.write_to_clipboard(
                                                        gpui_kit::ClipboardItem::new_string(
                                                            text.clone(),
                                                        ),
                                                    );
                                                }
                                            }),
                                        ),
                                    )
                                    .child(
                                        Button::new(SharedString::from(format!(
                                            "edit-{}",
                                            message.id
                                        )))
                                        .ghost()
                                        .xsmall()
                                        .icon(Icon::new(IconName::Pencil))
                                        .on_click(
                                            cx.listener({
                                                let id = message.id.clone();
                                                let text = message.text();
                                                move |this, _, window, cx| {
                                                    let input = cx.new(|cx| {
                                                        InputState::new(window, cx)
                                                            .placeholder("Edit message…")
                                                    });
                                                    input.update(cx, |s, cx| {
                                                        s.set_value(text.clone(), window, cx)
                                                    });
                                                    this.editing = Some((id.clone(), input));
                                                    cx.notify();
                                                }
                                            }),
                                        ),
                                    ),
                            )
                            .child(
                                div()
                                    .max_w(px(640.))
                                    .rounded(theme.radius_lg)
                                    .bg(theme.secondary)
                                    .text_color(theme.secondary_foreground)
                                    .px_4()
                                    .py_3()
                                    .child(
                                        v_flex()
                                            .gap_2()
                                            .when(!images.is_empty(), |this| {
                                                this.child(h_flex().gap_2().flex_wrap().children(
                                                    images.into_iter().map(|image| {
                                                        gpui_kit::img(gpui_kit::ImageSource::Image(
                                                            image,
                                                        ))
                                                        .max_w(gpui_kit::px(280.))
                                                        .max_h(gpui_kit::px(280.))
                                                        .rounded(gpui_kit::px(8.))
                                                    }),
                                                ))
                                            })
                                            .when(!message.text().trim().is_empty(), |this| {
                                                this.child(
                                                    TextView::markdown(
                                                        SharedString::from(format!(
                                                            "user-{}",
                                                            message.id
                                                        )),
                                                        SharedString::from(message.text()),
                                                    )
                                                    .selectable(true),
                                                )
                                            }),
                                    ),
                            ),
                    )
                    .into_any_element()
            }
            Role::Tool => div()
                .w_full()
                .px_4()
                .py_2()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(SharedString::from(format!(
                    "Tool result: {}",
                    message.text()
                )))
                .into_any_element(),
            Role::Assistant => {
                let model = message
                    .model
                    .as_deref()
                    .map(models::resolve)
                    .unwrap_or_else(|| self.current_model());
                let streaming = self.streaming_message_id() == Some(message.id.as_str());
                let show_thinking = self.settings.show_thinking;
                let error = message.error.clone();
                let usage = message.usage;
                let copy_text = message.text();

                // Tool call status
                let tool_uses: Vec<_> = message
                    .blocks
                    .iter()
                    .filter_map(|b| {
                        if let ContentBlock::ToolUse {
                            id,
                            name,
                            arguments,
                        } = b
                        {
                            Some((id.clone(), name.clone(), arguments.clone()))
                        } else {
                            None
                        }
                    })
                    .collect();
                let tool_results: std::collections::HashMap<String, (String, bool)> = message
                    .blocks
                    .iter()
                    .filter_map(|b| {
                        if let ContentBlock::ToolResult {
                            id,
                            output,
                            is_error,
                        } = b
                        {
                            Some((id.clone(), (output.clone(), *is_error)))
                        } else {
                            None
                        }
                    })
                    .collect();
                let running_tool = tool_uses
                    .iter()
                    .find(|(id, _, _)| !tool_results.contains_key(id))
                    .map(|(_, n, _)| n.clone());

                let mut block = v_flex().w_full().gap_3().child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .size_6()
                                .rounded_full()
                                .bg(theme.primary)
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_xs()
                                .font_bold()
                                .text_color(theme.primary_foreground)
                                .child("R"),
                        )
                        .child(
                            div()
                                .text_sm()
                                .font_semibold()
                                .child(SharedString::from(model.name.clone())),
                        )
                        .when(model.is_local(), |this| {
                            this.child(
                                div()
                                    .rounded(px(4.))
                                    .bg(theme.muted)
                                    .px_1p5()
                                    .py_0p5()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child("Local"),
                            )
                        })
                        .when(streaming, |this| {
                            let label = if let Some(name) = &running_tool {
                                format!("Running {name}…")
                            } else if copy_text.trim().is_empty() && tool_uses.is_empty() {
                                "Thinking…".to_owned()
                            } else if copy_text.trim().is_empty() {
                                "Working…".to_owned()
                            } else {
                                "Writing…".to_owned()
                            };
                            this.child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .child(Spinner::new().small())
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(label),
                                    ),
                            )
                        }),
                );

                // Render the blocks in stored (chronological) order, so a tool
                // card sits between the text written before and after it.
                let segments = assistant_segments(&message.blocks);
                if !segments.iter().any(|s| matches!(s, Segment::Text(_))) {
                    block = block.child(div().min_h(px(24.)));
                }
                for segment in segments {
                    match segment {
                        Segment::Thinking(index) => {
                            if !show_thinking {
                                continue;
                            }
                            let key = block_key(&message.id, index);
                            let expanded = self.chat.expanded.contains(&key);
                            // Markdown state is built the first time a block is
                            // shown, not when the conversation loads.
                            let state = if expanded {
                                Some(match self.chat.thinking_states.get(&key) {
                                    Some(state) => state.clone(),
                                    None => {
                                        let text =
                                            message.blocks[index].as_thinking().unwrap_or_default();
                                        let state = cx.new(|cx| TextViewState::markdown(text, cx));
                                        self.chat
                                            .thinking_states
                                            .insert(key.clone(), state.clone());
                                        state
                                    }
                                })
                            } else {
                                None
                            };
                            let toggle_key = key.clone();
                            block = block.child(
                                v_flex()
                                    .gap_1()
                                    .child(
                                        Button::new(SharedString::from(format!("thinking-{key}")))
                                            .ghost()
                                            .small()
                                            .icon(Icon::new(if expanded {
                                                IconName::ChevronDown
                                            } else {
                                                IconName::ChevronRight
                                            }))
                                            .label("Reasoning")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if !this.chat.expanded.remove(&toggle_key) {
                                                    this.chat.expanded.insert(toggle_key.clone());
                                                }
                                                cx.notify();
                                            })),
                                    )
                                    .when(expanded, |this| {
                                        this.child(
                                            div()
                                                .border_l_2()
                                                .border_color(theme.border)
                                                .pl_3()
                                                .py_1()
                                                .text_sm()
                                                .text_color(theme.muted_foreground)
                                                .children(state.map(|state| {
                                                    TextView::new(&state)
                                                        .selectable(true)
                                                        .scrollable(false)
                                                })),
                                        )
                                    }),
                            );
                        }
                        Segment::Text(index) => {
                            let key = block_key(&message.id, index);
                            let state = match self.chat.text_states.get(&key) {
                                Some(state) => state.clone(),
                                None => {
                                    let text = message.blocks[index].as_text().unwrap_or_default();
                                    let state = cx.new(|cx| TextViewState::markdown(text, cx));
                                    self.chat.text_states.insert(key.clone(), state.clone());
                                    state
                                }
                            };
                            let view = TextView::new(&state);
                            block = block.child(
                                div()
                                    .min_h(px(24.))
                                    .child(view.selectable(true).scrollable(false).text_sm()),
                            );
                        }
                        Segment::Tools(indices) => {
                            let mut tools_col = v_flex().gap_2();
                            for index in indices {
                                let ContentBlock::ToolUse {
                                    id,
                                    name,
                                    arguments: args,
                                } = &message.blocks[index]
                                else {
                                    continue;
                                };
                                let result = tool_results.get(id);
                                let running = result.is_none();
                                let arg_summary = tool_arg_summary(name, args);
                                let failed = result.is_some_and(|(_, is_error)| *is_error);
                                let out_text =
                                    result.map(|(output, _)| output.clone()).unwrap_or_default();
                                let short_out = truncate_preview(&out_text, 600);
                                tools_col = tools_col.child(
                                    div()
                                        .w_full()
                                        .rounded(theme.radius)
                                        .border_1()
                                        .border_color(if running {
                                            theme.primary
                                        } else {
                                            theme.border
                                        })
                                        .bg(theme.muted)
                                        .px_3()
                                        .py_2()
                                        .child(
                                            v_flex()
                                                .gap_1()
                                                .child(
                                                    h_flex()
                                                        .gap_2()
                                                        .items_center()
                                                        .child(
                                                            Icon::new(IconName::Terminal)
                                                                .small()
                                                                .text_color(theme.muted_foreground),
                                                        )
                                                        .child(
                                                            div().text_xs().font_semibold().child(
                                                                SharedString::from(name.clone()),
                                                            ),
                                                        )
                                                        .when(running, |this| {
                                                            this.child(Spinner::new().xsmall())
                                                        })
                                                        .when(!running, |this| {
                                                            this.child(if failed {
                                                                Icon::new(IconName::CircleAlert)
                                                                    .small()
                                                                    .text_color(theme.danger)
                                                            } else {
                                                                Icon::new(IconName::CircleCheck)
                                                                    .small()
                                                                    .text_color(theme.success)
                                                            })
                                                        })
                                                        .when(!arg_summary.is_empty(), |this| {
                                                            this.child(
                                                                div()
                                                                    .text_xs()
                                                                    .text_color(
                                                                        theme.muted_foreground,
                                                                    )
                                                                    .text_ellipsis()
                                                                    .child(SharedString::from(
                                                                        arg_summary,
                                                                    )),
                                                            )
                                                        }),
                                                )
                                                .when(!short_out.is_empty(), |this| {
                                                    this.child(
                                                        div()
                                                            .mt_1()
                                                            .rounded(px(4.))
                                                            .bg(theme.background)
                                                            .px_2()
                                                            .py_1()
                                                            .text_xs()
                                                            .font_family(
                                                                theme.mono_font_family.clone(),
                                                            )
                                                            .whitespace_normal()
                                                            .child(SharedString::from(short_out)),
                                                    )
                                                }),
                                        ),
                                );
                            }
                            block = block.child(tools_col);
                        }
                    }
                }

                if let Some(error) = error {
                    // The card never grows past its column: the text wraps inside
                    // it, and a very long error scrolls instead of taking over
                    // the transcript.
                    block =
                        block.child(
                            h_flex()
                                .w_full()
                                .min_w_0()
                                .overflow_hidden()
                                .gap_2()
                                .items_start()
                                .rounded(theme.radius)
                                .border_1()
                                .border_color(theme.danger)
                                .px_3()
                                .py_2()
                                .child(div().flex_shrink_0().child(
                                    Icon::new(IconName::CircleAlert).text_color(theme.danger),
                                ))
                                .child(
                                    div()
                                        .id(SharedString::from(format!("error-{}", message.id)))
                                        .flex_1()
                                        .min_w_0()
                                        .max_h(px(160.))
                                        .overflow_y_scroll()
                                        .text_sm()
                                        .text_color(theme.danger)
                                        .whitespace_normal()
                                        .child(SharedString::from(error)),
                                ),
                        );
                }

                let mut meta: Vec<String> = Vec::new();
                if let Some(usage) = usage {
                    meta.push(format!(
                        "{} in · {} out",
                        format_tokens_exact(u64::from(usage.input_tokens)),
                        format_tokens_exact(u64::from(usage.output_tokens))
                    ));
                    if let Some(cost) = model.estimate_cost(&usage) {
                        meta.push(format_cost(cost));
                    }
                }
                if let Some(note) = message
                    .model
                    .as_deref()
                    .and_then(relay_core::find_model)
                    .map(|spec| spec.tagline.to_owned())
                {
                    meta.push(note);
                }

                block = block.child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .text_ellipsis()
                                .child(SharedString::from(meta.join(" · "))),
                        )
                        .when(!copy_text.trim().is_empty(), |this| {
                            this.child(
                                Button::new(SharedString::from(format!("copy-{}", message.id)))
                                    .ghost()
                                    .small()
                                    .icon(Icon::new(IconName::Copy))
                                    .tooltip("Copy response")
                                    .on_click(cx.listener(move |_, _, window, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            copy_text.clone(),
                                        ));
                                        window.push_notification("Copied to clipboard", cx);
                                    })),
                            )
                        }),
                );

                block.into_any_element()
            }
            Role::System => div()
                .text_sm()
                .child(SharedString::from(message.text()))
                .into_any_element(),
        }
    }

    fn render_composer(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
        composer: &gpui_kit::Entity<TextareaState>,
        can_send: bool,
        streaming: bool,
        notice: Option<String>,
    ) -> impl IntoElement {
        let theme = cx.theme().clone();
        let bundled_progress = self.bundled_status().progress;
        let mode = self.settings.agent_mode;
        let approval = self.settings.tool_approval;
        let outline = match mode {
            AgentMode::Plan => gpui_kit::rgb(0xeab308),  // yellow
            AgentMode::Build => gpui_kit::rgb(0x3b82f6), // blue
        };
        let mode_label = mode.label();
        let approval_select = self.chat.approval_select.clone();

        let memory_notice = self.memory_notice.clone();
        let pending = self.pending_approval.as_ref().map(|req| {
            (
                req.call.name.clone(),
                tool_arg_summary(&req.call.name, &req.call.arguments),
                req.preview.clone(),
                req.agent.clone(),
            )
        });

        v_flex()
            .flex_none()
            .px_6()
            .pb_5()
            .pt_2()
            .gap_2()
            .child(
                div()
                    .max_w(px(900.))
                    .w_full()
                    .mx_auto()
                    .gap_2()
                    .when_some(memory_notice, |this, memory_notice| {
                        let can_undo = memory_notice.undo.is_some();
                        this.child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .rounded(theme.radius)
                                .border_1()
                                .border_color(theme.border)
                                .bg(theme.input)
                                .px_3()
                                .py_2()
                                .child(Icon::new(IconName::Info).text_color(theme.muted_foreground))
                                .child(
                                    div()
                                        .flex_1()
                                        .text_sm()
                                        .text_color(theme.muted_foreground)
                                        .whitespace_normal()
                                        .child(SharedString::from(memory_notice.text)),
                                )
                                .when(can_undo, |this| {
                                    this.child(
                                        Button::new("memory-undo")
                                            .outline()
                                            .small()
                                            .label("Undo")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.undo_memory_change(cx);
                                            })),
                                    )
                                })
                                .child(
                                    Button::new("memory-dismiss")
                                        .ghost()
                                        .small()
                                        .icon(Icon::new(IconName::Close))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.memory_notice = None;
                                            cx.notify();
                                        })),
                                ),
                        )
                    })
                    .when_some(notice, |this, notice| {
                        this.child(
                            h_flex()
                                .gap_2()
                                .items_start()
                                .rounded(theme.radius)
                                .border_1()
                                .border_color(theme.danger)
                                .bg(theme.input)
                                .px_3()
                                .py_2()
                                .child(Icon::new(IconName::CircleAlert).text_color(theme.danger))
                                .child(
                                    div()
                                        .flex_1()
                                        .text_sm()
                                        .whitespace_normal()
                                        .child(SharedString::from(notice)),
                                )
                                .child(
                                    Button::new("notice-settings")
                                        .outline()
                                        .small()
                                        .label("Settings")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.open_settings(window, cx);
                                        })),
                                )
                                .child(
                                    Button::new("notice-dismiss")
                                        .ghost()
                                        .small()
                                        .icon(Icon::new(IconName::Close))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.notice = None;
                                            cx.notify();
                                        })),
                                ),
                        )
                    })
                    .when_some(bundled_progress, |this, pct| {
                        this.child(
                            div()
                                .w_full()
                                .max_w(px(900.))
                                .mx_auto()
                                .h(px(6.))
                                .rounded(px(3.))
                                .bg(theme.muted)
                                .overflow_hidden()
                                .child(
                                    div()
                                        .h_full()
                                        .w(gpui_kit::relative(pct as f32 / 100.0))
                                        .bg(theme.primary)
                                        .rounded(px(3.)),
                                ),
                        )
                    })
                    .when_some(pending, |this, (name, arg, preview, agent)| {
                        let detail = if arg.is_empty() { name.clone() } else { format!("{name}: {arg}") };
                        this.child(
                            div()
                                .rounded(theme.radius_lg)
                                .border_1()
                                .border_color(gpui_kit::rgb(0xf59e0b))
                                .bg(theme.input)
                                .p_3()
                                .child(
                                    v_flex()
                                        .gap_2()
                                        .child(
                                            h_flex()
                                                .gap_2()
                                                .items_center()
                                                .child(Icon::new(IconName::TriangleAlert).text_color(gpui_kit::rgb(0xf59e0b)))
                                                .child(div().text_sm().font_semibold().child("Tool approval required"))
                                                .when_some(agent, |this, agent| {
                                                    this.child(
                                                        div()
                                                            .text_xs()
                                                            .font_semibold()
                                                            .text_color(gpui_kit::rgb(0xf59e0b))
                                                            .child(SharedString::from(agent)),
                                                    )
                                                })
                                                .child(div().text_xs().text_color(theme.muted_foreground).child(SharedString::from(detail))),
                                        )
                                        .when_some(preview, |this, preview| {
                                            // Colored unified diff in a height-capped,
                                            // scrollable monospace block.
                                            let add = theme.success;
                                            let del = theme.danger;
                                            let fg = theme.foreground;
                                            let muted = theme.muted_foreground;
                                            this.child(
                                                div()
                                                    .id("approval-preview")
                                                    .max_h(px(220.))
                                                    .overflow_y_scroll()
                                                    .rounded(theme.radius)
                                                    .border_1()
                                                    .border_color(theme.border)
                                                    .bg(theme.background)
                                                    .px_2()
                                                    .py_1()
                                                    .text_xs()
                                                    .font_family(theme.mono_font_family.clone())
                                                    .children(preview.lines().map(|line| {
                                                        let color = if line.starts_with("+++") || line.starts_with("---") {
                                                            muted
                                                        } else if line.starts_with('+') {
                                                            add
                                                        } else if line.starts_with('-') {
                                                            del
                                                        } else {
                                                            fg
                                                        };
                                                        div()
                                                            .whitespace_nowrap()
                                                            .text_color(color)
                                                            .child(SharedString::from(line.to_owned()))
                                                    })),
                                            )
                                        })
                                        .child(
                                            h_flex()
                                                .gap_2()
                                                .child(
                                                    Button::new("approve-tool")
                                                        .primary()
                                                        .small()
                                                        .label("Allow")
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.respond_tool_approval(true, cx);
                                                        })),
                                                )
                                                .child(
                                                    Button::new("deny-tool")
                                                        .danger()
                                                        .small()
                                                        .label("Deny")
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.respond_tool_approval(false, cx);
                                                        })),
                                                ),
                                        ),
                                ),
                        )
                    })
                    .child(
                        v_flex()
                            .id("composer-box")
                            .on_drop(cx.listener(|this, paths: &gpui_kit::ExternalPaths, _window, cx| {
                                this.attach_files(paths.0.to_vec(), cx);
                            }))
                            .rounded(theme.radius_lg)
                            .border_2()
                            .border_color(outline)
                            .bg(theme.input)
                            .overflow_hidden()
                            .when(self.chat.terminal_open, |this| {
                                let output = self
                                    .chat
                                    .terminal
                                    .as_ref()
                                    .map(|t| t.output.clone())
                                    .unwrap_or_default();
                let shell = self
                    .chat
                    .terminal
                    .as_ref()
                    .map(|t| t.shell_name().to_owned())
                    .unwrap_or_else(|| relay_core::platform::default_shell_name().to_owned());
                                let cwd = self
                                    .chat
                                    .terminal
                                    .as_ref()
                                    .and_then(|t| t.cwd_label())
                                    .unwrap_or_else(|| "~".to_owned());
                                let running = self
                                    .chat
                                    .terminal
                                    .as_ref()
                                    .is_some_and(|t| !t.exited);
                                let term_input = self.chat.terminal_input.clone();
                                let term_scroll = self.chat.terminal_scroll.clone();
                                this.child(
                                    v_flex()
                                        .id("terminal-panel")
                                        .w_full()
                                        .bg(theme.background)
                                        .border_b_1()
                                        .border_color(theme.border)
                                        .child(
                                            h_flex()
                                                .h(px(34.))
                                                .pl_3()
                                                .pr_1()
                                                .gap_2()
                                                .items_center()
                                                .child(
                                                    h_flex()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .gap_2()
                                                        .items_center()
                                                        .child(
                                                            div()
                                                                .size(px(7.))
                                                                .rounded_full()
                                                                .bg(if running {
                                                                    theme.success
                                                                } else {
                                                                    theme.muted_foreground
                                                                }),
                                                        )
                                                        .child(
                                                            Icon::new(IconName::Terminal)
                                                                .xsmall()
                                                                .text_color(theme.primary),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .font_semibold()
                                                                .child("Shell"),
                                                        )
                                                        .child(
                                                            div()
                                                                .min_w_0()
                                                                .text_xs()
                                                                .text_color(theme.muted_foreground)
                                                                .text_ellipsis()
                                                                .child(SharedString::from(format!(
                                                                    "{shell} · {cwd}"
                                                                ))),
                                                        ),
                                                )
                                                .child(
                                                    h_flex()
                                                        .gap_1()
                                                        .items_center()
                                                        .child(
                                                            Button::new("clear-terminal")
                                                                .ghost()
                                                                .xsmall()
                                                                .icon(Icon::new(IconName::Trash))
                                                                .tooltip("Clear output")
                                                                .on_click(cx.listener(
                                                                    |this, _, _window, cx| {
                                                                        this.clear_terminal(cx);
                                                                    },
                                                                )),
                                                        )
                                                        .child(
                                                            Button::new("close-terminal")
                                                                .ghost()
                                                                .xsmall()
                                                                .icon(Icon::new(IconName::X))
                                                                .tooltip("Close shell")
                                                                .on_click(cx.listener(
                                                                    |this, _, window, cx| {
                                                                        this.close_terminal(window, cx);
                                                                    },
                                                                )),
                                                        ),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .id("terminal-output")
                                                .h(px(150.))
                                                .min_h_0()
                                                .overflow_y_scroll()
                                                .track_scroll(&term_scroll)
                                                .px_3()
                                                .pb_2()
                                                .child(if output.trim().is_empty() {
                                                    div()
                                                        .text_xs()
                                                        .font_family(
                                                            theme.mono_font_family.clone(),
                                                        )
                                                        .text_color(theme.muted_foreground)
                                                        .child(SharedString::from(format!(
                                                            "{shell} — ready. This is your real shell; commands run locally as you."
                                                        )))
                                                } else {
                                                    div()
                                                        .text_xs()
                                                        .font_family(
                                                            theme.mono_font_family.clone(),
                                                        )
                                                        .text_color(theme.foreground)
                                                        .child(SharedString::from(output))
                                                }),
                                        )
                                        .child(
                                            h_flex()
                                                .mx_3()
                                                .mb_3()
                                                .px_2()
                                                .py_1()
                                                .gap_2()
                                                .items_center()
                                                .rounded(theme.radius)
                                                .border_1()
                                                .border_color(theme.border)
                                                .bg(theme.input)
                                                .child(
                                                    div()
                                                        .text_sm()
                                                        .font_family(
                                                            theme.mono_font_family.clone(),
                                                        )
                                                        .text_color(theme.primary)
                                                        .child("❯"),
                                                )
                                                .child(
                                                    Input::new(&term_input)
                                                        .flex_1()
                                                        .small()
                                                        .appearance(false),
                                                ),
                                        ),
                                )
                            })
                            .child(
                                v_flex()
                                    .p_2()
                                    .gap_2()
                                    .on_key_down(cx.listener(
                                        |this, event: &KeyDownEvent, window, cx| {
                                            let ks = &event.keystroke;
                                            if ks.modifiers.control
                                                && !ks.modifiers.shift
                                                && ks.key == "tab"
                                            {
                                                window.prevent_default();
                                                cx.stop_propagation();
                                                this.toggle_agent_mode(window, cx);
                                            }
                                        },
                                    ))
                                    .child(
                                            h_flex()
                                                .gap_2()
                                                .items_center()
                                                .px_1()
                                                .child({

                                                let mut btn = Button::new("mode-toggle")
                                                    .small()
                                                    .label(SharedString::from(format!(
                                                        "{mode_label} · Ctrl+Tab"
                                                    )))
                                                    .tooltip(if mode == AgentMode::Plan {
                                                        "Plan: read-only tools only"
                                                    } else {
                                                        "Build: can run tools with approval"
                                                    })
                                                    .on_click(cx.listener(
                                                        |this, _, window, cx| {
                                                            this.toggle_agent_mode(window, cx);
                                                        },
                                                    ));
                                                btn = if mode == AgentMode::Plan {
                                                    btn.ghost()
                                                } else {
                                                    btn.outline()
                                                };
                                                btn
                                            })
                                            .child(
                                                div()
                                                    .w(px(220.))
                                                    .flex_shrink_0()
                                                    .child(Select::new(&approval_select).w_full()),
                                            )
                                            .child({
                                                let home = relay_core::platform::home_dir();
                                                let label = crate::workspace_folder::display_path(
                                                    &self.workspace_folder,
                                                    home.as_deref(),
                                                );
                                                let full = self.workspace_folder.display().to_string();
                                                Button::new("workspace-folder")
                                                    .ghost()
                                                    .small()
                                                    .icon(Icon::new(IconName::Folder))
                                                    .label(SharedString::from(label))
                                                    .tooltip(if streaming {
                                                        SharedString::from(format!(
                                                            "Workspace folder: {full} (locked while answering)"
                                                        ))
                                                    } else {
                                                        SharedString::from(format!(
                                                            "Workspace folder: {full}. Click to change."
                                                        ))
                                                    })
                                                    .disabled(streaming)
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.open_workspace_picker(window, cx);
                                                    }))
                                            })
                                            .when(
                                                mode == AgentMode::Build
                                                    && approval == ToolApproval::All,
                                                |this| {
                                                    this.child(
                                                        h_flex()
                                                            .gap_1()
                                                            .items_center()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .child(
                                                                Icon::new(
                                                                    IconName::TriangleAlert,
                                                                )
                                                                .xsmall()
                                                                .text_color(theme.danger),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_xs()
                                                                    .text_color(theme.danger)
                                                                    .text_ellipsis()
                                                                    .child("Auto-approve all: destructive commands may run without approval (prompt injection risk)."),
                                                            ),
                                                    )
                                                },
                                            ),
                                    )
                                    .when(!self.pending_attachments.is_empty(), |this| {
                                        let staged: Vec<(usize, relay_engine::turn::attachments::Attachment)> = self
                                            .pending_attachments
                                            .items()
                                            .iter()
                                            .cloned()
                                            .enumerate()
                                            .collect();
                                        let thumbs: Vec<_> = staged
                                            .into_iter()
                                            .map(|(index, attachment)| {
                                                let label = attachment
                                                    .name()
                                                    .map(str::to_owned)
                                                    .unwrap_or_else(|| "image".to_owned());
                                                let preview = match &attachment {
                                                    relay_engine::turn::attachments::Attachment::Image(image) => {
                                                        let cached = self.cached_image(
                                                            staged_image_key(&image.data),
                                                            &image.media_type,
                                                            &image.data,
                                                            cx,
                                                        );
                                                        gpui_kit::img(gpui_kit::ImageSource::Image(cached))
                                                            .w(gpui_kit::px(36.))
                                                            .h(gpui_kit::px(36.))
                                                            .rounded(gpui_kit::px(4.))
                                                            .into_any_element()
                                                    }
                                                    _ => div()
                                                        .w(gpui_kit::px(36.))
                                                        .h(gpui_kit::px(36.))
                                                        .rounded(gpui_kit::px(4.))
                                                        .bg(theme.muted)
                                                        .flex()
                                                        .items_center()
                                                        .justify_center()
                                                        .child(Icon::new(IconName::Archive).xsmall())
                                                        .into_any_element(),
                                                };
                                                h_flex()
                                                    .gap_1()
                                                    .items_center()
                                                    .rounded(theme.radius)
                                                    .border_1()
                                                    .border_color(theme.border)
                                                    .bg(theme.background)
                                                    .p_1()
                                                    .child(preview)
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .max_w(px(80.))
                                                            .truncate()
                                                            .child(SharedString::from(label)),
                                                    )
                                                    .child(
                                                        Button::new(SharedString::from(format!(
                                                            "remove-attach-{index}"
                                                        )))
                                                        .ghost()
                                                        .xsmall()
                                                        .icon(Icon::new(IconName::X))
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            this.remove_pending_attachment(index, cx);
                                                        })),
                                                    )
                                                    .into_any_element()
                                            })
                                            .collect();
                                        this.child(
                                            h_flex()
                                                .px_2()
                                                .pt_2()
                                                .gap_2()
                                                .flex_wrap()
                                                .children(thumbs),
                                        )
                                    })
                                    .child(Textarea::new(composer).appearance(false).bordered(false))
                                    .child(
                                        h_flex()
                                            .justify_end()
                                            .items_center()
                                            .child(
                                                h_flex()
                                                    .gap_0p5()
                                                    .items_center()
                                                    .p_0p5()
                                                    .rounded(theme.radius)
                                                    .border_1()
                                                    .border_color(theme.border)
                                                    .bg(theme.background)
                                                    .child(
                                                            Toggle::new("shell-toggle")
                                                                .icon(
                                                                    Icon::new(IconName::Terminal)
                                                                        .small(),
                                                                )
                                                                .label("Shell")
                                                                .checked(self.chat.terminal_open)
                                                                .tooltip("Toggle shell · Ctrl+`")
                                                                .on_click(cx.listener(
                                                                    |this, _, window, cx| {
                                                                        this.toggle_terminal(window, cx);
                                                                    },
                                                                )),
                                                        )
                                                        .child(
                                                            div()
                                                                .w(px(1.))
                                                                .h(px(14.))
                                                                .mx_0p5()
                                                                .bg(theme.border),
                                                        )
                                                    .child(
                                                        Button::new("attach-image")
                                                            .ghost()
                                                            .small()
                                                            .icon(Icon::new(IconName::Plus))
                                                            .tooltip("Attach image")
                                                            .on_click(cx.listener(|this, _, window, cx| {
                                                                this.open_attach_picker(window, cx);
                                                            })),
                                                    )
                                                    .child(if streaming {
                                                        Button::new("stop")
                                                            .danger()
                                                            .icon(Icon::new(IconName::Square))
                                                            .tooltip("Stop generating")
                                                            .on_click(cx.listener(
                                                                |this, _, _, cx| {
                                                                    this.stop_stream(cx);
                                                                },
                                                            ))
                                                            .into_any_element()
                                                    } else {
                                                        Button::new("send")
                                                            .primary()
                                                            .icon(Icon::new(IconName::ArrowUp))
                                                            .tooltip("Send")
                                                            .disabled(!can_send)
                                                            .on_click(cx.listener(
                                                                |this, _, window, cx| {
                                                                    this.send(window, cx);
                                                                },
                                                            ))
                                                            .into_any_element()
                                                    }),
                                            ),
                                    ),
                            ),
                    ),
            )
    }

    /// Open a read-only dialog with the exact system prompt a turn started
    /// now would send, with a Copy button.
    fn view_system_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let model = self.current_model();
        let workspace = relay_core::Workspace::new(&self.workspace_folder).ok();
        let memories = relay_engine::memory::prompt_memories(&self.store, workspace.as_ref());
        let text = relay_engine::agent::system_prompt_text(
            &self.settings,
            &model,
            &self.chat.presets,
            &memories,
            workspace.as_ref(),
            relay_core::FrontEnd::Desktop,
            true,
        );
        let text = SharedString::from(text);
        window.open_dialog(cx, move |dialog, _, _| {
            let copy_text = text.clone();
            dialog
                .title("System prompt")
                .w(px(760.))
                .child(
                    div()
                        .id("system-prompt-text")
                        .max_h(px(440.))
                        .overflow_y_scroll()
                        .text_xs()
                        .child(text.clone()),
                )
                .footer(
                    DialogFooter::new().child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("copy-system-prompt")
                                    .label("Copy")
                                    .icon(Icon::new(IconName::Copy))
                                    .on_click(move |_, window, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            copy_text.to_string(),
                                        ));
                                        window.push_notification("System prompt copied", cx);
                                    }),
                            )
                            .child(
                                Button::new("close-system-prompt")
                                    .primary()
                                    .label("Close")
                                    .on_click(|_, window, cx| window.close_dialog(cx)),
                            ),
                    ),
                )
        });
    }

    fn copy_conversation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let owned: Vec<ChatMessage> = self.messages.iter().map(|m| (**m).clone()).collect();
        let markdown = match self.conversation_id.as_deref() {
            Some(id) => self.store.export_markdown(id).unwrap_or_else(|error| {
                tracing::warn!(%error, "could not export conversation");
                relay_core::conversation_markdown(&self.conversation_title, &owned)
            }),
            None => relay_core::conversation_markdown(&self.conversation_title, &owned),
        };
        if markdown.trim().is_empty() {
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(markdown));
        window.push_notification("Conversation copied as Markdown", cx);
    }
}

/// The divider drawn after the last message a compaction summarized. The
/// messages above it are still saved and shown; the model no longer receives
/// them verbatim.
fn compaction_divider(
    compaction: &relay_core::Compaction,
    cx: &mut Context<RelayApp>,
) -> AnyElement {
    let theme = cx.theme().clone();
    let detail = format!(
        "Context compacted · {} → {} tokens{}",
        format_tokens_exact(compaction.tokens_before),
        format_tokens_exact(compaction.tokens_after),
        if compaction.automatic {
            ""
        } else {
            " (manual)"
        },
    );
    h_flex()
        .w_full()
        .items_center()
        .gap_3()
        .pt_6()
        .child(div().flex_1().h(px(1.)).bg(theme.border))
        .child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(SharedString::from(detail)),
        )
        .child(div().flex_1().h(px(1.)).bg(theme.border))
        .into_any_element()
}

fn suggestion(
    card: &'static crate::welcome::Card,
    theme: &gpui_kit::component::Theme,
    cx: &mut Context<RelayApp>,
) -> AnyElement {
    use crate::welcome::CardAction;
    let (prompt, mode, action) = (card.prompt, card.mode, card.action);
    div()
        .id(card.title)
        .w(px(306.))
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(theme.border)
        .bg(theme.input)
        .p_3()
        .cursor_pointer()
        .hover(|style| style.border_color(theme.primary))
        .on_click(cx.listener(move |this, _, window, cx| match action {
            CardAction::FillPrompt => {
                this.set_agent_mode(mode, cx);
                this.set_prompt(prompt.to_owned(), window, cx);
            }
            CardAction::ChooseFolder => this.open_workspace_picker(window, cx),
        }))
        .child(
            v_flex()
                .gap_1()
                .child(
                    h_flex()
                        .gap_2()
                        .justify_between()
                        .items_start()
                        .child(div().text_sm().font_medium().child(card.title))
                        .when(action == CardAction::FillPrompt, |this| {
                            this.child(
                                div()
                                    .flex_none()
                                    .rounded(theme.radius)
                                    .border_1()
                                    .border_color(theme.border)
                                    .px_1p5()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(mode.label()),
                            )
                        }),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(card.detail),
                ),
        )
        .into_any_element()
}

fn tool_arg_summary(name: &str, args: &serde_json::Value) -> String {
    match name {
        "run_command" => args
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_owned(),
        "grep" | "glob" => args
            .get("pattern")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_owned(),
        "read_file" | "list_dir" | "write_file" | "edit_file" => args
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_owned(),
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

fn truncate_preview(s: &str, max: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= max {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

fn format_cost(cost: f64) -> String {
    if cost >= 1.0 {
        format!("${cost:.2}")
    } else if cost >= 0.01 {
        format!("${cost:.3}")
    } else {
        format!("${cost:.5}")
    }
}

fn guarantee_item(
    title: &'static str,
    detail: &'static str,
    theme: &gpui_kit::component::Theme,
) -> gpui_kit::Div {
    h_flex()
        .items_start()
        .gap_2()
        .child(
            div()
                .mt(px(1.))
                .flex_shrink_0()
                .child(Icon::new(IconName::CircleCheck).text_color(theme.success)),
        )
        .child(
            v_flex()
                .gap_0p5()
                .child(div().text_xs().font_medium().child(title))
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(detail),
                ),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool_use(id: &str) -> ContentBlock {
        ContentBlock::ToolUse {
            id: id.into(),
            name: "read_file".into(),
            arguments: serde_json::json!({}),
        }
    }

    fn tool_result(id: &str) -> ContentBlock {
        ContentBlock::ToolResult {
            id: id.into(),
            output: "ok".into(),
            is_error: false,
        }
    }

    #[test]
    fn the_fingerprint_follows_growth_of_the_last_message() {
        use std::sync::Arc;
        let first = Arc::new(ChatMessage::user("hello"));
        let mut streaming = ChatMessage::assistant("m", vec![ContentBlock::text("a")], None);
        let held = Arc::new(streaming.clone());
        let before = messages_fingerprint(&[first.clone(), held.clone()]);
        assert_eq!(before, messages_fingerprint(&[first.clone(), held]));

        streaming.blocks = vec![ContentBlock::text("a longer answer")];
        let grown = messages_fingerprint(&[first.clone(), Arc::new(streaming)]);
        assert_ne!(before, grown);
        assert_ne!(before, messages_fingerprint(&[first]));
    }

    #[test]
    fn a_legacy_single_text_block_is_one_segment() {
        let blocks = vec![ContentBlock::text("whole answer")];
        assert_eq!(assistant_segments(&blocks), [Segment::Text(0)]);
    }

    #[test]
    fn tool_cards_sit_between_the_text_parts() {
        let blocks = vec![
            ContentBlock::thinking("plan", "claude"),
            ContentBlock::text("I'll check."),
            tool_use("c1"),
            tool_result("c1"),
            ContentBlock::text("Not found."),
        ];
        assert_eq!(
            assistant_segments(&blocks),
            [
                Segment::Thinking(0),
                Segment::Text(1),
                Segment::Tools(vec![2]),
                Segment::Text(4),
            ]
        );
    }

    #[test]
    fn parallel_calls_share_one_run_and_results_get_no_segment() {
        let blocks = vec![
            ContentBlock::text("a"),
            tool_use("c1"),
            tool_use("c2"),
            tool_result("c1"),
            tool_result("c2"),
            ContentBlock::text("b"),
            tool_use("c3"),
            tool_result("c3"),
        ];
        assert_eq!(
            assistant_segments(&blocks),
            [
                Segment::Text(0),
                Segment::Tools(vec![1, 2]),
                Segment::Text(5),
                Segment::Tools(vec![6]),
            ]
        );
    }

    #[test]
    fn blank_blocks_and_attachments_are_skipped() {
        let blocks = vec![
            ContentBlock::text("  \n"),
            ContentBlock::thinking("", "claude"),
            ContentBlock::Unknown,
            ContentBlock::text("x"),
        ];
        assert_eq!(assistant_segments(&blocks), [Segment::Text(3)]);
        assert!(assistant_segments(&[]).is_empty());
    }

    #[test]
    fn block_keys_are_unique_per_message_and_index() {
        assert_ne!(block_key("m1", 1), block_key("m1", 11));
        assert_ne!(block_key("m1", 1), block_key("m11", 1));
        assert_eq!(block_key("m1", 2), "m1#2");
    }
}
