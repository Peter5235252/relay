//! Keeping Relay alive without a window.
//!
//! Closing the window hides Relay to the system tray when background mode is
//! active. Platforms offer no portable "hide" for a window (a Wayland toplevel
//! cannot be hidden at all), so hiding means destroying the window. What must
//! survive is the [`RelayApp`] entity: entities belong to the `App`, not to a
//! window, and the global below holds a strong reference, so conversations,
//! streaming replies, and tool loops keep running while no window exists.
//! Showing Relay again opens a new window whose root is that same entity, after
//! `RelayApp::rebind` recreates the controls that were tied to the old window.
//!
//! Background mode is active only when the setting is on *and* a tray exists,
//! so Relay can never become invisible without a way back.

use std::sync::{Arc, Mutex};

use gpui_kit::component::TitleBar;
use gpui_kit::{
    AnyWindowHandle, App, Entity, Global, KeyBinding, QuitMode, Window, WindowBounds,
    WindowOptions, px, size,
};
use smol::channel::{Receiver, Sender};

use crate::app::RelayApp;
use crate::bundled::{self, BundledState};
use crate::notify;
use crate::theme;
use crate::tray::{self, Command, TrayHandle};

gpui_kit::actions!(relay, [QuitRelay]);

/// The keystroke that quits Relay from its window.
#[cfg(target_os = "macos")]
const QUIT_KEYSTROKE: &str = "cmd-q";
#[cfg(not(target_os = "macos"))]
const QUIT_KEYSTROKE: &str = "ctrl-q";

/// Something that happened outside the UI thread that Relay must react to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Event {
    /// Bring the window up (tray click, a second launch, the Dock icon).
    Show,
    Command(Command),
    /// The tray appeared or disappeared (the StatusNotifierWatcher came or
    /// went). Only Linux's `ksni` backend reports this.
    #[cfg(target_os = "linux")]
    TrayAvailability(bool),
}

/// Whether closing the window keeps Relay running.
pub(crate) fn background_mode(setting: bool, tray_available: bool) -> bool {
    setting && tray_available
}

/// With background mode, only an explicit quit ends the process. Otherwise the
/// platform default applies, which is what Relay did before it had a tray.
pub(crate) fn quit_mode_for(background: bool) -> QuitMode {
    if background {
        QuitMode::Explicit
    } else {
        QuitMode::Default
    }
}

struct Lifecycle {
    app: Entity<RelayApp>,
    bundled: Arc<Mutex<BundledState>>,
    /// "Keep running in the background when the window is closed".
    setting: bool,
    tray_available: bool,
    tray: Option<TrayHandle>,
    /// Where the window was when it was last hidden.
    last_bounds: Option<WindowBounds>,
    /// "Show notifications when Relay is in the background".
    notifications: bool,
    /// Relay was started with `--hidden` and has not yet learned whether the
    /// tray exists. Settled once, in [`tray_started`].
    hidden_start_pending: bool,
}

/// What `install` needs to know about this launch.
pub(crate) struct InstallOptions {
    pub(crate) background_setting: bool,
    pub(crate) notifications: bool,
    /// `--hidden`: keep the window away when a tray can hold Relay.
    pub(crate) start_hidden: bool,
}

impl Global for Lifecycle {}

impl Lifecycle {
    fn background(&self) -> bool {
        background_mode(self.setting, self.tray_available)
    }
}

/// Window options shared by the first window and every reopened one.
pub(crate) fn window_options(bounds: Option<WindowBounds>, cx: &App) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(
            bounds.unwrap_or_else(|| WindowBounds::centered(size(px(1280.), px(840.)), cx)),
        ),
        window_min_size: Some(size(px(980.), px(620.))),
        app_id: Some("io.github.csemanpeter.Relay".into()),
        window_decorations: Some(gpui_kit::WindowDecorations::Client),
        ..TitleBar::window_options()
    }
}

/// Set up background mode once the first window exists: the global, quit
/// handling, the tray, and the task that delivers events to the UI.
pub(crate) fn install(
    app: Entity<RelayApp>,
    bundled: Arc<Mutex<BundledState>>,
    options: InstallOptions,
    events: (Sender<Event>, Receiver<Event>),
    cx: &mut App,
) {
    let (sender, receiver) = events;
    cx.set_global(Lifecycle {
        app,
        bundled: bundled.clone(),
        setting: options.background_setting,
        tray_available: false,
        tray: None,
        last_bounds: None,
        notifications: options.notifications,
        hidden_start_pending: options.start_hidden,
    });
    sync_quit_mode(cx);

    // A click on a notification arrives on the main thread (GPUI forwards it
    // from the platform's delivery thread), so it needs no polling.
    cx.on_system_notification_response(|response, cx| {
        notification_clicked(notify::conversation_from_tag(&response.tag), cx);
    });

    cx.bind_keys([KeyBinding::new(QUIT_KEYSTROKE, QuitRelay, None)]);
    cx.on_action(|_: &QuitRelay, cx| request_quit(cx));
    #[cfg(target_os = "macos")]
    cx.set_menus(vec![
        gpui_kit::Menu::new("Relay").items([gpui_kit::MenuItem::action("Quit Relay", QuitRelay)]),
    ]);

    // Remove the tray icon on the way out, whichever path quits.
    cx.on_app_quit(|cx| {
        let tray = if cx.has_global::<Lifecycle>() {
            cx.global_mut::<Lifecycle>().tray.take()
        } else {
            None
        };
        let shutdown = tray.map(TrayHandle::shutdown);
        async move {
            if let Some(shutdown) = shutdown {
                shutdown.await;
            }
        }
    })
    .detach();

    // One awaiting task, no timers: tray callbacks and second launches push
    // into the channel and this wakes only when something arrives.
    cx.spawn(async move |cx| {
        while let Ok(event) = receiver.recv().await {
            cx.update(|cx| handle(event, cx));
        }
    })
    .detach();

    crate::startup::mark("starting the tray");
    tray::start(&sender, &bundled, cx);
}

