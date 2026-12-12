// SPDX-License-Identifier: Apache-2.0

pub(crate) const SESSION_PREFIX: &str = "subscription-dispatch:";

pub(crate) fn is_pinned(session_id: &str) -> bool {
    session_id.starts_with(SESSION_PREFIX)
}

#[derive(Clone, Copy)]
pub(crate) enum Window {
    Metered(u8),
    NotMetered,
    Unknown,
}

pub(crate) struct Reading {
    pub observed_at_ms: i64,
    pub five_hour: Window,
    pub weekly_percent: u8,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Block {
    NotFixedSubscription,
    PriorAttempt,
    InvalidPolicy,
    ReadingUnavailable,
    FiveHourHeadroom,
    WeeklyHeadroom,
}

pub(crate) fn admit(
    fixed_login: bool,
    prior_attempt: bool,
    reading: Option<Reading>,
    now_ms: i64,
    five_hour_cap: u8,
    weekly_cap: u8,
    margin: u8,
    max_age_ms: i64,
) -> Result<(), Block> {
    if !fixed_login {
        return Err(Block::NotFixedSubscription);
    }
    if prior_attempt {
        return Err(Block::PriorAttempt);
    }
    if !(1..=100).contains(&five_hour_cap)
        || !(1..=100).contains(&weekly_cap)
        || !(1..=100).contains(&margin)
        || max_age_ms <= 0
    {
        return Err(Block::InvalidPolicy);
    }
    let reading = reading.ok_or(Block::ReadingUnavailable)?;
    if reading.weekly_percent > 100
        || !now_ms
            .checked_sub(reading.observed_at_ms)
            .is_some_and(|age| (0..=max_age_ms).contains(&age))
    {
        return Err(Block::ReadingUnavailable);
    }
    match reading.five_hour {
        Window::Unknown | Window::Metered(101..=u8::MAX) => return Err(Block::ReadingUnavailable),
        Window::Metered(used) if used >= five_hour_cap.saturating_sub(margin) => {
            return Err(Block::FiveHourHeadroom)
        }
        _ => {}
    }
    if reading.weekly_percent >= weekly_cap.min(80).saturating_sub(margin) {
        return Err(Block::WeeklyHeadroom);
    }
    Ok(())
}

#[cfg(test)]
#[path = "dispatch_subscription_policy_test.rs"]
mod tests;
