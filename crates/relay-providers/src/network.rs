//! Passive connectivity state.
//!
//! Relay never pings anything to learn whether the machine is online. Instead
//! a cloud request that fails at the connection level marks the app offline,
//! and the next response of any kind (even an HTTP error) clears the mark.
//! The flag is advisory only: it never blocks sending.

use std::error::Error as _;
use std::io::ErrorKind;
use std::sync::atomic::{AtomicBool, Ordering};

static OFFLINE: AtomicBool = AtomicBool::new(false);

/// Whether the last cloud request failed to reach the network.
pub fn is_offline() -> bool {
    OFFLINE.load(Ordering::Relaxed)
}

/// Record that a cloud request could not reach the network.
pub fn mark_offline() {
    OFFLINE.store(true, Ordering::Relaxed);
}

/// Record that a cloud request got a response from the network.
pub fn mark_online() {
    OFFLINE.store(false, Ordering::Relaxed);
}

/// Whether an I/O error kind means "no route to the network" rather than a
/// problem with one particular server.
pub(crate) fn io_kind_is_connection_level(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::ConnectionRefused
            | ErrorKind::NetworkUnreachable
            | ErrorKind::HostUnreachable
            | ErrorKind::NetworkDown
            | ErrorKind::NotConnected
            | ErrorKind::AddrNotAvailable
            | ErrorKind::TimedOut
    )
}

/// Whether a failed request never got as far as an HTTP exchange: DNS failure,
/// connection refused or timed out, or no route. HTTP statuses, decode errors
/// and slow responses on an established connection are not connection-level.
pub(crate) fn is_connection_error(error: &reqwest::Error) -> bool {
    if error.is_connect() {
        return true;
    }
    if error.is_status() || error.is_decode() || error.is_body() || error.is_builder() {
        return false;
    }
    let mut source = error.source();
    while let Some(cause) = source {
        if let Some(io) = cause.downcast_ref::<std::io::Error>()
            && io_kind_is_connection_level(io.kind())
        {
            return true;
        }
        source = cause.source();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_level_io_kinds_are_connection_errors() {
        for kind in [
            ErrorKind::ConnectionRefused,
            ErrorKind::NetworkUnreachable,
            ErrorKind::HostUnreachable,
            ErrorKind::TimedOut,
            ErrorKind::NotConnected,
        ] {
            assert!(io_kind_is_connection_level(kind), "{kind:?}");
        }
    }

    #[test]
    fn other_io_kinds_are_not_connection_errors() {
        for kind in [
            ErrorKind::PermissionDenied,
            ErrorKind::InvalidData,
            ErrorKind::UnexpectedEof,
            ErrorKind::BrokenPipe,
        ] {
            assert!(!io_kind_is_connection_level(kind), "{kind:?}");
        }
    }

    #[tokio::test]
    async fn refused_connection_is_a_connection_error() {
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let error = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}/"))
            .send()
            .await
            .unwrap_err();
        assert!(is_connection_error(&error));
    }

    #[tokio::test]
    async fn http_status_failure_is_not_a_connection_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(wiremock::ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let error = reqwest::Client::new()
            .get(server.uri())
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap_err();
        assert!(!is_connection_error(&error));
    }
}