fn handle(event: Event, cx: &mut App) {
    match event {
        Event::Show | Event::Command(Command::Show) => {
            show_window(cx);
        }
        Event::Command(Command::NewChat) => {
            let Some(handle) = show_window(cx) else {
                return;
            };
            let app = cx.global::<Lifecycle>().app.clone();
            let _ = handle.update(cx, |_, window, cx| {
                app.update(cx, |app, cx| app.new_chat(window, cx));
            });
        }
        Event::Command(Command::StopModel) => stop_local_model(cx),
        Event::Command(Command::Quit) => request_quit(cx),
        #[cfg(target_os = "linux")]
        Event::TrayAvailability(available) => tray_availability_changed(available, cx),
    }
}

/// Whether closing the window keeps Relay running right now.
pub(crate) fn background_active(cx: &App) -> bool {
    cx.try_global::<Lifecycle>()
        .is_some_and(|lifecycle| lifecycle.background())
}

fn sync_quit_mode(cx: &mut App) {
    let background = background_active(cx);
    cx.set_quit_mode(quit_mode_for(background));
}

/// The settings screen saved a new value for the background toggle.
pub(crate) fn set_background_setting(on: bool, cx: &mut App) {
    if !cx.has_global::<Lifecycle>() {
        return;
    }
    cx.global_mut::<Lifecycle>().setting = on;
    sync_quit_mode(cx);
}

/// The settings screen saved a new value for the notifications toggle.
pub(crate) fn set_notifications_setting(on: bool, cx: &mut App) {
    if cx.has_global::<Lifecycle>() {
        cx.global_mut::<Lifecycle>().notifications = on;
    }
}

/// The tray backend finished starting (or failed to).
pub(crate) fn tray_started(tray: Option<TrayHandle>, cx: &mut App) {
    if !cx.has_global::<Lifecycle>() {
        return;
    }
    let available = tray.is_some();
    cx.global_mut::<Lifecycle>().tray = tray;
    tray_availability_changed(available, cx);
    settle_hidden_start(cx);
}

/// A `--hidden` launch opened its first window only because the app entity
/// needs one. Now that the tray's state is known: with background mode active,
/// drop the window so only the tray remains; otherwise Relay must stay
/// reachable, so the window is shown.
///
/// macOS and Windows honor `show: false`, so their window was never visible
/// and a window to keep is recreated visible. Wayland and X11 ignore it (the
/// window has been on screen since it opened), so there it is simply kept.
fn settle_hidden_start(cx: &mut App) {
    let Some(lifecycle) = cx.try_global::<Lifecycle>() else {
        return;
    };
    if !lifecycle.hidden_start_pending {
        return;
    }
    let hide = lifecycle.background();
    cx.global_mut::<Lifecycle>().hidden_start_pending = false;
    if !hide && cfg!(target_os = "linux") {
        return;
    }
    for handle in cx.windows() {
        let _ = handle.update(cx, |_, window, _| window.remove_window());
    }
    if !hide {
        show_window(cx);
    }
}

/// How visible the window is: absent (tray), present but not active, or active.
/// "Active" is GPUI's window-active state, which follows the platform's
/// keyboard focus for the toplevel (xdg-toplevel `activated` on Wayland), so it
/// is best effort wherever a compositor does not report it.
fn window_visibility(cx: &mut App) -> notify::Visibility {
    let windows = cx.windows();
    if windows.is_empty() {
        return notify::Visibility::Hidden;
    }
    // A window that cannot be read is in the middle of an update, which means
    // the user is working in it.
    let active = windows.into_iter().any(|handle| {
        handle
            .update(cx, |_, window, _| window.is_window_active())
            .unwrap_or(true)
    });
    if active {
        notify::Visibility::Focused
    } else {
        notify::Visibility::Unfocused
    }
}

/// Post a system notification for `event` when Relay is in the background and
/// the setting is on. Returns at once: the platform delivers it off the UI
/// thread, and a missing notification service is logged by the platform layer
/// and otherwise ignored.
pub(crate) fn notify(event: notify::Event<'_>, conversation_id: &str, cx: &mut App) {
    let Some(lifecycle) = cx.try_global::<Lifecycle>() else {
        return;
    };
    if !lifecycle.notifications {
        return;
    }
    let visibility = window_visibility(cx);
    if !notify::should_notify(true, visibility) {
        return;
    }
    let notice = notify::compose(event, conversation_id);
    cx.show_system_notification(gpui_kit::SystemNotification {
        tag: notice.tag.into(),
        title: notify::TITLE.into(),
        body: notice.body.into(),
        actions: Vec::new(),
    });
}

