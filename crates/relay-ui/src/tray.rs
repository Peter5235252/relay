//! The system tray icon: its menu model and the per-platform backends.
//!
//! - Linux: a StatusNotifierItem over D-Bus (`ksni`, no GTK). It only works
//!   when the desktop runs a StatusNotifierWatcher (KDE, or GNOME with the
//!   AppIndicator extension); when it does not, there is no tray and Relay
//!   behaves as if it had none (closing the window quits).
//! - macOS and Windows: `tray-icon`, created on the main thread inside the GPUI
//!   run loop.
//!
//! Backends never touch the UI directly. They send [`Event`]s into an async
//! channel that one GPUI task awaits (see `lifecycle`), so nothing polls.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::start;

#[cfg(any(target_os = "macos", windows))]
mod desktop;
#[cfg(any(target_os = "macos", windows))]
pub(crate) use desktop::start;

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(crate) fn start(
    _events: &smol::channel::Sender<crate::lifecycle::Event>,
    _bundled: &std::sync::Arc<std::sync::Mutex<crate::bundled::BundledState>>,
    _cx: &mut gpui_kit::App,
) {
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod icons;

/// Helper text of the "keep running in the background" setting.
#[cfg(target_os = "macos")]
pub(crate) const BACKGROUND_HELP: &str =
    "Closing the window keeps Relay in the menu bar. Quit from the menu bar or with Cmd+Q.";
/// Helper text of the "keep running in the background" setting.
#[cfg(not(target_os = "macos"))]
pub(crate) const BACKGROUND_HELP: &str =
    "Closing the window keeps Relay in the system tray. Quit from the tray menu or with Ctrl+Q.";

/// What a tray menu item asks Relay to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Command {
    Show,
    NewChat,
    StopModel,
    Quit,
}

/// One row of the tray menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MenuEntry {
    Item(Command, &'static str),
    Separator,
}

impl Command {
    /// A stable id for platforms that identify menu items by string.
    #[cfg(any(target_os = "macos", windows))]
    fn id(self) -> &'static str {
        match self {
            Self::Show => "relay.show",
            Self::NewChat => "relay.new-chat",
            Self::StopModel => "relay.stop-model",
            Self::Quit => "relay.quit",
        }
    }

    #[cfg(any(target_os = "macos", windows))]
    fn from_id(id: &str) -> Option<Self> {
        [Self::Show, Self::NewChat, Self::StopModel, Self::Quit]
            .into_iter()
            .find(|command| command.id() == id)
    }
}

/// The tray menu: Show Relay, New chat, then "Stop local model" only while a
/// local model server Relay started is running, then Quit Relay.
pub(crate) fn menu_model(server_running: bool) -> Vec<MenuEntry> {
    let mut entries = vec![
        MenuEntry::Item(Command::Show, "Show Relay"),
        MenuEntry::Item(Command::NewChat, "New chat"),
        MenuEntry::Separator,
    ];
    if server_running {
        entries.push(MenuEntry::Item(Command::StopModel, "Stop local model"));
        entries.push(MenuEntry::Separator);
    }
    entries.push(MenuEntry::Item(Command::Quit, "Quit Relay"));
    entries
}

/// Name shown for the tray item.
pub(crate) const TITLE: &str = "Relay";

/// A running tray, owned by the lifecycle global. Dropping it removes the icon.
pub(crate) struct TrayHandle {
    #[cfg(target_os = "linux")]
    inner: linux::Handle,
    #[cfg(any(target_os = "macos", windows))]
    inner: desktop::Handle,
}

impl TrayHandle {
    /// Rebuild the menu for the current local-server state. Only needed where
    /// the host cannot ask us right before it shows the menu.
    pub(crate) fn refresh_menu(&self, server_running: bool) {
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        self.inner.refresh_menu(server_running);
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        let _ = server_running;
    }

    /// Remove the icon. The future finishes the platform's shutdown.
    pub(crate) fn shutdown(self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()>>> {
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        return self.inner.shutdown();
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        Box::pin(std::future::ready(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commands(entries: &[MenuEntry]) -> Vec<Command> {
        entries
            .iter()
            .filter_map(|entry| match entry {
                MenuEntry::Item(command, _) => Some(*command),
                MenuEntry::Separator => None,
            })
            .collect()
    }

    #[test]
    fn menu_without_a_server_has_show_new_chat_and_quit() {
        let menu = menu_model(false);
        assert_eq!(
            commands(&menu),
            vec![Command::Show, Command::NewChat, Command::Quit]
        );
        assert!(!commands(&menu).contains(&Command::StopModel));
    }

    #[test]
    fn menu_with_a_server_adds_stop_local_model_before_quit() {
        let menu = menu_model(true);
        assert_eq!(
            commands(&menu),
            vec![
                Command::Show,
                Command::NewChat,
                Command::StopModel,
                Command::Quit
            ]
        );
    }

    #[test]
    fn menu_labels_and_separators_follow_the_design() {
        assert_eq!(
            menu_model(true),
            vec![
                MenuEntry::Item(Command::Show, "Show Relay"),
                MenuEntry::Item(Command::NewChat, "New chat"),
                MenuEntry::Separator,
                MenuEntry::Item(Command::StopModel, "Stop local model"),
                MenuEntry::Separator,
                MenuEntry::Item(Command::Quit, "Quit Relay"),
            ]
        );
        assert_eq!(
            menu_model(false),
            vec![
                MenuEntry::Item(Command::Show, "Show Relay"),
                MenuEntry::Item(Command::NewChat, "New chat"),
                MenuEntry::Separator,
                MenuEntry::Item(Command::Quit, "Quit Relay"),
            ]
        );
    }

    #[test]
    fn menu_never_starts_or_ends_with_a_separator_or_doubles_one() {
        for running in [false, true] {
            let menu = menu_model(running);
            assert_ne!(menu.first(), Some(&MenuEntry::Separator));
            assert_ne!(menu.last(), Some(&MenuEntry::Separator));
            assert!(
                menu.windows(2)
                    .all(|pair| pair != [MenuEntry::Separator, MenuEntry::Separator])
            );
        }
    }

    #[test]
    fn background_help_names_the_quit_shortcut() {
        assert!(BACKGROUND_HELP.contains("Q"));
    }
}
