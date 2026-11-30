//! Closing the app: offer to shut down the local model server first.
//!
//! Relay starts `llama-server` for the bundled local model and used to leave it
//! running when the app closed. When this app instance spawned a server that is
//! still alive, closing the window asks whether to shut it down. A server that
//! was already running before this session (and merely reused) is not ours to
//! stop, so it never triggers the prompt.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::DialogFooter;
use gpui_kit::component::{WindowExt as _, h_flex};
use gpui_kit::{App, ParentElement as _, Styled as _, Window};

use crate::bundled::{self, BundledState, BundledVariant};

/// What closing the app should do before it quits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CloseAction {
    /// Nothing is running that Relay started; quit immediately.
    QuitNow,
    /// Ask whether to shut the local model server down first.
    AskAboutServer,
}

/// Decide what a close request needs. `server_running_by_us` is true only for
/// a `llama-server` this app instance spawned and that is still alive.
pub(crate) fn close_action(server_running_by_us: bool) -> CloseAction {
    if server_running_by_us {
        CloseAction::AskAboutServer
    } else {
        CloseAction::QuitNow
    }
}

/// Where a close attempt stands. One prompt per attempt: while it is open, new
/// close requests are ignored; once answered, the close goes through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Idle,
    Asking,
    Confirmed,
}

/// What to do with one close request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Decision {
    Allow,
    Block,
    Prompt,
}

fn decide(phase: Phase, action: CloseAction) -> Decision {
    match (phase, action) {
        (Phase::Confirmed, _) | (Phase::Idle, CloseAction::QuitNow) => Decision::Allow,
        (Phase::Asking, _) => Decision::Block,
        (Phase::Idle, CloseAction::AskAboutServer) => Decision::Prompt,
    }
}

/// What a click on the client-drawn title-bar close button does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TitleBarClick {
    /// Nothing to ask: quit the app now.
    Quit,
    /// Open the shut-down question.
    ShowDialog,
    /// The question is already open; the click does nothing.
    Ignore,
}

fn title_bar_click(phase: Phase, action: CloseAction) -> TitleBarClick {
    match decide(phase, action) {
        Decision::Allow => TitleBarClick::Quit,
        Decision::Prompt => TitleBarClick::ShowDialog,
        Decision::Block => TitleBarClick::Ignore,
    }
}

const PROMPT_TITLE: &str = "Shut down the local model server?";

fn prompt_detail(variant: BundledVariant) -> String {
    format!(
        "Relay started llama-server for {} and it is still running in the background. \
         Shut it down now? If you keep it running, Relay will reuse it next time.",
        variant.display_name()
    )
}

/// Shared by every way of closing the window (window manager close, the
/// title-bar button, Alt+F4) so they all ask the same single question.
#[derive(Clone)]
pub(crate) struct CloseGuard {
    phase: Rc<Cell<Phase>>,
    bundled: Arc<Mutex<BundledState>>,
}

impl CloseGuard {
    pub(crate) fn new(bundled: Arc<Mutex<BundledState>>) -> Self {
        Self {
            phase: Rc::new(Cell::new(Phase::Idle)),
            bundled,
        }
    }

    /// Hook the platform's window-close request (native close button, Alt+F4,
    /// the compositor's close, Cmd+W) into the guard.
    pub(crate) fn install(&self, window: &Window, cx: &App) {
        let guard = self.clone();
        window.on_window_should_close(cx, move |window, cx| guard.request_close(window, cx));
    }

    /// The title-bar close button (Linux). Quits the app explicitly, the same
    /// way the dialog answers do, rather than only removing the window.
    pub(crate) fn close_from_title_bar(&self, window: &mut Window, cx: &mut App) {
        let action = close_action(bundled::spawned_server(&self.bundled).is_some());
        match title_bar_click(self.phase.get(), action) {
            TitleBarClick::Quit => {
                self.phase.set(Phase::Confirmed);
                cx.quit();
            }
            TitleBarClick::ShowDialog => {
                self.request_close(window, cx);
            }
            TitleBarClick::Ignore => {}
        }
    }

