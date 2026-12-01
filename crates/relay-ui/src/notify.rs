//! Background notifications: what to say and when to say it.
//!
//! Delivery is GPUI's system-notification API (`App::show_system_notification`),
//! which hands the work to the platform off the UI thread (a short-lived thread
//! per notification speaking the XDG notification D-Bus interface on Linux,
//! `UNUserNotificationCenter` on macOS, toast notifications on Windows) and
//! reports clicks back on the main thread. This module is the platform-free
//! part: the decision, the wording, and the tag that carries the conversation
//! id through a click.
//!
//! Notifications only inform. They never approve or deny a tool call, and they
//! never include file contents or command text, only the tool's name.

/// Notification title.
pub(crate) const TITLE: &str = "Relay";

const TAG_PREFIX: &str = "relay:conversation:";

const MAX_TITLE_CHARS: usize = 60;
const MAX_REPLY_CHARS: usize = 100;
const MAX_TOOL_CHARS: usize = 60;
const MAX_ERROR_CHARS: usize = 100;

/// What happened that the user may want to hear about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Event<'a> {
    /// An assistant reply finished; `text` is the reply's final text.
    ReplyFinished { title: &'a str, text: &'a str },
    /// A tool call is waiting for the user's approval.
    ApprovalRequested { title: &'a str, tool: &'a str },
    /// A turn ended with an error.
    TurnFailed { title: &'a str, error: &'a str },
}

/// How visible Relay's window is right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Visibility {
    /// No window exists: Relay is in the tray.
    Hidden,
    /// A window exists but is not the active one.
    Unfocused,
    /// A window exists and is active.
    Focused,
}

/// Notify only when the setting is on and the user is not looking at Relay.
pub(crate) fn should_notify(setting: bool, visibility: Visibility) -> bool {
    setting && visibility != Visibility::Focused
}

/// A finished notification, ready for the platform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Notice {
    pub(crate) tag: String,
    pub(crate) body: String,
}

/// Word `event`, which happened in `conversation_id`.
pub(crate) fn compose(event: Event<'_>, conversation_id: &str) -> Notice {
    let body = match event {
        Event::ReplyFinished { title, text } => {
            let title = single_line(title, MAX_TITLE_CHARS);
            let text = single_line(text, MAX_REPLY_CHARS);
            if text.is_empty() {
                format!("{title}: reply finished")
            } else {
                format!("{title}: {text}")
            }
        }
        Event::ApprovalRequested { title, tool } => format!(
            "{} needs your approval: {}",
            single_line(title, MAX_TITLE_CHARS),
            single_line(tool, MAX_TOOL_CHARS)
        ),
        Event::TurnFailed { title, error } => {
            let title = single_line(title, MAX_TITLE_CHARS);
            let error = single_line(error, MAX_ERROR_CHARS);
            if error.is_empty() {
                format!("{title}: the request failed")
            } else {
                format!("{title}: the request failed: {error}")
            }
        }
    };
    Notice {
        tag: tag_for(conversation_id),
        body,
    }
}

/// The notification tag for a conversation. A newer notification with the same
/// tag replaces the older one where the platform supports it.
pub(crate) fn tag_for(conversation_id: &str) -> String {
    format!("{TAG_PREFIX}{conversation_id}")
}

/// The conversation a clicked notification belongs to.
pub(crate) fn conversation_from_tag(tag: &str) -> Option<&str> {
    tag.strip_prefix(TAG_PREFIX).filter(|id| !id.is_empty())
}

