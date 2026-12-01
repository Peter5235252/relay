//! When background housekeeping runs, so an idle Relay does not wake up.

use std::time::Duration;

/// How long after launch the memory summarizer first looks for work.
pub(crate) const SUMMARIZER_FIRST_RUN_DELAY: Duration = Duration::from_secs(120);
/// How long the summarizer sleeps after a pass with an endpoint configured.
pub(crate) const SUMMARIZER_INTERVAL: Duration = Duration::from_secs(3600);

/// What the memory summarizer does next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SummarizerStep {
    /// Summarize if due, then sleep for [`SUMMARIZER_INTERVAL`].
    RunThenSleep,
    /// Nothing can summarize yet: sleep until settings (or the bundled
    /// server) change instead of waking on a timer.
    WaitForChange,
}

pub(crate) fn summarizer_step(endpoint_configured: bool) -> SummarizerStep {
    if endpoint_configured {
        SummarizerStep::RunThenSleep
    } else {
        SummarizerStep::WaitForChange
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_configured_endpoint_runs_then_sleeps_an_hour() {
        assert_eq!(summarizer_step(true), SummarizerStep::RunThenSleep);
        assert_eq!(SUMMARIZER_INTERVAL, Duration::from_secs(3600));
    }

    #[test]
    fn no_endpoint_waits_for_a_change_instead_of_polling() {
        assert_eq!(summarizer_step(false), SummarizerStep::WaitForChange);
    }

    #[test]
    fn the_first_run_is_not_at_startup() {
        assert!(SUMMARIZER_FIRST_RUN_DELAY >= Duration::from_secs(60));
    }
}