    /// Whether the window may close now. When it may not, a prompt is opened
    /// (once) and the answer quits the app itself.
    pub(crate) fn request_close(&self, window: &mut Window, cx: &mut App) -> bool {
        let server = bundled::spawned_server(&self.bundled);
        match decide(self.phase.get(), close_action(server.is_some())) {
            Decision::Allow => true,
            Decision::Block => false,
            Decision::Prompt => {
                let Some(variant) = server else {
                    return true;
                };
                self.phase.set(Phase::Asking);
                let guard = self.clone();
                // The platform calls us mid-event; open the dialog afterwards.
                window.defer(cx, move |window, cx| guard.open_prompt(variant, window, cx));
                false
            }
        }
    }

    fn open_prompt(&self, variant: BundledVariant, window: &mut Window, cx: &mut App) {
        let guard = self.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            let yes = guard.clone();
            let no = guard.clone();
            let dismissed = guard.clone();
            dialog
                .title(PROMPT_TITLE)
                .child(prompt_detail(variant))
                .footer(
                    DialogFooter::new().child(
                        h_flex()
                            .gap_2()
                            .child(Button::new("close-keep-server").label("No").on_click(
                                move |_, window, cx| {
                                    no.finish(false, window, cx);
                                },
                            ))
                            .child(
                                Button::new("close-stop-server")
                                    .primary()
                                    .label("Yes")
                                    .on_click(move |_, window, cx| {
                                        yes.finish(true, window, cx);
                                    }),
                            ),
                    ),
                )
                // Escape, Enter, or any other dismissal cancels the close.
                .on_close(move |_, _, _| {
                    if dismissed.phase.get() == Phase::Asking {
                        dismissed.phase.set(Phase::Idle);
                    }
                })
        });
    }

    /// Apply the answer, then quit.
    fn finish(&self, stop_server: bool, window: &mut Window, cx: &mut App) {
        if stop_server {
            bundled::stop(&self.bundled);
        }
        self.phase.set(Phase::Confirmed);
        window.close_dialog(cx);
        cx.quit();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quits_immediately_without_a_server_we_started() {
        assert_eq!(close_action(false), CloseAction::QuitNow);
    }

    #[test]
    fn asks_when_we_started_the_server() {
        assert_eq!(close_action(true), CloseAction::AskAboutServer);
    }

    #[test]
    fn idle_close_follows_the_action() {
        assert_eq!(decide(Phase::Idle, CloseAction::QuitNow), Decision::Allow);
        assert_eq!(
            decide(Phase::Idle, CloseAction::AskAboutServer),
            Decision::Prompt
        );
    }

    #[test]
    fn repeated_close_requests_do_not_prompt_again() {
        assert_eq!(
            decide(Phase::Asking, CloseAction::AskAboutServer),
            Decision::Block
        );
    }

    #[test]
    fn an_answered_prompt_lets_the_close_through() {
        assert_eq!(
            decide(Phase::Confirmed, CloseAction::AskAboutServer),
            Decision::Allow
        );
        assert_eq!(
            decide(Phase::Confirmed, CloseAction::QuitNow),
            Decision::Allow
        );
    }

    #[test]
    fn title_bar_click_quits_when_nothing_is_ours() {
        assert_eq!(
            title_bar_click(Phase::Idle, CloseAction::QuitNow),
            TitleBarClick::Quit
        );
    }

    #[test]
    fn title_bar_click_asks_once() {
        assert_eq!(
            title_bar_click(Phase::Idle, CloseAction::AskAboutServer),
            TitleBarClick::ShowDialog
        );
        assert_eq!(
            title_bar_click(Phase::Asking, CloseAction::AskAboutServer),
            TitleBarClick::Ignore
        );
        // A server that vanished while the dialog is open still must not
        // close the app from under it.
        assert_eq!(
            title_bar_click(Phase::Asking, CloseAction::QuitNow),
            TitleBarClick::Ignore
        );
    }

    #[test]
    fn title_bar_click_after_an_answer_quits() {
        for action in [CloseAction::QuitNow, CloseAction::AskAboutServer] {
            assert_eq!(
                title_bar_click(Phase::Confirmed, action),
                TitleBarClick::Quit
            );
        }
    }

    #[test]
    fn prompt_text_names_the_model_and_reuse() {
        let detail = prompt_detail(BundledVariant::Standard);
        assert!(detail.contains("Nemotron 3.5 Bolt E4B"));
        assert!(detail.contains("Relay started llama-server"));
        assert!(detail.contains("reuse it next time"));
    }
}
