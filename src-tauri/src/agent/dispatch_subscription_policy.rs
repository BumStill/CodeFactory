// SPDX-License-Identifier: Apache-2.0
//! Session identity for fixed ChatGPT login dispatch. Scheduling reserves are external.

pub(crate) const NO_REPLAY: &str = "CF-DOT-027: no replay: ";
pub(crate) const SESSION_PREFIX: &str = "subscription-dispatch:";

pub(crate) fn is_pinned(session_id: &str) -> bool {
    session_id.starts_with(SESSION_PREFIX)
}

#[cfg(test)]
#[path = "dispatch_subscription_policy_test.rs"]
mod tests;