/// The user clicked a notification: bring Relay up and, where it cannot disturb
/// anything, show the conversation the notification was about.
fn notification_clicked(conversation_id: Option<&str>, cx: &mut App) {
    let Some(handle) = show_window(cx) else {
        return;
    };
    let Some(id) = conversation_id else {
        return;
    };
    let app = cx.global::<Lifecycle>().app.clone();
    let _ = handle.update(cx, |_, window, cx| {
        app.update(cx, |app, cx| {
            app.open_conversation_from_notification(id, window, cx);
        });
    });
}

/// The tray appeared or went away. Without one, closing must quit again, and a
/// hidden Relay comes back rather than staying invisible.
pub(crate) fn tray_availability_changed(available: bool, cx: &mut App) {
    if !cx.has_global::<Lifecycle>() {
        return;
    }
    cx.global_mut::<Lifecycle>().tray_available = available;
    sync_quit_mode(cx);
    if !available && cx.windows().is_empty() {
        show_window(cx);
    }
}

/// Push the local-server state into a tray menu that cannot ask on demand.
pub(crate) fn refresh_tray_menu(cx: &mut App) {
    let Some(lifecycle) = cx.try_global::<Lifecycle>() else {
        return;
    };
    let running = bundled::spawned_server(&lifecycle.bundled).is_some();
    if let Some(tray) = &lifecycle.tray {
        tray.refresh_menu(running);
    }
}

fn stop_local_model(cx: &mut App) {
    let (app, state) = {
        let lifecycle = cx.global::<Lifecycle>();
        (lifecycle.app.clone(), lifecycle.bundled.clone())
    };
    // Only a server this Relay started is ours to stop.
    if bundled::spawned_server(&state).is_some() {
        bundled::stop(&state);
    }
    refresh_tray_menu(cx);
    app.update(cx, |_, cx| cx.notify());
}

/// Remember where the window is so it reopens in the same place.
pub(crate) fn note_bounds(window: &Window, cx: &mut App) {
    if cx.has_global::<Lifecycle>() {
        cx.global_mut::<Lifecycle>().last_bounds = Some(window.window_bounds());
    }
}

/// Close the window and keep Relay running in the tray.
pub(crate) fn hide_window(window: &mut Window, cx: &mut App) {
    note_bounds(window, cx);
    window.remove_window();
}

/// Bring the window up: focus it if it exists, otherwise open a new one around
/// the surviving app entity. `None` when there is nothing to show.
pub(crate) fn show_window(cx: &mut App) -> Option<AnyWindowHandle> {
    if !cx.has_global::<Lifecycle>() {
        return None;
    }
    if let Some(handle) = cx.windows().into_iter().next() {
        cx.activate(true);
        let _ = handle.update(cx, |_, window, _| window.activate_window());
        return Some(handle);
    }
    let (app, bounds) = {
        let lifecycle = cx.global::<Lifecycle>();
        (lifecycle.app.clone(), lifecycle.last_bounds)
    };
    let settings = app.read(cx).settings.clone();
    let options = window_options(bounds, cx);
    cx.activate(true);
    let opened = gpui_kit::open_window(options, cx, move |window, cx| {
        theme::apply_theme(&settings, window, cx);
        app.update(cx, |app, cx| app.rebind(window, cx));
        app
    });
    match opened {
        Ok((handle, _)) => {
            let _ = handle.update(cx, |_, window, _| window.activate_window());
            Some(handle)
        }
        Err(error) => {
            tracing::error!(%error, "Relay could not reopen its window");
            None
        }
    }
}

/// Quit from the tray menu or the quit shortcut. Asks about a local model
/// server Relay started, showing the window first when it is hidden.
pub(crate) fn request_quit(cx: &mut App) {
    if !cx.has_global::<Lifecycle>() {
        cx.quit();
        return;
    }
    let guard = cx.global::<Lifecycle>().app.read(cx).close_guard().clone();
    guard.request_quit(cx);
}

/// Quit now: the question (if any) is answered.
pub(crate) fn quit_now(cx: &mut App) {
    if cx.has_global::<Lifecycle>() {
        let guard = cx.global::<Lifecycle>().app.read(cx).close_guard().clone();
        guard.confirm();
    }
    cx.quit();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_needs_both_the_setting_and_a_tray() {
        assert!(background_mode(true, true));
        assert!(!background_mode(true, false));
        assert!(!background_mode(false, true));
        assert!(!background_mode(false, false));
    }

    #[test]
    fn quit_mode_is_explicit_only_in_background_mode() {
        assert_eq!(quit_mode_for(true), QuitMode::Explicit);
        // Everything else keeps the platform default, as before the tray.
        assert_eq!(quit_mode_for(false), QuitMode::Default);
    }
}
