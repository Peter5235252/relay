//! One Relay window app per data directory.
//!
//! The first instance takes an exclusive lock and listens on a local endpoint.
//! A later launch finds the lock held, sends `show` to the endpoint, and exits,
//! so the running instance (possibly hidden in the tray) brings its window up.
//!
//! Everything is keyed by the data directory, so test instances started with a
//! different `RELAY_DATA_DIR` never collide with the user's real one.
//!
//! - Unix: an `flock` on `ui-<key>.lock` and a Unix socket `ui-<key>.sock` in
//!   the daemon's runtime directory (`$XDG_RUNTIME_DIR/relay` where set). The
//!   lock dies with the process, so a socket file left by a crash is stale by
//!   definition and is replaced.
//! - Windows: an exclusively opened `ui-<key>.lock` (released when the process
//!   ends, even after a crash) and a `127.0.0.1` listener whose port and a
//!   random token are written to `ui-<key>.endpoint`; a message without the
//!   token is ignored.

use std::io::{self, BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The result of looking for a running instance.
pub(crate) enum Claim {
    /// Nobody else runs; this process owns the endpoint.
    Primary(Primary),
    /// Another instance was asked to show its window; this process should exit.
    Handed,
    /// The check could not be made (no usable directory, an unreachable owner).
    /// Start normally.
    Unavailable,
}

/// How long a second launch waits for the first to finish setting up.
const CONNECT_ATTEMPTS: u32 = 10;
const CONNECT_PAUSE: Duration = Duration::from_millis(50);
const IO_TIMEOUT: Duration = Duration::from_millis(500);

/// A stable, filesystem-safe key for a data directory.
pub(crate) fn key_for(data_dir: &Path) -> String {
    let canonical = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
    let digest = ring::digest::digest(
        &ring::digest::SHA256,
        canonical.to_string_lossy().as_bytes(),
    );
    hex::encode(&digest.as_ref()[..8])
}

/// Where this instance's lock and socket live.
pub(crate) fn lock_path(dir: &Path, key: &str) -> PathBuf {
    dir.join(format!("ui-{key}.lock"))
}

#[cfg(unix)]
pub(crate) fn socket_path(dir: &Path, key: &str) -> PathBuf {
    dir.join(format!("ui-{key}.sock"))
}

#[cfg(windows)]
fn endpoint_path(dir: &Path, key: &str) -> PathBuf {
    dir.join(format!("ui-{key}.endpoint"))
}

/// What a launch that finds a running instance does about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Intent {
    /// A normal launch: ask the running instance to show its window.
    Show,
    /// A `--hidden` launch: leave the running instance alone.
    Silent,
}

impl Intent {
    pub(crate) fn from_flags(flags: crate::launch::Flags) -> Self {
        if crate::launch::second_launch_shows_window(flags) {
            Self::Show
        } else {
            Self::Silent
        }
    }
}

/// Look for a running instance for the current data directory.
pub(crate) fn claim(intent: Intent) -> Claim {
    let (dir, data_dir) = match (
        relay_daemon::default_runtime_dir(),
        relay_store::default_data_dir(),
    ) {
        (Ok(dir), Ok(data_dir)) => (dir, data_dir),
        _ => return Claim::Unavailable,
    };
    match claim_in(&dir, &key_for(&data_dir), intent) {
        Ok(claim) => claim,
        Err(error) => {
            tracing::warn!(%error, "single-instance check unavailable");
            Claim::Unavailable
        }
    }
}

/// Owner of the endpoint. Serving it keeps the lock for the process lifetime.
pub(crate) struct Primary {
    _lock: std::fs::File,
    listener: Listener,
}

