//! Relay desktop application.

// Release builds are windowed apps on Windows: no console window appears when
// the user launches Relay from Explorer or the Start Menu.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod autostart;
mod brand;
mod bundled;
mod chat;
mod close;
mod coalesce;
mod diff;
mod fonts;
mod image_cache;
mod keys;
mod launch;
mod lifecycle;
mod markdown;
mod mcp;
mod models;
mod notify;
mod run_view;
mod schedule;
mod search;
mod settings;
mod sidebar;
mod single_instance;
mod startup;
mod streaming;
mod terminal;
mod theme;
mod tokens;
mod tray;
mod vault;
mod welcome;
mod workspace_folder;

use std::process::ExitCode;

use gpui_kit::AppContext as _;
use relay_store::Store;

use crate::app::RelayApp;

const HELP: &str = "\
Relay — one conversation, every frontier model.

Usage: relay [OPTIONS]

Options:
  --version      Print the version and exit
  --daemon       Serve the shared engine over local IPC (no window)
  --background   Alias for --daemon
  --hidden       Start in the system tray without showing the window (used by
                 \"Start Relay at login\"; the window opens anyway when there
                 is no tray). A second launch with --hidden leaves a running
                 Relay alone.
  -h, --help     Print this help and exit

Environment:
  RELAY_DATA_DIR       Override the data directory
  RELAY_DAEMON_DIR     Override the daemon runtime directory
                       (Unix default: $XDG_RUNTIME_DIR/relay)
  RELAY_MASTER_KEY     Master key for encrypted storage (64 hex characters;
                       headless fallback when no OS keyring is available)
  GEMINI_API_KEY       Fallback for the Gemini key
  ANTHROPIC_API_KEY    Fallback for the Anthropic key
  OPENAI_API_KEY       Fallback for the OpenAI key
  RELAY_LOCAL_API_KEY  Optional bearer token for a local endpoint
  RUST_LOG             Log filter (default: relay_ui=info,warn)
";

/// Keep newly created databases, journals, and model downloads private.
#[cfg(unix)]
fn restrict_umask() {
    rustix::process::umask(rustix::fs::Mode::from_bits_truncate(0o077));
}

#[cfg(not(unix))]
fn restrict_umask() {}

/// What the boot thread hands to the UI.
struct Booted {
    store: Store,
    settings: relay_core::AppSettings,
    /// The conversation to reopen, looked up while the platform starts so the
    /// window's first build does not touch the database.
    latest: Option<relay_store::LatestConversation>,
}

/// Unlock the vault, open the database, and load the settings.
fn boot() -> Result<Booted, String> {
    let vault = vault::Vault::init()
        .map_err(|error| format!("Relay could not unlock its encryption key: {error}"))?;
    startup::mark("keyring/vault ready");
    let database_key = vault
        .database_key()
        .map_err(|error| format!("Relay could not derive its database key: {error}"))?;
    let store = Store::open_default(&database_key)
        .map_err(|error| format!("Relay could not open its database: {error}"))?;
    startup::mark("store opened");
    let settings = store.load_settings().unwrap_or_default();
    startup::mark("settings loaded");
    let latest = store.latest_conversation_head().ok().flatten();
    startup::mark("latest conversation looked up");
    Ok(Booted {
        store,
        settings,
        latest,
    })
}

