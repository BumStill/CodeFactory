// SPDX-License-Identifier: Apache-2.0
use super::*;
const NOW: i64 = 500_000;
fn reading(five_hour: Window, weekly_percent: u8) -> Reading {
    Reading {
        observed_at_ms: NOW - 300_000,
        five_hour,
        weekly_percent,
    }
}
fn check(fixed: bool, tried: bool, snapshot: Option<Reading>, weekly: u8) -> Result<(), Block> {
    admit(fixed, tried, snapshot, NOW, 62, weekly, 2, 300_000)
}
#[test]
fn only_first_attempt_on_fixed_login_route() {
    assert!(is_pinned(&format!("{SESSION_PREFIX}fixture")));
    assert!(!is_pinned("ordinary-session"));
    assert_eq!(
        check(false, false, None, 80),
        Err(Block::NotFixedSubscription)
    );
    assert_eq!(check(true, true, None, 80), Err(Block::PriorAttempt));
    assert_eq!(
        check(true, false, Some(reading(Window::Metered(12), 71)), 80),
        Ok(())
    );
}
#[test]
fn rejects_unknown_or_stale_windows() {
    for snapshot in [
        None,
        Some(Reading {
            observed_at_ms: NOW - 300_001,
            ..reading(Window::Metered(12), 71)
        }),
        Some(Reading {
            observed_at_ms: NOW + 1,
            ..reading(Window::Metered(12), 71)
        }),
        Some(reading(Window::Unknown, 71)),
        Some(reading(Window::Metered(12), 101)),
    ] {
        assert_eq!(
            check(true, false, snapshot, 80),
            Err(Block::ReadingUnavailable)
        );
    }
}
#[test]
fn preserves_caps_and_uses_conservative_headroom() {
    for (five, used, cap, expected) in [
        (59, 77, 95, Ok(())),
        (60, 77, 95, Err(Block::FiveHourHeadroom)),
        (59, 78, 95, Err(Block::WeeklyHeadroom)),
        (59, 73, 75, Err(Block::WeeklyHeadroom)),
    ] {
        assert_eq!(
            check(true, false, Some(reading(Window::Metered(five), used)), cap),
            expected
        );
    }
    assert_eq!(
        check(true, false, Some(reading(Window::NotMetered, 50)), 80),
        Ok(())
    );
}
