//! Linux tray: a StatusNotifierItem served by `ksni` over D-Bus.
//!
//! `ksni` registers with the desktop's StatusNotifierWatcher when it starts.
//! That fails when the desktop has no watcher or no host (GNOME without the
//! AppIndicator extension), which is exactly the "no tray available" signal
//! the close behavior needs.

use std::sync::{Arc, Mutex};

use gpui_kit::App;
use ksni::menu::StandardItem;
use ksni::{MenuItem, TrayMethods as _};
use smol::channel::Sender;

use super::{MenuEntry, icons, menu_model};
use crate::bundled::{self, BundledState};
use crate::lifecycle::Event;

pub(crate) struct Handle {
    handle: ksni::Handle<RelayTray>,
}

impl Handle {
    /// Nothing to do: the host asks us right before it shows the menu (see
    /// `menu_about_to_show`), which reads the live server state.
    pub(crate) fn refresh_menu(&self, _server_running: bool) {}

    pub(crate) fn shutdown(self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()>>> {
        let awaiter = self.handle.shutdown();
        Box::pin(awaiter)
    }
}

struct RelayTray {
    events: Sender<Event>,
    bundled: Arc<Mutex<BundledState>>,
    server_running: bool,
    pixmaps: Vec<ksni::Icon>,
}

impl RelayTray {
    fn send(&self, event: Event) {
        let _ = self.events.try_send(event);
    }
}

impl ksni::Tray for RelayTray {
    fn id(&self) -> String {
        "io.github.csemanpeter.Relay".to_owned()
    }

    fn title(&self) -> String {
        super::TITLE.to_owned()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        self.pixmaps.clone()
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.send(Event::Show);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        menu_model(self.server_running)
            .into_iter()
            .map(|entry| match entry {
                MenuEntry::Separator => MenuItem::Separator,
                MenuEntry::Item(command, label) => StandardItem {
                    label: label.to_owned(),
                    activate: Box::new(move |tray: &mut RelayTray| {
                        tray.send(Event::Command(command));
                    }),
                    ..Default::default()
                }
                .into(),
            })
            .collect()
    }

    fn menu_about_to_show(&mut self) {
        self.server_running = bundled::spawned_server(&self.bundled).is_some();
    }

    fn watcher_offline(&self, _reason: ksni::OfflineReason) -> bool {
        // Keep the service: the watcher may come back (shell restart). Until
        // then the window must not be hidden with no way back.
        self.send(Event::TrayAvailability(false));
        true
    }

    fn watcher_online(&self) {
        self.send(Event::TrayAvailability(true));
    }
}

fn pixmaps() -> Vec<ksni::Icon> {
    icons::LINUX_PNGS
        .iter()
        .filter_map(|bytes| match icons::decode_png(bytes) {
            Ok(rgba) => Some(ksni::Icon {
                width: rgba.width as i32,
                height: rgba.height as i32,
                data: icons::rgba_to_argb(rgba.pixels),
            }),
            Err(error) => {
                tracing::warn!(%error, "tray icon could not be decoded");
                None
            }
        })
        .collect()
}

/// Register with the StatusNotifierWatcher. The answer arrives asynchronously:
/// until then Relay behaves as if it had no tray.
pub(crate) fn start(events: &Sender<Event>, bundled: &Arc<Mutex<BundledState>>, cx: &mut App) {
    let tray = RelayTray {
        events: events.clone(),
        bundled: bundled.clone(),
        server_running: bundled::spawned_server(bundled).is_some(),
        pixmaps: pixmaps(),
    };
    cx.spawn(async move |cx| match tray.spawn().await {
        Ok(handle) => {
            cx.update(|cx| {
                crate::lifecycle::tray_started(
                    Some(super::TrayHandle {
                        inner: Handle { handle },
                    }),
                    cx,
                );
            });
        }
        Err(error) => {
            tracing::info!(%error, "no system tray available; closing the window quits");
            cx.update(|cx| crate::lifecycle::tray_started(None, cx));
        }
    })
    .detach();
}
