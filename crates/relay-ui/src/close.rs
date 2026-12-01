//! Closing and quitting the app.
//!
//! Relay starts `llama-server` for the bundled local model and used to leave it
//! running when the app closed. When this app instance spawned a server that is
//! still alive, *quitting* asks whether to shut it down. A server that was
//! already running before this session (and merely reused) is not ours to
//! stop, so it never triggers the prompt.
//!
//! Closing the window and quitting are different things once Relay can run in
//! the system tray (see `lifecycle`):
//!
//! - With background mode active (the setting is on and a tray exists), a close
//!   request only hides the window. Nothing is asked, nothing is stopped.
//! - Otherwise a close request is a quit request and asks the question, exactly
//!   as before the tray existed.
//! - Quit from the tray menu or Ctrl+Q / Cmd+Q always quits, asking first when
//!   a server of ours is running.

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
    /// Let the window close (and the app quit with it).
    Allow,
    Block,
    Prompt,
    /// Close the window but keep Relay running in the tray.
    Hide,
}

fn decide(phase: Phase, action: CloseAction) -> Decision {
    match (phase, action) {
        (Phase::Confirmed, _) | (Phase::Idle, CloseAction::QuitNow) => Decision::Allow,
        (Phase::Asking, _) => Decision::Block,
        (Phase::Idle, CloseAction::AskAboutServer) => Decision::Prompt,
    }
}

/// What a request to close the window does. `background` is whether Relay
/// keeps running without a window (see `lifecycle::background_active`).
///
/// Hiding never prompts. A quit that is already confirmed goes through, and a
/// quit prompt that is open swallows further close requests.
fn close_decision(background: bool, phase: Phase, action: CloseAction) -> Decision {
    if !background {
        return decide(phase, action);
    }
    match phase {
        Phase::Idle => Decision::Hide,
        Phase::Asking => Decision::Block,
        Phase::Confirmed => Decision::Allow,
    }
}

/// What a request to quit the app does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QuitStep {
    /// Quit right now.
    QuitNow,
    /// Ask in the open window.
    Prompt,
    /// The window is hidden: show it, then ask.
    ShowThenPrompt,
    /// A question is already open; only bring its window forward.
    Focus,
}

fn quit_step(phase: Phase, window_visible: bool, action: CloseAction) -> QuitStep {
    match (phase, action) {
        (Phase::Confirmed, _) | (Phase::Idle, CloseAction::QuitNow) => QuitStep::QuitNow,
        (Phase::Asking, _) => QuitStep::Focus,
        (Phase::Idle, CloseAction::AskAboutServer) if window_visible => QuitStep::Prompt,
        (Phase::Idle, CloseAction::AskAboutServer) => QuitStep::ShowThenPrompt,
    }
}

/// What a click on the client-drawn title-bar close button does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TitleBarClick {
    /// Nothing to ask: quit the app now.
    Quit,
    /// Close the window and keep running in the tray.
    Hide,
    /// Open the shut-down question.
    ShowDialog,
    /// The question is already open; the click does nothing.
    Ignore,
}

