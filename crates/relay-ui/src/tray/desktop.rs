//! macOS and Windows tray, built on `tray-icon`.
//!
//! The tray is created on the main thread inside GPUI's run loop. On Windows
//! GPUI pumps a standard `GetMessage` loop, which also dispatches the messages
//! of tray-icon's hidden window; on macOS the status item lives in AppKit.
//! Click and menu callbacks only push into the lifecycle channel.

use std::sync::{Arc, Mutex};

use gpui_kit::App;
use smol::channel::Sender;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

use super::{Command, MenuEntry, TrayHandle, icons, menu_model};
use crate::bundled::{self, BundledState};
use crate::lifecycle::Event;

pub(crate) struct Handle {
    tray: TrayIcon,
}

impl Handle {
    /// Menus are static here, so rebuild when the server state changes.
    pub(crate) fn refresh_menu(&self, server_running: bool) {
        match build_menu(server_running) {
            Ok(menu) => self.tray.set_menu(Some(Box::new(menu))),
            Err(error) => tracing::warn!(%error, "could not refresh the tray menu"),
        }
    }

    pub(crate) fn shutdown(self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()>>> {
        // Dropping the tray icon removes it from the menu bar / notification area.
        drop(self);
        Box::pin(std::future::ready(()))
    }
}

fn build_menu(server_running: bool) -> Result<Menu, String> {
    let menu = Menu::new();
    for entry in menu_model(server_running) {
        match entry {
            MenuEntry::Item(command, label) => menu
                .append(&MenuItem::with_id(command.id(), label, true, None))
                .map_err(|error| error.to_string())?,
            MenuEntry::Separator => menu
                .append(&PredefinedMenuItem::separator())
                .map_err(|error| error.to_string())?,
        }
    }
    Ok(menu)
}

/// The macOS menu bar wants a monochrome template image drawn at 22 points.
#[cfg(target_os = "macos")]
fn icon() -> Result<Icon, String> {
    let rgba = icons::decode_png(icons::MACOS_TEMPLATE_2X)?;
    Icon::from_rgba_with_scale(rgba.pixels, rgba.width, rgba.height, 2.0)
        .map_err(|error| error.to_string())
}

/// The icon embedded in the executable (`build.rs` compiles `relay.ico` in as
/// resource 1), with the 32 px PNG as a fallback.
#[cfg(windows)]
fn icon() -> Result<Icon, String> {
    if let Ok(icon) = Icon::from_resource(1, None) {
        return Ok(icon);
    }
    let rgba = icons::decode_png(icons::WINDOWS_PNG)?;
    Icon::from_rgba(rgba.pixels, rgba.width, rgba.height).map_err(|error| error.to_string())
}

fn create(events: &Sender<Event>, server_running: bool) -> Result<TrayIcon, String> {
    let menu = build_menu(server_running)?;
    let builder = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip(super::TITLE);
    // macOS: the icon is a template image (the menu bar tints it), and a left
    // click opens the menu, so that is the only gesture there.
    #[cfg(target_os = "macos")]
    let builder = builder.with_icon_templated(icon()?);
    // Windows: left click shows the window, right click opens the menu.
    #[cfg(windows)]
    let builder = builder.with_icon(icon()?).with_menu_on_left_click(false);
    let tray = builder.build().map_err(|error| error.to_string())?;

    #[cfg(windows)]
    {
        use tray_icon::{MouseButton, MouseButtonState, TrayIconEvent};
        let tx = events.clone();
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let _ = tx.try_send(Event::Show);
            }
        }));
    }

    let tx = events.clone();
    let _ = MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
        if let Some(command) = Command::from_id(&event.id.0) {
            let _ = tx.try_send(Event::Command(command));
        }
    })));
    Ok(tray)
}

pub(crate) fn start(events: &Sender<Event>, bundled: &Arc<Mutex<BundledState>>, cx: &mut App) {
    let running = bundled::spawned_server(bundled).is_some();
    match create(events, running) {
        Ok(tray) => crate::lifecycle::tray_started(
            Some(TrayHandle {
                inner: Handle { tray },
            }),
            cx,
        ),
        Err(error) => {
            tracing::warn!(%error, "could not create the tray icon; closing the window quits");
            crate::lifecycle::tray_started(None, cx);
        }
    }
}