fn main() -> ExitCode {
    startup::init();
    let flags = match launch::parse(std::env::args().skip(1)) {
        Ok(launch::Parsed::Version) => {
            println!("relay {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Ok(launch::Parsed::Help) => {
            print!("{HELP}");
            return ExitCode::SUCCESS;
        }
        Ok(launch::Parsed::Run(flags)) => flags,
        Err(other) => {
            eprintln!("Unknown option: {other}\n\n{HELP}");
            return ExitCode::from(2);
        }
    };

    startup::mark("arguments parsed");
    restrict_umask();

    // A second launch only asks the running window app to show itself. The
    // headless daemon is a different kind of process and is never folded in.
    let daemon = flags.daemon;
    let instance = if daemon {
        None
    } else {
        match single_instance::claim(single_instance::Intent::from_flags(flags)) {
            single_instance::Claim::Handed => {
                startup::mark("single-instance check: handed over to the running Relay");
                return ExitCode::SUCCESS;
            }
            single_instance::Claim::Primary(primary) => Some(primary),
            single_instance::Claim::Unavailable => None,
        }
    };
    startup::mark("single-instance check done");

    // Explorer and Finder launch apps with an unrelated working directory
    // (`C:\Windows\System32`, `/`). Run from the user's home so model tools and
    // relative paths behave like the integrated terminal.
    if let Some(home) = relay_core::platform::home_dir() {
        let _ = std::env::set_current_dir(home);
    }

    // The notification backend reports an absent notification service at warn
    // level on every notification; that is routine, so the default filter
    // keeps it quiet.
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        "relay_ui=info,warn,gpui_linux::linux::system_notifications=error".into()
    });
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();
    startup::mark("logging ready");

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("relay-net")
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("Relay could not start its network runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    let handle = runtime.handle().clone();
    startup::mark("runtime built");

    // Daemon / background mode: serve the shared engine over local IPC and
    // run without a window. Native clients discover the endpoint through the
    // runtime directory written by `relay-daemon`.

    // Unlocking the keyring and opening the encrypted database is the slowest
    // part of boot. With a window it runs on its own thread while the GUI
    // platform starts up (display connection, fonts), and is joined just
    // before the window needs the settings.
    let boot_job = if daemon {
        None
    } else {
        std::thread::Builder::new()
            .name("relay-boot".into())
            .spawn(boot)
            .ok()
    };
    let booted = if daemon || boot_job.is_none() {
        match boot() {
            Ok(booted) => Some(booted),
            Err(message) => {
                eprintln!("{message}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        None
    };

    let bundled = std::sync::Arc::new(std::sync::Mutex::new(bundled::BundledState::default()));

    if daemon {
        let Some(Booted {
            store, settings, ..
        }) = booted
        else {
            return ExitCode::FAILURE;
        };
        // The daemon needs its tools from the first request, so it starts MCP
        // servers before serving (the window path starts them afterwards).
        mcp::init_global(&settings.mcp_servers);
        let result = runtime.block_on(relay_daemon::run(relay_daemon::DaemonOptions {
            store,
            settings,
            runtime: handle,
            bundled,
            runtime_dir: None,
            token: None,
        }));
        drop(runtime);
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("Relay daemon stopped with an error: {error}");
                ExitCode::FAILURE
            }
        };
    }

    startup::mark("starting the UI");
    let failed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let failed_in_run = failed.clone();
    // `application()` builds the platform: on Linux that creates the text
    // system, which scans every installed font (cosmic-text `FontSystem::new`).
    let application = gpui_kit::application();
    startup::mark("platform created (system fonts scanned)");
    let application = application.with_assets(gpui_kit::assets::AllAssets);
    // macOS: a click on the Dock icon with no window brings Relay back.
    application.on_reopen(|cx| {
        lifecycle::show_window(cx);
    });
    startup::mark("assets registered");
    // `run` connects to the display server (Wayland/X11 handshake) before it
    // calls the closure below.
    let start_hidden = flags.hidden;
    application.run(move |cx| {
        startup::mark("UI framework running");
        // Notifications are attributed to this identity (the Windows toast
        // registration, the Linux notification's application name).
        cx.set_app_identity("io.github.csemanpeter.Relay", "Relay");
        let booted = match (booted, boot_job) {
            (Some(booted), _) => Ok(booted),
            (None, Some(job)) => job
                .join()
                .unwrap_or_else(|_| Err("Relay's startup thread stopped unexpectedly".into())),
            (None, None) => Err("Relay could not start".into()),
        };
        let Booted {
            store,
            settings,
            latest,
        } = match booted {
            Ok(booted) => booted,
            Err(message) => {
                eprintln!("{message}");
                failed_in_run.store(true, std::sync::atomic::Ordering::Relaxed);
                cx.quit();
                return;
            }
        };
        startup::mark("settings ready for the window");
        // The first call that measures text joins the background font scan, so
        // this step shows the scan's remaining time, not component setup.
        gpui_kit::init(cx);
        startup::mark("components initialized");
        fonts::register_for(cx, &settings);
        startup::mark("bundled fonts registered");
        theme::install_typography(cx, &settings);
        theme::apply_colors(&settings, cx);
        startup::mark("theme applied");

        let mut options = lifecycle::window_options(None, cx);
        if start_hidden {
            // Honored on macOS and Windows; see `lifecycle::settle_hidden_start`.
            options.show = false;
            options.focus = false;
        }

        let store = store.clone();
        let handle = handle.clone();
        let bundled = bundled.clone();
        startup::mark("opening the window");
        if !start_hidden {
            cx.activate(true);
        }
        let settings_for_window = settings.clone();
        let mcp_servers = settings.mcp_servers.clone();
        let background_setting = settings.background_on_close;
        let notifications = settings.notify_in_background;
        // Keep the login entry in step with the setting (and pointing at this
        // executable) without touching the files on the UI thread's time.
        let start_at_login = settings.start_at_login;
        if let Err(error) = std::thread::Builder::new()
            .name("relay-autostart".into())
            .spawn(move || {
                if let Err(error) = autostart::sync(start_at_login) {
                    tracing::warn!(%error, "could not sync the login entry");
                }
            })
        {
            tracing::warn!(%error, "could not start the login entry sync");
        }
        let bundled_for_lifecycle = bundled.clone();
        match gpui_kit::open_window(options, cx, move |window, cx| {
            // The platform window and GPU renderer exist by now.
            startup::mark("platform window and renderer ready");
            theme::apply_theme(&settings_for_window, window, cx);
            let store = store.clone();
            let handle = handle.clone();
            let bundled = bundled.clone();
            let settings = settings_for_window.clone();
            cx.new(|cx| RelayApp::new(store, handle, settings, bundled, latest, window, cx))
        }) {
            Ok((window, app)) => {
                startup::mark("window created");
                if !start_hidden {
                    let _ = window.update(cx, |_, window, _| window.activate_window());
                }
                // Background mode: keep the app entity alive across window
                // closes, start the tray, and let a second launch reach us.
                let events = smol::channel::unbounded();
                if let Some(instance) = instance {
                    let sender = events.0.clone();
                    instance.serve(move || {
                        let _ = sender.try_send(lifecycle::Event::Show);
                    });
                }
                startup::mark("single-instance listener started");
                lifecycle::install(
                    app,
                    bundled_for_lifecycle,
                    lifecycle::InstallOptions {
                        background_setting,
                        notifications,
                        start_hidden,
                    },
                    events,
                    cx,
                );
                startup::mark("background mode installed");
                // MCP servers start in the background once the window is
                // up; turns see their tools as each one becomes ready.
                mcp::init_global_background(&mcp_servers);
            }
            Err(error) => {
                eprintln!("Relay could not open its window: {error}");
            }
        }
    });

    drop(runtime);
    if failed.load(std::sync::atomic::Ordering::Relaxed) {
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
