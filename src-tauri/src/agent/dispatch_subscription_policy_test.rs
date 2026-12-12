// SPDX-License-Identifier: Apache-2.0
use super::*;

#[test]
fn only_subscription_dispatch_sessions_are_pinned() {
    assert!(is_pinned(&format!("{SESSION_PREFIX}fixture")));
    assert!(!is_pinned("ordinary-session"));
    assert!(!is_pinned(&format!("other-{SESSION_PREFIX}fixture")));
}