/// Collapse all whitespace to single spaces and cut to `max` characters,
/// ending with an ellipsis when something was cut.
fn single_line(text: &str, max: usize) -> String {
    let mut line = String::new();
    let mut count = 0;
    let mut pending_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            pending_space = !line.is_empty();
            continue;
        }
        let needed = if pending_space { 2 } else { 1 };
        if count + needed > max {
            line.push('…');
            return line;
        }
        if pending_space {
            line.push(' ');
            count += 1;
            pending_space = false;
        }
        line.push(ch);
        count += 1;
    }
    line
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_shown_while_the_window_is_focused() {
        for setting in [true, false] {
            assert!(!should_notify(setting, Visibility::Focused));
        }
    }

    #[test]
    fn hidden_or_unfocused_notifies_only_with_the_setting_on() {
        for visibility in [Visibility::Hidden, Visibility::Unfocused] {
            assert!(should_notify(true, visibility));
            assert!(!should_notify(false, visibility));
        }
    }

    #[test]
    fn every_event_kind_follows_the_same_decision() {
        let events = [
            Event::ReplyFinished {
                title: "t",
                text: "x",
            },
            Event::ApprovalRequested {
                title: "t",
                tool: "x",
            },
            Event::TurnFailed {
                title: "t",
                error: "x",
            },
        ];
        for event in events {
            let notice = compose(event, "c1");
            assert_eq!(notice.tag, "relay:conversation:c1");
            assert!(!notice.body.is_empty());
        }
    }

    #[test]
    fn reply_body_is_title_and_a_one_line_snippet() {
        let notice = compose(
            Event::ReplyFinished {
                title: "Trip plan",
                text: "Sure!\n\nHere is   the\tplan.",
            },
            "c1",
        );
        assert_eq!(notice.body, "Trip plan: Sure! Here is the plan.");
        assert!(!notice.body.contains('\n'));
    }

    #[test]
    fn long_replies_are_cut_at_about_one_hundred_characters() {
        let text = "word ".repeat(60);
        let notice = compose(
            Event::ReplyFinished {
                title: "T",
                text: &text,
            },
            "c1",
        );
        let snippet = notice.body.strip_prefix("T: ").expect("prefix");
        assert!((90..=101).contains(&snippet.chars().count()));
        assert!(snippet.ends_with('…'));
    }

    #[test]
    fn an_empty_reply_still_says_something() {
        let notice = compose(
            Event::ReplyFinished {
                title: "T",
                text: "  \n ",
            },
            "c1",
        );
        assert_eq!(notice.body, "T: reply finished");
    }

    #[test]
    fn approval_names_the_conversation_and_the_tool() {
        let notice = compose(
            Event::ApprovalRequested {
                title: "Refactor",
                tool: "run_command",
            },
            "c1",
        );
        assert_eq!(notice.body, "Refactor needs your approval: run_command");
    }

    #[test]
    fn approval_never_carries_more_than_a_short_tool_name() {
        let tool = "x".repeat(500);
        let notice = compose(
            Event::ApprovalRequested {
                title: "Refactor",
                tool: &tool,
            },
            "c1",
        );
        let shown = notice
            .body
            .strip_prefix("Refactor needs your approval: ")
            .expect("prefix");
        assert_eq!(shown.chars().count(), 61);
        assert!(shown.ends_with('…'));
    }

    #[test]
    fn long_titles_are_cut() {
        let title = "t".repeat(200);
        let notice = compose(
            Event::ApprovalRequested {
                title: &title,
                tool: "read_file",
            },
            "c1",
        );
        assert!(notice.body.chars().count() < 120);
        assert!(notice.body.contains('…'));
    }

    #[test]
    fn failure_body_is_short() {
        let notice = compose(
            Event::TurnFailed {
                title: "Chat",
                error: "rate limited\nretry later",
            },
            "c1",
        );
        assert_eq!(
            notice.body,
            "Chat: the request failed: rate limited retry later"
        );
        let long = compose(
            Event::TurnFailed {
                title: "Chat",
                error: &"e".repeat(1000),
            },
            "c1",
        );
        assert!(long.body.chars().count() < 160);
    }

    #[test]
    fn single_line_handles_edges() {
        assert_eq!(single_line("", 10), "");
        assert_eq!(single_line("   ", 10), "");
        assert_eq!(single_line(" a  b ", 10), "a b");
        assert_eq!(single_line("abcdef", 6), "abcdef");
        assert_eq!(single_line("abcdefg", 6), "abcdef…");
        // Multi-byte characters count as one.
        assert_eq!(single_line("ééééé", 3), "ééé…");
    }

    #[test]
    fn the_tag_round_trips_the_conversation() {
        assert_eq!(conversation_from_tag(&tag_for("abc-123")), Some("abc-123"));
        assert_eq!(conversation_from_tag("relay:conversation:"), None);
        assert_eq!(conversation_from_tag("other:thing"), None);
    }
}