fn title_bar_click(background: bool, phase: Phase, action: CloseAction) -> TitleBarClick {
    match close_decision(background, phase, action) {
        Decision::Allow => TitleBarClick::Quit,
        Decision::Hide => TitleBarClick::Hide,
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
/// title-bar button, Alt+F4) and by quitting, so they all ask the same single
/// question.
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

    /// A new window is taking over: any question of the old one is gone with
    /// its dialog layer.
    pub(crate) fn reset(&self) {
        self.phase.set(Phase::Idle);
    }

    /// Mark the quit as decided so the platform closing windows on the way out
    /// does not ask again.
    pub(crate) fn confirm(&self) {
        self.phase.set(Phase::Confirmed);
    }

    /// The variant of a server this app instance started and that still runs.
    pub(crate) fn spawned_server(&self) -> Option<BundledVariant> {
        bundled::spawned_server(&self.bundled)
    }

    /// The title-bar close button (Linux). Hides the window to the tray, or
    /// quits the app explicitly, the same way the dialog answers do, rather
    /// than only removing the window.
    pub(crate) fn close_from_title_bar(&self, window: &mut Window, cx: &mut App) {
        let action = close_action(self.spawned_server().is_some());
        let background = crate::lifecycle::background_active(cx);
        match title_bar_click(background, self.phase.get(), action) {
            TitleBarClick::Quit => {
                crate::lifecycle::quit_now(cx);
            }
            TitleBarClick::Hide => {
                crate::lifecycle::hide_window(window, cx);
            }
            TitleBarClick::ShowDialog => {
                self.request_close(window, cx);
            }
            TitleBarClick::Ignore => {}
        }
    }

    /// Whether the window may close now. When it may not, a prompt is opened
    /// (once) and the answer quits the app itself. With background mode active
    /// the window simply closes and Relay keeps running.
    pub(crate) fn request_close(&self, window: &mut Window, cx: &mut App) -> bool {
        let server = self.spawned_server();
        let background = crate::lifecycle::background_active(cx);
        match close_decision(background, self.phase.get(), close_action(server.is_some())) {
            Decision::Allow => true,
            Decision::Block => false,
            Decision::Hide => {
                crate::lifecycle::note_bounds(window, cx);
                true
            }
            Decision::Prompt => {
                let Some(variant) = server else {
                    return true;
                };
                self.begin_prompt(variant, window, cx);
                false
            }
        }
    }

    /// Quit the app (tray menu, Ctrl+Q / Cmd+Q). Asks about a server we
    /// started first, showing the window if it is hidden.
    pub(crate) fn request_quit(&self, cx: &mut App) {
        let server = self.spawned_server();
        let visible = !cx.windows().is_empty();
        match quit_step(self.phase.get(), visible, close_action(server.is_some())) {
            QuitStep::QuitNow => crate::lifecycle::quit_now(cx),
            QuitStep::Focus => {
                crate::lifecycle::show_window(cx);
            }
            QuitStep::Prompt | QuitStep::ShowThenPrompt => {
                let Some(variant) = server else {
                    return crate::lifecycle::quit_now(cx);
                };
                let Some(handle) = crate::lifecycle::show_window(cx) else {
                    // No window to ask in: do not leave the user stuck.
                    return crate::lifecycle::quit_now(cx);
                };
                let guard = self.clone();
                let _ = handle.update(cx, |_, window, cx| guard.begin_prompt(variant, window, cx));
            }
        }
    }

    fn begin_prompt(&self, variant: BundledVariant, window: &mut Window, cx: &mut App) {
        self.phase.set(Phase::Asking);
        let guard = self.clone();
        // The platform may call us mid-event; open the dialog afterwards.
        window.defer(cx, move |window, cx| guard.open_prompt(variant, window, cx));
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
        window.close_dialog(cx);
        crate::lifecycle::quit_now(cx);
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
            title_bar_click(false, Phase::Idle, CloseAction::QuitNow),
            TitleBarClick::Quit
        );
    }

    #[test]
    fn title_bar_click_asks_once() {
        assert_eq!(
            title_bar_click(false, Phase::Idle, CloseAction::AskAboutServer),
            TitleBarClick::ShowDialog
        );
        assert_eq!(
            title_bar_click(false, Phase::Asking, CloseAction::AskAboutServer),
            TitleBarClick::Ignore
        );
        // A server that vanished while the dialog is open still must not
        // close the app from under it.
        assert_eq!(
            title_bar_click(false, Phase::Asking, CloseAction::QuitNow),
            TitleBarClick::Ignore
        );
    }

    #[test]
    fn title_bar_click_after_an_answer_quits() {
        for action in [CloseAction::QuitNow, CloseAction::AskAboutServer] {
            assert_eq!(
                title_bar_click(false, Phase::Confirmed, action),
                TitleBarClick::Quit
            );
        }
    }

    const ACTIONS: [CloseAction; 2] = [CloseAction::QuitNow, CloseAction::AskAboutServer];
    const PHASES: [Phase; 3] = [Phase::Idle, Phase::Asking, Phase::Confirmed];

    #[test]
    fn with_background_off_a_close_request_decides_as_before() {
        // The toggle-off (and no-tray) path keeps today's guarantees exactly.
        for phase in PHASES {
            for action in ACTIONS {
                assert_eq!(
                    close_decision(false, phase, action),
                    decide(phase, action),
                    "{phase:?} {action:?}"
                );
            }
        }
    }

    #[test]
    fn with_background_on_an_idle_close_hides_whatever_is_running() {
        for action in ACTIONS {
            assert_eq!(
                close_decision(true, Phase::Idle, action),
                Decision::Hide,
                "{action:?}"
            );
        }
    }

    #[test]
    fn hiding_never_prompts() {
        for phase in PHASES {
            for action in ACTIONS {
                assert_ne!(close_decision(true, phase, action), Decision::Prompt);
            }
        }
    }

    #[test]
    fn with_background_on_an_open_question_blocks_and_an_answer_allows() {
        for action in ACTIONS {
            assert_eq!(close_decision(true, Phase::Asking, action), Decision::Block);
            assert_eq!(
                close_decision(true, Phase::Confirmed, action),
                Decision::Allow
            );
        }
    }

    #[test]
    fn title_bar_hides_in_background_mode() {
        for action in ACTIONS {
            assert_eq!(
                title_bar_click(true, Phase::Idle, action),
                TitleBarClick::Hide
            );
            assert_eq!(
                title_bar_click(true, Phase::Asking, action),
                TitleBarClick::Ignore
            );
            assert_eq!(
                title_bar_click(true, Phase::Confirmed, action),
                TitleBarClick::Quit
            );
        }
    }

    #[test]
    fn quit_without_our_server_quits_whether_hidden_or_not() {
        for visible in [true, false] {
            assert_eq!(
                quit_step(Phase::Idle, visible, CloseAction::QuitNow),
                QuitStep::QuitNow
            );
        }
    }

    #[test]
    fn quit_with_our_server_asks_and_shows_a_hidden_window_first() {
        assert_eq!(
            quit_step(Phase::Idle, true, CloseAction::AskAboutServer),
            QuitStep::Prompt
        );
        assert_eq!(
            quit_step(Phase::Idle, false, CloseAction::AskAboutServer),
            QuitStep::ShowThenPrompt
        );
    }

    #[test]
    fn quit_while_asking_only_focuses_and_after_an_answer_quits() {
        for visible in [true, false] {
            for action in ACTIONS {
                assert_eq!(quit_step(Phase::Asking, visible, action), QuitStep::Focus);
                assert_eq!(
                    quit_step(Phase::Confirmed, visible, action),
                    QuitStep::QuitNow
                );
            }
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