impl Primary {
    /// Call `on_show` for every valid `show` message, on a background thread.
    /// Blocks in `accept`, so it costs nothing while idle.
    pub(crate) fn serve(self, on_show: impl Fn() + Send + 'static) {
        let Primary { _lock, listener } = self;
        let spawned = std::thread::Builder::new()
            .name("relay-single-instance".into())
            .spawn(move || {
                let _lock = _lock;
                listener.run(&on_show);
            });
        if let Err(error) = spawned {
            tracing::warn!(%error, "single-instance listener did not start");
        }
    }
}

/// Whether a received line is a valid request to show the window.
fn is_show_request(line: &str, token: Option<&str>) -> bool {
    let mut parts = line.split_whitespace();
    if parts.next() != Some("show") {
        return false;
    }
    match token {
        None => true,
        Some(token) => parts.next() == Some(token),
    }
}

fn read_request(stream: impl io::Read) -> Option<String> {
    let mut line = String::new();
    // A request is one short line; never read more than that.
    BufReader::new(stream.take(256)).read_line(&mut line).ok()?;
    Some(line)
}

#[cfg(unix)]
mod imp {
    use super::*;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    use std::os::unix::net::{UnixListener, UnixStream};

    pub(super) struct Listener {
        listener: UnixListener,
    }

    impl Listener {
        pub(super) fn run(self, on_show: &dyn Fn()) {
            for stream in self.listener.incoming() {
                let Ok(stream) = stream else { continue };
                let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
                if read_request(&stream).is_some_and(|line| is_show_request(&line, None)) {
                    on_show();
                }
            }
        }
    }

    /// `sun_path` holds about 104 bytes on the BSDs and macOS, 108 on Linux.
    const MAX_SOCKET_PATH: usize = 100;

    pub(crate) fn claim_in(dir: &Path, key: &str, intent: Intent) -> io::Result<Claim> {
        std::fs::create_dir_all(dir)?;
        // Best effort: the daemon uses the same directory and also makes it private.
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        let socket = socket_path(dir, key);
        if socket.as_os_str().len() > MAX_SOCKET_PATH {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("socket path is too long: {}", socket.display()),
            ));
        }
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(lock_path(dir, key))?;
        match rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {
                // We hold the lock, so no live instance owns this socket file:
                // whatever is there was left by a crash.
                match std::fs::remove_file(&socket) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
                let listener = UnixListener::bind(&socket)?;
                Ok(Claim::Primary(Primary {
                    _lock: lock,
                    listener: Listener { listener },
                }))
            }
            Err(error) if error == rustix::io::Errno::WOULDBLOCK => Ok(match intent {
                // The lock is held, so an instance runs: nothing to ask of it.
                Intent::Silent => Claim::Handed,
                Intent::Show if send_show(&socket) => Claim::Handed,
                Intent::Show => Claim::Unavailable,
            }),
            Err(error) => Err(io::Error::from(error)),
        }
    }

    /// Ask the owner to show its window, waiting briefly while it is still
    /// binding its socket.
    fn send_show(socket: &Path) -> bool {
        for attempt in 0..CONNECT_ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(CONNECT_PAUSE);
            }
            let Ok(mut stream) = UnixStream::connect(socket) else {
                continue;
            };
            let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
            if stream.write_all(b"show\n").is_ok() {
                return true;
            }
        }
        false
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
    use std::os::windows::fs::OpenOptionsExt as _;

    /// `ERROR_SHARING_VIOLATION` and `ERROR_LOCK_VIOLATION`.
    const HELD: [i32; 2] = [32, 33];

    pub(super) struct Listener {
        listener: TcpListener,
        token: String,
    }

    impl Listener {
        pub(super) fn run(self, on_show: &dyn Fn()) {
            for stream in self.listener.incoming() {
                let Ok(stream) = stream else { continue };
                let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
                if read_request(&stream)
                    .is_some_and(|line| is_show_request(&line, Some(&self.token)))
                {
                    on_show();
                }
            }
        }
    }

    pub(crate) fn claim_in(dir: &Path, key: &str, intent: Intent) -> io::Result<Claim> {
        std::fs::create_dir_all(dir)?;
        // Share mode 0 makes the open exclusive; Windows releases it when the
        // process ends, however it ends.
        match std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .share_mode(0)
            .open(lock_path(dir, key))
        {
            Ok(lock) => {
                let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
                let port = listener.local_addr()?.port();
                let mut raw = [0_u8; 16];
                getrandom::fill(&mut raw).map_err(|error| io::Error::other(error.to_string()))?;
                let token = hex::encode(raw);
                std::fs::write(endpoint_path(dir, key), format!("{port} {token}"))?;
                Ok(Claim::Primary(Primary {
                    _lock: lock,
                    listener: Listener { listener, token },
                }))
            }
            Err(error)
                if error
                    .raw_os_error()
                    .is_some_and(|code| HELD.contains(&code)) =>
            {
                Ok(match intent {
                    // The lock is held, so an instance runs: nothing to ask of it.
                    Intent::Silent => Claim::Handed,
                    Intent::Show if send_show(&endpoint_path(dir, key)) => Claim::Handed,
                    Intent::Show => Claim::Unavailable,
                })
            }
            Err(error) => Err(error),
        }
    }

    fn send_show(endpoint: &Path) -> bool {
        for attempt in 0..CONNECT_ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(CONNECT_PAUSE);
            }
            let Ok(text) = std::fs::read_to_string(endpoint) else {
                continue;
            };
            let mut parts = text.split_whitespace();
            let (Some(port), Some(token)) = (parts.next(), parts.next()) else {
                continue;
            };
            let Ok(port) = port.parse::<u16>() else {
                continue;
            };
            let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
            let Ok(mut stream) = TcpStream::connect_timeout(&address, IO_TIMEOUT) else {
                continue;
            };
            let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
            if stream
                .write_all(format!("show {token}\n").as_bytes())
                .is_ok()
            {
                return true;
            }
        }
        false
    }
}

