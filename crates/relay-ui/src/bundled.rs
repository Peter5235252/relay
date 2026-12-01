//! Shared headless implementation; see the `relay-engine` crate.

pub use relay_engine::bundled::*;

/// How often the UI re-reads the bundled status while a prepare/download/start
/// task is running. Nothing polls when no such task is running.
pub(crate) const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// Keep polling the bundled status only while the task that changes it is
/// still running; once it finishes (ready, failed, or nothing to do) the status
/// is final until the user triggers another prepare.
pub(crate) fn should_keep_polling(task_finished: bool) -> bool {
    !task_finished
}

/// The parts of a status the UI shows; a change means a redraw is due.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StatusSnapshot {
    ready: bool,
    message: String,
    error: Option<String>,
    progress: Option<u32>,
}

impl StatusSnapshot {
    pub(crate) fn of(status: &BundledStatus) -> Self {
        Self {
            ready: status.ready,
            message: status.message.clone(),
            error: status.error.clone(),
            progress: status.progress,
        }
    }
}

/// Where a chat for a bundled variant may be sent.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SendRoute {
    /// The server confirmed for this variant, at this endpoint.
    Ready { endpoint: String },
    /// No server is confirmed for this variant; show `notice` instead of
    /// sending.
    NotReady { notice: String },
}

/// Decide whether a chat for `variant` may go to the bundled server described
/// by `status`. The endpoint in `status` belongs to `status.active_variant`
/// only, so a chat for any other variant is never routed to it.
pub(crate) fn route_send(status: &BundledStatus, variant: BundledVariant) -> SendRoute {
    let endpoint = status
        .endpoint
        .as_deref()
        .map(str::trim)
        .filter(|endpoint| !endpoint.is_empty());
    if let Some(endpoint) = endpoint
        && status.ready
        && status.active_variant.as_deref() == Some(variant.id())
    {
        return SendRoute::Ready {
            endpoint: endpoint.to_owned(),
        };
    }
    let notice = match &status.error {
        Some(error) => format!("Bundled model unavailable: {error}"),
        None if status.message.is_empty() => {
            "Bundled model is preparing: downloading/starting…".to_owned()
        }
        None => format!("Bundled model is preparing: {}", status.message),
    };
    SendRoute::NotReady { notice }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready_for(variant: BundledVariant) -> BundledStatus {
        BundledStatus {
            ready: true,
            endpoint: Some("http://127.0.0.1:11435/v1".into()),
            active_variant: Some(variant.id().to_owned()),
            ..BundledStatus::default()
        }
    }

    #[test]
    fn polling_stops_when_the_prepare_task_finishes() {
        assert!(should_keep_polling(false));
        assert!(!should_keep_polling(true));
    }

    #[test]
    fn snapshots_differ_when_shown_status_changes() {
        let mut status = BundledStatus::default();
        let before = StatusSnapshot::of(&status);
        assert_eq!(before, StatusSnapshot::of(&status));
        status.progress = Some(40);
        assert_ne!(before, StatusSnapshot::of(&status));
    }

    #[test]
    fn a_chat_goes_to_the_endpoint_of_its_own_variant() {
        for variant in BundledVariant::all() {
            assert_eq!(
                route_send(&ready_for(variant), variant),
                SendRoute::Ready {
                    endpoint: "http://127.0.0.1:11435/v1".into()
                }
            );
        }
    }

    #[test]
    fn a_chat_is_never_routed_to_another_variants_endpoint() {
        let standard_ready = ready_for(BundledVariant::Standard);
        assert!(matches!(
            route_send(&standard_ready, BundledVariant::Uncensored),
            SendRoute::NotReady { .. }
        ));
        let uncensored_ready = ready_for(BundledVariant::Uncensored);
        assert!(matches!(
            route_send(&uncensored_ready, BundledVariant::Standard),
            SendRoute::NotReady { .. }
        ));
    }

    #[test]
    fn a_missing_endpoint_or_unready_server_is_not_routable() {
        let mut status = ready_for(BundledVariant::Standard);
        status.endpoint = None;
        assert!(matches!(
            route_send(&status, BundledVariant::Standard),
            SendRoute::NotReady { .. }
        ));
        let mut status = ready_for(BundledVariant::Standard);
        status.ready = false;
        assert!(matches!(
            route_send(&status, BundledVariant::Standard),
            SendRoute::NotReady { .. }
        ));
    }

    #[test]
    fn not_ready_notices_prefer_the_error() {
        let mut status = BundledStatus {
            error: Some("port busy".into()),
            ..BundledStatus::default()
        };
        assert_eq!(
            route_send(&status, BundledVariant::Standard),
            SendRoute::NotReady {
                notice: "Bundled model unavailable: port busy".into()
            }
        );
        status.error = None;
        status.message = "Downloading".into();
        assert_eq!(
            route_send(&status, BundledVariant::Standard),
            SendRoute::NotReady {
                notice: "Bundled model is preparing: Downloading".into()
            }
        );
    }
}
