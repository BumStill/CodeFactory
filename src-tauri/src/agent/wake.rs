// SPDX-License-Identifier: Apache-2.0
//! Durable admission of one-shot wakes. Event producers supply stable event identities.

use sqlx::SqliteConnection;

pub(crate) enum WakeReason<'a> {
    BackgroundTaskFinished { task_id: &'a str, text: &'a str },
    PrStateChanged { event_id: &'a str, text: &'a str },
    ModelAvailableAt { at_ms: i64, text: &'a str },
    UserReminder { id: &'a str, at: i64, text: &'a str },
}

/// The caller owns a write transaction and has initialized the wake and thin-state schemas.
/// Event receipts are never rearmed, even after delivery or cancellation.
pub(crate) async fn schedule(
    db: &mut SqliteConnection,
    session: &str,
    root: Option<&str>,
    reason: WakeReason<'_>,
    now: i64,
) -> sqlx::Result<Option<String>> {
    let (id, at, text, source, delay) = match reason {
        WakeReason::BackgroundTaskFinished { task_id, text } =>
            (format!("background-task-finished-{task_id}"), now, text, "agent_decided", None),
        WakeReason::PrStateChanged { event_id, text } =>
            (format!("pr-state-changed-{session}-{event_id}"), now, text, "agent_decided", None),
        WakeReason::ModelAvailableAt { at_ms, text } =>
            (format!("model-availability-{session}-at-{at_ms}"), at_ms.saturating_add(999).div_euclid(1000), text, "agent_decided", None),
        WakeReason::UserReminder { id, at, text } =>
            (id.to_string(), at, text, "user_requested", Some(at.saturating_sub(now))),
    };
    if session_closed(db, session).await? { return Ok(None); }
    sqlx::query("INSERT INTO wakeup_schedules(id,session_id,root_turn_id,prompt,source,after_sec,next_at,status,created_at)
                 VALUES (?,?,?,?,?,?,?,'pending',?) ON CONFLICT(id) DO NOTHING")
        .bind(&id).bind(session).bind(root).bind(text).bind(source).bind(delay).bind(at).bind(now)
        .execute(db).await?;
    Ok(Some(id))
}

/// Synthetic legacy rows may bypass typed admission to exercise upgrades.
/// Keep the insertion statement here so product and fixture writes are both discoverable.
#[cfg(test)]
pub(crate) fn legacy_fixture_sql(sql: &str) -> String {
    sql.replace("{legacy_wake_row}", "INSERT INTO wakeup_schedules")
}

#[cfg(test)]
macro_rules! legacy_wake_query {
    ($sql:literal $(,)?) => { sqlx::query(&$crate::agent::wake::legacy_fixture_sql($sql)) };
}
#[cfg(test)]
macro_rules! legacy_wake_raw {
    ($sql:literal $(,)?) => { sqlx::raw_sql(&$crate::agent::wake::legacy_fixture_sql($sql)) };
}
#[cfg(test)]
pub(crate) use {legacy_wake_query, legacy_wake_raw};

pub(crate) async fn session_closed(db: &mut SqliteConnection, session: &str) -> sqlx::Result<bool> {
    let ended: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM thin_session_state WHERE session_id=? AND state='ended')")
        .bind(session).fetch_one(&mut *db).await?;
    if ended { return Ok(true); }
    for (table, condition) in [
        ("delivery_stop_fences", "1"),
        ("chat_session_cancel_intents", "status IN ('requested','settled')"),
    ] {
        let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?)")
            .bind(table).fetch_one(&mut *db).await?;
        if exists {
            let stopped: bool = sqlx::query_scalar(&format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE session_id=? AND {condition})"))
                .bind(session).fetch_one(&mut *db).await?;
            if stopped { return Ok(true); }
        }
    }
    Ok(false)
}