#[cfg(not(any(unix, windows)))]
mod imp {
    use super::*;

    pub(super) struct Listener;

    impl Listener {
        pub(super) fn run(self, _on_show: &dyn Fn()) {}
    }

    pub(crate) fn claim_in(_dir: &Path, _key: &str, _intent: Intent) -> io::Result<Claim> {
        Ok(Claim::Unavailable)
    }
}

use imp::Listener;
pub(crate) use imp::claim_in;

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn the_key_follows_the_data_directory() {
        let a = key_for(Path::new("/tmp/relay-test-a"));
        let b = key_for(Path::new("/tmp/relay-test-b"));
        assert_ne!(a, b);
        assert_eq!(a, key_for(Path::new("/tmp/relay-test-a")));
        assert_eq!(a.len(), 16);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn paths_are_keyed_by_the_data_directory() {
        let dir = Path::new("/run/user/1000/relay");
        let a = key_for(Path::new("/data/a"));
        let b = key_for(Path::new("/data/b"));
        assert_ne!(lock_path(dir, &a), lock_path(dir, &b));
        #[cfg(unix)]
        assert_ne!(socket_path(dir, &a), socket_path(dir, &b));
    }

    #[test]
    fn intent_follows_the_hidden_flag() {
        use crate::launch::Flags;
        assert_eq!(Intent::from_flags(Flags::default()), Intent::Show);
        assert_eq!(
            Intent::from_flags(Flags {
                daemon: false,
                hidden: true
            }),
            Intent::Silent
        );
    }

    #[test]
    fn show_requests_are_recognized() {
        assert!(is_show_request("show\n", None));
        assert!(is_show_request("show tok\n", Some("tok")));
        assert!(!is_show_request("show\n", Some("tok")));
        assert!(!is_show_request("show wrong\n", Some("tok")));
        assert!(!is_show_request("quit\n", None));
        assert!(!is_show_request("", None));
    }

    #[cfg(unix)]
    #[allow(clippy::expect_used)]
    mod unix {
        use super::super::*;
        use std::sync::mpsc;

        fn tempdir() -> tempfile::TempDir {
            tempfile::tempdir().expect("temp dir")
        }

        fn serve_into_channel(primary: Primary) -> mpsc::Receiver<()> {
            let (tx, rx) = mpsc::channel();
            primary.serve(move || {
                let _ = tx.send(());
            });
            rx
        }

        #[test]
        fn first_claim_is_primary_and_a_second_one_hands_over() {
            let dir = tempdir();
            let Claim::Primary(primary) =
                claim_in(dir.path(), "aaaa", Intent::Show).expect("claim")
            else {
                panic!("expected to be primary");
            };
            let shown = serve_into_channel(primary);

            let second = claim_in(dir.path(), "aaaa", Intent::Show).expect("second claim");
            assert!(matches!(second, Claim::Handed));
            shown
                .recv_timeout(Duration::from_secs(5))
                .expect("the first instance is asked to show its window");
        }

        #[test]
        fn a_hidden_second_launch_exits_without_showing_the_window() {
            let dir = tempdir();
            let Claim::Primary(primary) =
                claim_in(dir.path(), "ffff", Intent::Show).expect("claim")
            else {
                panic!("expected to be primary");
            };
            let shown = serve_into_channel(primary);

            let second = claim_in(dir.path(), "ffff", Intent::Silent).expect("second claim");
            assert!(matches!(second, Claim::Handed));
            // A normal launch right after still reaches the window...
            assert!(matches!(
                claim_in(dir.path(), "ffff", Intent::Show).expect("third claim"),
                Claim::Handed
            ));
            // ...and it is the only one that did.
            shown
                .recv_timeout(Duration::from_secs(5))
                .expect("the normal launch shows the window");
            assert!(shown.recv_timeout(Duration::from_millis(200)).is_err());
        }

        #[test]
        fn different_keys_do_not_collide() {
            let dir = tempdir();
            let first = claim_in(dir.path(), "aaaa", Intent::Show).expect("claim");
            let other = claim_in(dir.path(), "bbbb", Intent::Show).expect("claim");
            assert!(matches!(first, Claim::Primary(_)));
            assert!(matches!(other, Claim::Primary(_)));
        }

        #[test]
        fn a_stale_socket_from_a_crash_is_replaced() {
            let dir = tempdir();
            let socket = socket_path(dir.path(), "cccc");
            // A crashed instance leaves its socket file behind, with no lock.
            drop(std::os::unix::net::UnixListener::bind(&socket).expect("bind"));
            assert!(socket.exists());

            let Claim::Primary(primary) =
                claim_in(dir.path(), "cccc", Intent::Show).expect("claim")
            else {
                panic!("a stale socket must not block startup");
            };
            let shown = serve_into_channel(primary);
            assert!(matches!(
                claim_in(dir.path(), "cccc", Intent::Show).expect("claim"),
                Claim::Handed
            ));
            shown
                .recv_timeout(Duration::from_secs(5))
                .expect("the new primary answers on the replaced socket");
        }

        #[test]
        fn an_unreachable_owner_does_not_block_startup() {
            let dir = tempdir();
            // Hold the lock without ever listening.
            let Claim::Primary(_held) = claim_in(dir.path(), "dddd", Intent::Show).expect("claim")
            else {
                panic!("expected to be primary");
            };
            std::fs::remove_file(socket_path(dir.path(), "dddd")).expect("remove socket");
            assert!(matches!(
                claim_in(dir.path(), "dddd", Intent::Show).expect("claim"),
                Claim::Unavailable
            ));
        }

        #[test]
        fn a_path_too_long_for_a_socket_is_unavailable() {
            let dir = tempdir();
            let long = dir.path().join("x".repeat(120));
            assert!(claim_in(&long, "eeee", Intent::Show).is_err());
        }
    }
}
