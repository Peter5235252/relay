//! The offline flag lives in its own test binary so no other test touches it.

use relay_providers::network::{is_offline, mark_offline, mark_online};

#[test]
fn flag_follows_failures_and_successes() {
    assert!(!is_offline());
    mark_offline();
    assert!(is_offline());
    mark_online();
    assert!(!is_offline());
}
