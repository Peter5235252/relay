//! Opt-in startup timing. Set `RELAY_STARTUP_TRACE=1` to print, to stderr, the
//! milliseconds elapsed since `main` began at each major boot step. Nothing is
//! measured or printed otherwise: [`mark`] is one relaxed atomic load.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

static ENABLED: AtomicBool = AtomicBool::new(false);
static START: OnceLock<Instant> = OnceLock::new();

/// Whether `value` (the variable's contents) turns tracing on.
fn is_enabled(value: Option<&str>) -> bool {
    value.is_some_and(|value| value.trim() == "1")
}

/// Read the environment and start the clock. Call first thing in `main`.
pub(crate) fn init() {
    let value = std::env::var("RELAY_STARTUP_TRACE").ok();
    if is_enabled(value.as_deref()) {
        let _ = START.set(Instant::now());
        ENABLED.store(true, Ordering::Relaxed);
        mark("process started (main entered)");
    }
}

pub(crate) fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Print one step with the time since [`init`].
pub(crate) fn mark(step: &str) {
    if !enabled() {
        return;
    }
    if let Some(start) = START.get() {
        let ms = start.elapsed().as_secs_f64() * 1000.0;
        eprintln!("[relay startup] {ms:8.1} ms  {step}");
    }
}

#[cfg(test)]
mod tests {
    use super::is_enabled;

    #[test]
    fn only_one_turns_tracing_on() {
        assert!(is_enabled(Some("1")));
        assert!(is_enabled(Some(" 1 ")));
        assert!(!is_enabled(Some("0")));
        assert!(!is_enabled(Some("true")));
        assert!(!is_enabled(None));
    }
}
