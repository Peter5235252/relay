//! Rate limiting for view updates while a response streams in.
//!
//! A model can emit hundreds of small deltas per second. Rendering after each
//! one wastes CPU, so the first update after a quiet period renders at once and
//! the rest are folded into one render per interval.

use std::time::{Duration, Instant};

/// Roughly 60 renders per second.
pub(crate) const STREAM_RENDER_INTERVAL: Duration = Duration::from_millis(16);

/// What to do with a request to render.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Decision {
    /// Render now, then call [`Coalescer::flushed`].
    FlushNow,
    /// Render after this delay, via a timer; further requests are folded in.
    FlushAfter(Duration),
    /// A timer is already pending; nothing to do.
    Pending,
}

#[derive(Debug)]
pub(crate) struct Coalescer {
    interval: Duration,
    last_flush: Option<Instant>,
    timer_pending: bool,
}

impl Coalescer {
    pub(crate) const fn new(interval: Duration) -> Self {
        Self {
            interval,
            last_flush: None,
            timer_pending: false,
        }
    }

    /// Something changed and wants rendering.
    pub(crate) fn request(&mut self, now: Instant) -> Decision {
        if self.timer_pending {
            return Decision::Pending;
        }
        match self.last_flush {
            Some(last) if now.saturating_duration_since(last) < self.interval => {
                self.timer_pending = true;
                Decision::FlushAfter(self.interval - now.saturating_duration_since(last))
            }
            _ => Decision::FlushNow,
        }
    }

    /// A render happened (immediate or from the timer).
    pub(crate) fn flushed(&mut self, now: Instant) {
        self.last_flush = Some(now);
        self.timer_pending = false;
    }

    /// Forget pending work, e.g. when the stream ends and a final render is
    /// done unconditionally.
    pub(crate) fn reset(&mut self) {
        self.last_flush = None;
        self.timer_pending = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STEP: Duration = Duration::from_millis(16);

    #[test]
    fn the_first_request_flushes_immediately() {
        let mut c = Coalescer::new(STEP);
        assert_eq!(c.request(Instant::now()), Decision::FlushNow);
    }

    #[test]
    fn a_burst_folds_into_one_delayed_flush() {
        let mut c = Coalescer::new(STEP);
        let t0 = Instant::now();
        assert_eq!(c.request(t0), Decision::FlushNow);
        c.flushed(t0);
        let t1 = t0 + Duration::from_millis(4);
        assert_eq!(
            c.request(t1),
            Decision::FlushAfter(Duration::from_millis(12))
        );
        assert_eq!(c.request(t1 + Duration::from_millis(1)), Decision::Pending);
        assert_eq!(c.request(t1 + Duration::from_millis(2)), Decision::Pending);
        c.flushed(t0 + STEP);
        assert_eq!(c.request(t0 + STEP * 3), Decision::FlushNow);
    }

    #[test]
    fn reset_makes_the_next_request_immediate() {
        let mut c = Coalescer::new(STEP);
        let t0 = Instant::now();
        c.flushed(t0);
        assert!(matches!(c.request(t0), Decision::FlushAfter(_)));
        c.reset();
        assert_eq!(c.request(t0), Decision::FlushNow);
    }
}
