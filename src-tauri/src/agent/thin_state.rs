// SPDX-License-Identifier: Apache-2.0
//! R1/R2/R4/R5/R7: the four authoritative thin-session states.
//!
//! Thin sessions no longer borrow legacy Objective states, failure codes,
//! remediations or decision rows. A final answer is recorded exactly once and
//! every wait names its wake source; a wait with no wake source is a question
//! for the user, never a silent wait. The supervisor loop only heartbeats these
//! rows: it wakes a due wait and turns an expired wake source into a question.

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

/// R4: a `waiting_wake` row whose wake source disappeared is surfaced to the
/// user after this long instead of waiting forever for a caller that is gone.
pub const WAKE_EXPIRY_MS: i64 = 30 * 60 * 1_000;
/// R4: the heartbeat cadence is the supervisor's own slow sweep interval.
pub const HEARTBEAT_MS: i64 = 30 * 60 * 1_000;
/// R5: the third identical real technical failure ends the task.
pub const FAILURE_LIMIT: i64 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Running,
    WaitingWake,
    WaitingUser,
    Ended,
}

impl SessionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::WaitingWake => "waiting_wake",
            Self::WaitingUser => "waiting_user",
            Self::Ended => "ended",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "running" => Some(Self::Running),
            "waiting_wake" => Some(Self::WaitingWake),
            "waiting_user" => Some(Self::WaitingUser),
            "ended" => Some(Self::Ended),
            _ => None,
        }
    }
}

/// What a final answer says is still outstanding. `None` means nothing external
/// is in flight, so the one completion rule ends the task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitNeed {
    None,
    External { what: String, covered: bool },
    /// The answer waits on a person or an invented confirmation. The user must
    /// see the question; there is no wake source to invent for them.
    Unwatched { what: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThinState {
    pub state: SessionState,
    pub waiting_for: Option<String>,
    pub wake_source: Option<String>,
    pub question: Option<String>,
    pub reason: Option<String>,
    pub outcome_location: Option<String>,
    pub failure_signature: Option<String>,
    pub consecutive_failures: i64,
    pub updated_at: i64,
}

impl ThinState {
    pub fn running() -> Self {
        Self {
            state: SessionState::Running,
            waiting_for: None,
            wake_source: None,
            question: None,
            reason: None,
            outcome_location: None,
            failure_signature: None,
            consecutive_failures: 0,
            updated_at: now(),
        }
    }

    pub(crate) fn stopped(reason: &str, location: &str) -> Self {
        Self { failure_signature: Some("round_stopped".into()), ..Self::ended(reason, location) }
    }

    pub fn ended(reason: &str, location: &str) -> Self {
        Self {
            state: SessionState::Ended,
            reason: Some(reason.to_string()),
            outcome_location: Some(location.to_string()),
            ..Self::running()
        }
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// PM-1c R1/R3: derive the PM ledger outcome from the durable thin-state
/// fields. Cancellation is an explicit protocol prefix; technical failures
/// carry a signature/streak. A plain ended state is the successful case.
pub(crate) fn worker_outcome_status(
    reason: Option<&str>,
    failure_signature: Option<&str>,
    consecutive_failures: i64,
) -> &'static str {
    if reason.is_some_and(|value| value.starts_with("cancelled")) {
        "blocked"
    } else if failure_signature.is_some() || consecutive_failures > 0 {
        "failed"
    } else {
        "done"
    }
}

/// R2/R3: end unverified waits with the missing fact, not a user question.
pub fn after_final(need: WaitNeed, outcome_location: &str) -> ThinState {
    match need {
        WaitNeed::None => ThinState::ended("任务已结束", outcome_location),
        WaitNeed::External { what, .. } => ThinState::ended(
            &format!("本轮已停止等待「{what}」；尚未确认结果。"), outcome_location,
        ),
        WaitNeed::Unwatched { what } => ThinState::ended(
            &format!("无法核验「{what}」的结果，且没有可用的监视来源"), outcome_location,
        ),
    }
}

/// R5: the same real technical failure three times ends the task; anything
/// earlier is still running.
pub fn after_failure(streak: i64, what: &str) -> ThinState {
    if streak >= FAILURE_LIMIT {
        ThinState {
            state: SessionState::Ended,
            reason: Some(format!("同一个技术失败连续 {streak} 次：{what}")),
            outcome_location: Some("试过的步骤与保留的改动见本会话记录".to_string()),
            failure_signature: Some(what.to_string()),
            consecutive_failures: streak,
            ..ThinState::running()
        }
    } else {
        ThinState {
            failure_signature: Some(what.to_string()),
            consecutive_failures: streak,
            ..ThinState::running()
        }
    }
}

/// R5/M123: no model is a wait with a real wake source (the model coming back),
/// not a technical failure and not a prompt for the user.
pub fn after_no_model(lead_ms: i64) -> ThinState {
    let at = now().saturating_add(lead_ms.max(1_000));
    ThinState {
        state: SessionState::WaitingWake,
        waiting_for: Some("模型恢复可用".to_string()),
        reason: Some("模型暂不可用，系统将在恢复时间自动继续，无需操作。".into()),
        wake_source: Some(format!("模型恢复时间 {}", at)),
        ..ThinState::running()
    }
}

pub async fn ensure(db: &SqlitePool) -> sqlx::Result<()> {
    sqlx::raw_sql(include_str!("../../migrations/0024_thin_session_state.sql"))
        .execute(db)
        .await?;
    Ok(())
}

pub async fn save(db: &SqlitePool, session_id: &str, state: &ThinState) -> sqlx::Result<()> {
    ensure(db).await?;
    let guarded;
    let state = if state.state == SessionState::Ended
        && state.failure_signature.as_deref() != Some("round_stopped")
        && super::thin_derive::unanswered_user(db, session_id).await?
        && !state.reason.as_deref().is_some_and(|reason| reason.starts_with("cancelled")) {
        guarded = ThinState::running();
        &guarded
    } else { state };
    let mut tx = crate::storage::db::begin_write(db).await?;
    let stopped: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM thin_session_state WHERE session_id=? AND state='ended' AND reason LIKE 'cancelled%'")
        .bind(session_id).fetch_one(&mut *tx).await?;
    if stopped > 0 { return Ok(()); }
    write_state(&mut tx, session_id, state).await?;
    tx.commit().await?;
    notify_state(db, session_id, state).await
}

// The restart admission transaction proved the superseded claim cannot
// run again. Retire its objective with the turn, never a normal stopped job.
pub(crate) async fn retire_exhausted_restart(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    objective_id: &str,
    reason: &str,
) -> sqlx::Result<()> {
    if !has_wakeable_task(&mut **tx, objective_id).await? {
        close_in_tx(tx, objective_id, &ThinState::stopped(reason, "本会话记录")).await?;
    }
    Ok(())
}

// Called under the same write lock that verified the abandoned execution,
// the original root and all wake/stop fences. Never close only half the turn.
pub(crate) async fn stop_interrupted_restart(
    db: &SqlitePool,
    mut tx: sqlx::Transaction<'_, sqlx::Sqlite>,
    session_id: &str,
    root: &str,
    reason: &str,
) -> sqlx::Result<()> {
    let state = ThinState::stopped(reason, "本会话记录");
    write_state(&mut tx, session_id, &state).await?;
    write_turn(&mut *tx, root, &state).await?;
    tx.commit().await?;
    notify_state(db, session_id, &state).await
}

async fn write_state(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    session_id: &str,
    state: &ThinState,
) -> sqlx::Result<u64> {
    let result = sqlx::query(
        "INSERT INTO thin_session_state
         (session_id, state, waiting_for, wake_source, question, reason,
          outcome_location, failure_signature, consecutive_failures, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(session_id) DO UPDATE SET
           state=excluded.state, waiting_for=excluded.waiting_for,
           wake_source=excluded.wake_source, question=excluded.question,
           reason=excluded.reason, outcome_location=excluded.outcome_location,
           failure_signature=excluded.failure_signature,
           consecutive_failures=excluded.consecutive_failures,
           updated_at=excluded.updated_at
         WHERE NOT (thin_session_state.state='ended'
                    AND thin_session_state.reason LIKE 'cancelled%')",
    )
    .bind(session_id)
    .bind(state.state.as_str())
    .bind(&state.waiting_for)
    .bind(&state.wake_source)
    .bind(&state.question)
    .bind(&state.reason)
    .bind(&state.outcome_location)
    .bind(&state.failure_signature)
    .bind(state.consecutive_failures)
    .bind(state.updated_at)
    .execute(&mut **tx)
    .await?;
    Ok(result.rows_affected())
}

async fn notify_state(db: &SqlitePool, session_id: &str, state: &ThinState) -> sqlx::Result<()> {
    super::turn_view::changed(session_id);
    if state.state == SessionState::Ended {
        crate::commands::pm_runtime::worker_transition(
            db,
            session_id,
            worker_outcome_status(
                state.reason.as_deref(),
                state.failure_signature.as_deref(),
                state.consecutive_failures,
            ),
            state.reason.as_deref(),
        )
        .await
        .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
    }
    Ok(())
}

/// A PR receipt, its message and both projections must survive a restart together.
pub(crate) async fn apply_pr_observation(
    db: &SqlitePool,
    mut change: crate::tools::delivery::PrObservationChange,
) -> anyhow::Result<crate::tools::delivery::PrObservationPhase> {
    ensure(db).await?;
    let mut tx = crate::storage::db::begin_write(db).await?;
    change.record_in_tx(&mut tx, change.revision).await?;
    // record_in_tx can turn a new wait into a revoked grant. Under the same
    // lock, defer either terminal outcome while an older worker can wake us.
    // The observer keeps its durable result and retries local settlement only.
    if change.phase != crate::tools::delivery::PrObservationPhase::Waiting
        && has_wakeable_task(&mut tx, &change.objective_id).await?
    {
        tx.rollback().await?;
        return Ok(crate::tools::delivery::PrObservationPhase::Waiting);
    }
    let state = project_pr_observation_in_tx(&mut tx, &change).await?;
    tx.commit().await?;
    if let Err(error) = notify_state(db, &change.session_id, &state).await {
        tracing::warn!("failed to report PR observation to project manager: {error}");
    }
    Ok(change.phase)
}

async fn project_pr_observation_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    change: &crate::tools::delivery::PrObservationChange,
) -> anyhow::Result<ThinState> {
    use crate::tools::delivery::PrObservationPhase;
    let waiting = change.phase == PrObservationPhase::Waiting;
    // Delivery owns the run and authorization fences. The thin projection must
    // still belong to this PR, not a later wait (e.g. permission or model).
    let current: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM chat_turn_state t
         JOIN sessions s ON s.id=t.session_id AND s.delivery_mode='thin'
         JOIN objectives o ON o.id=t.objective_id AND o.session_id=t.session_id AND o.root_turn_id=t.root_turn_id
         LEFT JOIN thin_session_state h ON h.session_id=t.session_id
         WHERE t.session_id=?1 AND t.root_turn_id=?2 AND t.objective_id=?3 AND o.revision=?4
           AND o.status IN ('active','running','waiting_system')
           AND t.status='waiting' AND t.terminal_reason='thin_pr_observation'
           AND t.completed_at IS NULL AND t.terminal_revision IS NULL AND t.visible_final_message_id IS NULL
           AND ((?5 AND t.recent_activity_kind='tool_recovery_waiting' AND (h.state IS NULL OR h.state='running'))
             OR (NOT ?5 AND t.recent_activity_kind='thin_waiting_wake' AND t.objective_revision=o.revision
                 AND h.state='waiting_wake' AND h.waiting_for=t.waiting_reason AND h.wake_source=?6)))",
    )
    .bind(&change.session_id).bind(&change.root_turn_id).bind(&change.objective_id)
    .bind(change.revision)
    .bind(waiting || change.phase == PrObservationPhase::RevokedBeforePark)
    .bind(PR_WAKE_SOURCE)
    .fetch_one(&mut **tx).await?;
    anyhow::ensure!(current, "PR observation no longer owns the thin turn");
    let mut state = match change.phase {
        PrObservationPhase::Waiting => pr_wait_state(change.reason.clone(), change.at),
        PrObservationPhase::Merged => ThinState::ended(&change.reason, &change.event_id),
        PrObservationPhase::Failed | PrObservationPhase::RevokedBeforePark => ThinState {
            failure_signature: Some("pr_observation_failed".into()),
            ..ThinState::ended(&change.reason, &change.event_id)
        },
    };
    state.updated_at = change.at;
    anyhow::ensure!(write_state(tx, &change.session_id, &state).await? == 1, "thin state was stopped");
    write_turn(&mut **tx, &change.root_turn_id, &state).await?;
    let projected = if waiting {
        sqlx::query(
            "UPDATE chat_turn_state SET objective_revision=?, next_action='await_system_recovery'
             WHERE root_turn_id=? AND session_id=? AND objective_id=?",
        )
        .bind(change.revision).bind(&change.root_turn_id).bind(&change.session_id).bind(&change.objective_id)
        .execute(&mut **tx).await?
    } else {
        close_in_tx(tx, &change.objective_id, &state).await?;
        sqlx::query(
            "UPDATE chat_turn_state SET status=?1, next_action=NULL, visible_final_message_id=?2,
               visible_final_kind='assistant_final', objective_revision=?3, terminal_revision=?3,
               turn_settled_at=coalesce(turn_settled_at,completed_at), stream_closed_at=coalesce(stream_closed_at,completed_at)
             WHERE root_turn_id=?4 AND session_id=?5 AND objective_id=?6
               AND EXISTS(SELECT 1 FROM messages WHERE id=?2 AND session_id=?5 AND role='assistant')
               AND EXISTS(SELECT 1 FROM objectives WHERE id=?6 AND status='legacy_orphan' AND revision=?3)",
        )
        .bind(if change.phase == PrObservationPhase::Merged { "completed" } else { "failed" })
        .bind(&change.message_id).bind(change.revision + 1)
        .bind(&change.root_turn_id).bind(&change.session_id).bind(&change.objective_id)
        .execute(&mut **tx).await?
    };
    anyhow::ensure!(projected.rows_affected() == 1, "missing thin PR turn or receipt");
    Ok(state)
}

pub(crate) fn pr_wait_state(reason: String, at: i64) -> ThinState {
    ThinState {
        state: SessionState::WaitingWake,
        waiting_for: Some(reason.clone()),
        wake_source: Some(PR_WAKE_SOURCE.into()),
        reason: Some(reason),
        updated_at: at,
        ..ThinState::running()
    }
}

const PR_WAKE_SOURCE: &str = "系统将在下次自动检查时更新结果";

pub async fn load(db: &SqlitePool, session_id: &str) -> sqlx::Result<Option<ThinState>> {
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='thin_session_state')")
        .fetch_one(db).await?;
    if !exists { return Ok(None); }
    let row: Option<(String, Option<String>, Option<String>, Option<String>, Option<String>, Option<String>, Option<String>, i64, i64)> =
        sqlx::query_as(
            "SELECT state, waiting_for, wake_source, question, reason,
                    outcome_location, failure_signature, consecutive_failures, updated_at
             FROM thin_session_state WHERE session_id=?",
        )
        .bind(session_id)
        .fetch_optional(db)
        .await?;
    Ok(row.map(|(state, waiting_for, wake_source, question, reason, outcome_location, failure_signature, consecutive_failures, updated_at)| ThinState {
        state: SessionState::parse(&state).unwrap_or(SessionState::Running),
        waiting_for,
        wake_source,
        question,
        reason,
        outcome_location,
        failure_signature,
        consecutive_failures,
        updated_at,
    }))
}

/// Count one real technical failure against the same signature, resetting the
/// streak when the failure is a different one.
pub async fn record_technical_failure(
    db: &SqlitePool,
    session_id: &str,
    what: &str,
) -> sqlx::Result<ThinState> {
    let previous = load(db, session_id).await?.unwrap_or_else(ThinState::running);
    let streak = if previous.failure_signature.as_deref() == Some(what) {
        previous.consecutive_failures + 1
    } else {
        1
    };
    let next = after_failure(streak, what);
    save(db, session_id, &next).await?;
    Ok(next)
}

pub async fn clear_failure(db: &SqlitePool, session_id: &str) -> sqlx::Result<()> {
    let mut state = load(db, session_id).await?.unwrap_or_else(ThinState::running);
    state.failure_signature = None;
    state.consecutive_failures = 0;
    state.updated_at = now();
    save(db, session_id, &state).await
}

/// R4 heartbeat: a waiting_wake row keeps running while its wake source exists.
/// Once the source is gone and the wait outlives [`WAKE_EXPIRY_MS`], record
/// the expiration as an end reason without generating a question.
pub async fn sweep(db: &SqlitePool, now_ms: i64) -> sqlx::Result<usize> {
    ensure(db).await?;
    let rows: Vec<(String, Option<String>, String, Option<String>, Option<String>, i64)> =
        // Only the PR observer can expire its wait. It checks the original
        // turn and records a failure, even when the grant was revoked.
        sqlx::query_as(
            "SELECT session_id, waiting_for, state, question, reason, updated_at
             FROM thin_session_state WHERE state='waiting_wake' AND wake_source IS NOT ?",
        )
        .bind(PR_WAKE_SOURCE)
        .fetch_all(db)
        .await?;
    let mut surfaced = 0;
    for (session_id, waiting_for, _state, _question, _reason, updated_at) in rows {
        let cover = super::background_tasks::wake_source_cover(db, &session_id).await;
        if cover.is_covered() || now_ms.saturating_sub(updated_at) < WAKE_EXPIRY_MS {
            continue;
        }
        // M210/R1：模型可用性等待有自己的恢复时间，不是「唤醒源失效」，
        // 也不能被升级成让用户决定做法的问题。
        if super::usage_windows::model_wait::load(db, &session_id).await?.is_some() {
            continue;
        }
        let what = waiting_for.unwrap_or_else(|| "未命名事项".to_string());
        let next = ThinState::ended(
            &format!("无法核验「{what}」的结果，登记的监视来源已失效"), "本会话记录");
        save(db, &session_id, &next).await?;
        surfaced += 1;
    }
    Ok(surfaced)
}

/// R7: thin settlement writes this one table plus the opaque turn projection.
/// It never inserts an Objective remediation, recovery attempt, binding or
/// decision row, so no legacy failure code can surface on a thin session.
pub async fn settle_final(
    db: &SqlitePool,
    session_id: &str,
    root_turn_id: &str,
    external_what: Option<String>,
) -> sqlx::Result<ThinState> {
    if let Some(state) = load(db, session_id).await?.filter(|state| {
        state.state == SessionState::Ended
            && state.reason.as_deref().is_some_and(|reason| reason.starts_with("cancelled"))
    }) {
        return Ok(state);
    }
    let cover = super::background_tasks::wake_source_cover(db, session_id).await;
    let need = match external_what {
        Some(what) => WaitNeed::External {
            what,
            covered: cover.is_covered(),
        },
        None if cover.is_covered() => WaitNeed::External {
            what: "已登记的唤醒源（后台任务或定时唤醒）".to_string(),
            covered: true,
        },
        None => match super::thin::unwatched_wait(db, session_id).await {
            // R5：名字里是外部事项（PR/CI/发版/部署/流水线）的等待，是模型能自己
            // 监视的对象，不能被 R3 当成「等一个人」而升级成给用户的问题。
            Some(what) if super::thin::is_external_object(&what) => WaitNeed::External {
                what,
                covered: false,
            },
            Some(what) => WaitNeed::Unwatched { what },
            None => WaitNeed::None,
        },
    };
    // M282/R1：回合结束结算与 `refresh` 用同一个判定。审批被拒是用户当场给出的权限
    // 事实，任务又没交付时由系统立即接续（现场 ebe54c65：被拒后助手以「需要你做
    // 一件事」收尾，这里曾直接写成 `ended / 任务已结束`）。已有已覆盖的外部唤醒源
    // 时按原规则结算，不另起接续。
    if !matches!(&need, WaitNeed::External { covered: true, .. }) {
        if let Some(state) = super::thin_derive::denial_continuation(db, session_id).await? {
            save(db, session_id, &state).await?;
            project_turn(db, root_turn_id, &state).await?;
            return Ok(state);
        }
    }
    let mut state = after_final(need, "本会话记录与工作区改动");
    if state.state == SessionState::Ended {
        if let Some(reason) = super::thin_derive::session_end_blocker(db, session_id).await? {
            state = super::thin_derive::unfinished_session_state(db, session_id, &reason).await?;
        }
    }
    save(db, session_id, &state).await?;
    project_turn(db, root_turn_id, &state).await?;
    Ok(state)
}

async fn persist_technical_handoff(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>, session: &str, signature: &str, attempt: i64, question: &str,
) -> sqlx::Result<()> {
    sqlx::query("INSERT INTO thin_session_state(session_id,state,reason,failure_signature,consecutive_failures,updated_at,outcome_location) VALUES (?,'ended',?,?,?,?,'本会话记录') ON CONFLICT(session_id) DO UPDATE SET state=excluded.state,waiting_for=NULL,wake_source=NULL,question=NULL,reason=excluded.reason,failure_signature=excluded.failure_signature,consecutive_failures=excluded.consecutive_failures,updated_at=excluded.updated_at,outcome_location=excluded.outcome_location")
        .bind(session).bind(question).bind(signature).bind(attempt).bind(now()).execute(&mut **tx).await?;
    Ok(())
}

pub async fn settle_error(db: &SqlitePool, session_id: &str, root_turn_id: &str, error_text: &str) -> sqlx::Result<ThinState> {
    settle_classified_error(db, session_id, root_turn_id, error_text, true).await
}

pub(crate) async fn settle_classified_error(db: &SqlitePool, session_id: &str, root_turn_id: &str, error_text: &str, allow_store_recovery: bool) -> sqlx::Result<ThinState> {
    if let Some(state) = load(db, session_id).await?.filter(|state| {
        state.state == SessionState::Ended
            && state.reason.as_deref().is_some_and(|reason| reason.starts_with("cancelled"))
    }) {
        return Ok(state);
    }
    // Never let a pinned provider failure reopen an unanswered user row.
    let no_replay = error_text.split_once(super::dispatch_subscription_policy::NO_REPLAY);
    if super::dispatch_subscription_policy::is_pinned(session_id)
        && (no_replay.is_some() || ["CF-DOT-001: invalid subscription route", "CF-DOT-001: route changed",
            "CF-DOT-001: durable provider ownership required"]
            .iter().any(|marker| error_text.ends_with(marker)))
    {
        let (signature, detail) = match no_replay {
            Some((_, reason)) => ("provider_failed", reason),
            None => ("route_rejected", error_text),
        };
        let state = ThinState {
            failure_signature: Some(signature.into()),
            ..ThinState::ended(&first_line(detail), "本会话路由失败记录")
        };
        persist_model_failure(db, session_id, root_turn_id, &state).await?;
        return Ok(state);
    }
    if let Some(unavailable) = super::failover::ModelUnavailable::parse(error_text).filter(|wait| wait.notice.starts_with("m329:")) {
        let floor = unavailable.resume_at_ms;
        let (mut unavailable, exhausted) = super::usage_windows::model_wait::bound_transient(
            db, session_id, error_text, unavailable,
        ).await?;
        if exhausted {
            let state = ThinState::ended(&unavailable.notice, "本会话路由失败记录");
            persist_model_failure(db, session_id, root_turn_id, &state).await?;
            super::usage_windows::model_wait::clear(db, session_id).await?;
            return Ok(state);
        }
        unavailable.resume_at_ms = unavailable.resume_at_ms.max(floor);
        let at = now();
        let notice = super::failover::plain_model_wait(&unavailable.notice);
        let state = ThinState {
            state: SessionState::WaitingWake,
            waiting_for: Some(notice.clone()),
            wake_source: Some("model-availability".into()),
            reason: Some(notice.clone()),
            updated_at: at,
            ..ThinState::running()
        };
        super::usage_windows::model_wait::record(db, session_id, &unavailable.notice, unavailable.resume_at_ms).await?;
        save(db, session_id, &state).await?;
        project_turn(db, root_turn_id, &state).await?;
        #[cfg(not(test))]
        if let Some(reset) = unavailable.resume_at_ms { super::turn_view::schedule_model_reset(session_id, reset); }
        super::turn_view::progress(session_id, super::turn_view::TurnView::model_wait(notice, unavailable.resume_at_ms, at));
        return Ok(state);
    }
    if let Some(unavailable) = super::failover::ModelUnavailable::parse(error_text) {
        let state = ThinState::ended(&unavailable.notice, "本会话路由失败记录");
        persist_model_failure(db, session_id, root_turn_id, &state).await?;
        return Ok(state);
    }
    let state = if error_text == "agent loop stopped: Cancelled" {
        ThinState::ended("cancelled：回合已取消", "本会话记录")
    } else if error_text.contains("repository workspace allocation is owned by another live process") {
        // M252/R1: count actual setup failures, never supervisor observations.
        let mut tx = crate::storage::db::begin_write(db).await?;
        let attempt: i64 = sqlx::query_scalar("SELECT consecutive_failures FROM thin_session_state WHERE session_id=? AND failure_signature='workspace_busy'")
            .bind(session_id).fetch_optional(&mut *tx).await?.unwrap_or(0) + 1;
        let terminal = attempt >= FAILURE_LIMIT;
        let reason = if terminal {
            format!("工作区分配锁仍由另一个存活进程持有，已实际尝试 {attempt} 次，任务明确失败；用户消息已保留在本会话。")
        } else {
            format!("工作区分配忙，系统自动重试/自愈（第 {attempt} 次）；用户消息已保留，稍后自动继续。")
        };
        if !terminal {
            let question = "工作区分配锁由另一个进程持有，本轮未启动；请求和已有改动已保留";
            persist_technical_handoff(&mut tx, session_id, "workspace_busy", attempt, question).await?;
            tx.commit().await?;
            let state = load(db, session_id).await?.unwrap();
            project_turn(db, root_turn_id, &state).await?;
            return Ok(state);
        }
        sqlx::query("INSERT INTO thin_session_state(session_id,state,waiting_for,wake_source,reason,failure_signature,consecutive_failures,updated_at) VALUES (?,?,?,?,?,'workspace_busy',?,?) ON CONFLICT(session_id) DO UPDATE SET state=excluded.state,waiting_for=excluded.waiting_for,wake_source=excluded.wake_source,reason=excluded.reason,question=NULL,failure_signature=excluded.failure_signature,consecutive_failures=excluded.consecutive_failures,updated_at=excluded.updated_at")
            .bind(session_id).bind(if terminal { "ended" } else { "waiting_wake" })
            .bind(if terminal { None } else { Some("工作区分配锁释放") })
            .bind(if terminal { None } else { Some("workspace-retry") })
            .bind(reason).bind(attempt).bind(now()).execute(&mut *tx).await?;
        tx.commit().await?;
        let state = load(db, session_id).await?.unwrap();
        // A retained unanswered message is intentional on bounded setup failure;
        // the generic final-answer guard must not reopen this explicit result.
        project_turn(db, root_turn_id, &state).await?;
        return Ok(state);
    } else if allow_store_recovery && crate::storage::db::is_lock_contention_message(error_text) {
        // M231/R3: internal storage contention never enters model replay as a
        // failed tool result. Count durable retries separately from model waits.
        crate::commands::queued_delivery::ensure_schema(db).await.map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
        let mut delay = std::time::Duration::from_millis(250);
        // The handoff itself needs the writer. Retain ownership of this turn
        // while the store is unavailable; retry only transaction acquisition,
        // never the step that produced the error. Recheck cancellation under lock.
        let mut tx = loop {
            match crate::storage::db::begin_write(db).await {
                Ok(tx) => break tx,
                Err(error) if crate::storage::db::is_lock_contention_message(&error.to_string()) => {
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(std::time::Duration::from_secs(5));
                }
                Err(error) => return Err(error),
            }
        };
        let previous: Option<(String, Option<String>, i64)> = sqlx::query_as(
            "SELECT state,reason,consecutive_failures FROM thin_session_state WHERE session_id=?",
        ).bind(session_id).fetch_optional(&mut *tx).await?;
        if previous.as_ref().is_some_and(|(state, _, _)| state == "ended") {
            drop(tx);
            return Ok(load(db, session_id).await?.unwrap());
        }
        let attempt = sqlx::query_scalar::<_, i64>(
            "SELECT consecutive_failures FROM thin_session_state WHERE session_id=? AND failure_signature='local_store_contended'",
        ).bind(session_id).fetch_optional(&mut *tx).await?.unwrap_or(0) + 1;
        let reason = "本地数据库忙，系统自动重试/自愈：执行记录已保留，写锁释放后在本会话继续。";
        let key = format!("local-store-retry:{root_turn_id}");
        sqlx::query("INSERT INTO queued_dispatch_messages(id,session_id,content,client_message_id,root_turn_id,status,created_at,updated_at) VALUES (?,?,?,?,?,'queued',?,?) ON CONFLICT(session_id,client_message_id) DO NOTHING")
            .bind(uuid::Uuid::new_v4().to_string()).bind(session_id)
            .bind("本地数据库已恢复，请核对持久收据并继续原任务，不要重复执行已有副作用的工具。")
            .bind(&key).bind(uuid::Uuid::new_v4().to_string()).bind(now()).bind(now()).execute(&mut *tx).await?;
        let next_state = "waiting_wake";
        sqlx::query("INSERT INTO thin_session_state(session_id,state,waiting_for,wake_source,reason,failure_signature,consecutive_failures,updated_at) VALUES (?,?,? ,?,?, 'local_store_contended',?,?) ON CONFLICT(session_id) DO UPDATE SET state=excluded.state,waiting_for=excluded.waiting_for,wake_source=excluded.wake_source,reason=excluded.reason,question=NULL,failure_signature=excluded.failure_signature,consecutive_failures=excluded.consecutive_failures,updated_at=excluded.updated_at")
            .bind(session_id).bind(next_state).bind("本地数据库写锁释放")
            .bind("系统已排队，当前步骤退出后自动继续")
            .bind(reason).bind(attempt).bind(now()).execute(&mut *tx).await?;
        tx.commit().await?;
        let state = load(db, session_id).await?.ok_or(sqlx::Error::RowNotFound)?;
        project_turn(db, root_turn_id, &state).await?;
        return Ok(state);
    } else if error_text.contains("no_model_available") {
        let state = ThinState::ended("当前没有可用模型；服务方未提供恢复时间。本轮已结束。", "本会话路由失败记录");
        persist_model_failure(db, session_id, root_turn_id, &state).await?;
        return Ok(state);
    } else {
        record_technical_failure(db, session_id, &first_line(error_text)).await?
    };
    save(db, session_id, &state).await?;
    project_turn(db, root_turn_id, &state).await?;
    Ok(state)
}

/// 阶段 2 P0/R1：thin 回合**唯一**的结算判定。
///
/// 只要本轮已经产出了最终回答（`final_text` 非空），状态就必须结算为最终回答
/// （→ `ended`/`waiting_*`）。`StopReason::Blocked` 是完成闸门在拿到最终文本后
/// 收束回合的有界停止，把用户可见的最终回答当成技术失败会让行永久停在
/// `running`（v1.91.1 会话 bee5d6b7 的现场），而且之后再也没有回合来改写它。
async fn persist_model_failure(db: &SqlitePool, session: &str, root: &str, state: &ThinState) -> sqlx::Result<()> {
    // Model exhaustion may precede the first assistant message. Do not treat
    // that intentionally unanswered input as an active executor.
    let mut tx = crate::storage::db::begin_write(db).await?;
    if matches!(state.failure_signature.as_deref(), Some("route_rejected" | "provider_failed")) {
        let current: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM chat_turn_state t
             JOIN chat_run_controls c ON c.session_id=t.session_id AND c.root_turn_id=t.root_turn_id
                AND c.objective_id=t.objective_id AND c.status='active'
             JOIN objectives o ON o.id=c.objective_id AND o.revision=c.objective_revision
                AND o.session_id=c.session_id AND o.status='active'
             WHERE t.session_id=? AND t.root_turn_id=? AND t.completed_at IS NULL
               AND COALESCE(NULLIF(o.resume_cursor,''),o.root_turn_id)=t.root_turn_id
               AND NOT EXISTS (SELECT 1 FROM chat_turn_state newer
                    WHERE newer.session_id=t.session_id AND newer.rowid>t.rowid)",
        ).bind(session).bind(root).fetch_one(&mut *tx).await?;
        if current != 1 { return Err(sqlx::Error::RowNotFound); }
    }
    let changed = write_model_failure(&mut tx, session, root, state).await?;
    tx.commit().await?;
    if changed > 0 { project_turn(db, root, state).await?; }
    Ok(())
}

async fn write_model_failure(tx: &mut sqlx::SqliteConnection, session: &str, root: &str, state: &ThinState) -> sqlx::Result<u64> {
    let detail = state.reason.as_deref().unwrap_or("当前没有可用模型");
    let changed = sqlx::query("INSERT INTO thin_session_state(session_id,state,reason,outcome_location,updated_at,failure_signature) VALUES (?,'ended',?,?,?,?) ON CONFLICT(session_id) DO UPDATE SET state='ended',reason=excluded.reason,outcome_location=excluded.outcome_location,updated_at=excluded.updated_at,failure_signature=excluded.failure_signature,question=NULL,waiting_for=NULL,wake_source=NULL WHERE thin_session_state.reason IS NULL OR thin_session_state.reason NOT LIKE 'cancelled%'")
        .bind(session).bind(detail).bind(&state.outcome_location).bind(state.updated_at).bind(&state.failure_signature).execute(&mut *tx).await?.rows_affected();
    if changed > 0 {
        sqlx::query("INSERT OR IGNORE INTO messages(id,session_id,role,content,created_at) SELECT ?,?,'assistant',?,? WHERE EXISTS (SELECT 1 FROM messages WHERE id=? AND session_id=? AND role='user')")
            .bind(format!("{root}:model-unavailable")).bind(session).bind(detail).bind(state.updated_at).bind(root).bind(session).execute(&mut *tx).await?;
    }
    Ok(changed)
}

pub fn outcome_settles_final(finished: bool, blocked: bool, final_text: &str) -> bool {
    finished || (blocked && !final_text.trim().is_empty())
}

// Both a live dispatch and a restart may discover the same unknown write.
// Keep the turn and its failure projection in one ownership transaction.
pub(crate) async fn stop_unknown_tool(
    db: &SqlitePool,
    mut tx: sqlx::Transaction<'_, sqlx::Sqlite>,
    session_id: &str,
    root_turn_id: &str,
) -> sqlx::Result<ThinState> {
    let reason = super::failure_summary::plain_failure_reason(Some("provider_reconciliation_unsafe"));
    let changed = sqlx::query(
        "UPDATE chat_turn_state SET revision=revision+1, phase='finalizing',status='finalizing',
           recent_activity_kind='thin_ended',recent_activity_label=?,waiting_reason=NULL,
           updated_at=?,completed_at=?
         WHERE root_turn_id=? AND session_id=? AND status='waiting'
           AND terminal_reason='tool_result_unknown' AND completed_at IS NULL
           AND terminal_revision IS NULL
           AND NOT EXISTS (SELECT 1 FROM chat_turn_state newer
               WHERE newer.session_id=chat_turn_state.session_id AND newer.rowid>chat_turn_state.rowid)
           AND NOT EXISTS (SELECT 1 FROM thin_session_state s
               WHERE s.session_id=chat_turn_state.session_id AND s.state='ended' AND s.reason LIKE 'cancelled%')",
    ).bind(&reason).bind(now()).bind(now()).bind(root_turn_id).bind(session_id)
        .execute(&mut *tx).await?.rows_affected();
    if changed != 1 { return Err(sqlx::Error::RowNotFound); }
    persist_technical_handoff(&mut tx, session_id, "round_stopped", 0, &reason).await?;
    tx.commit().await?;
    super::turn_view::changed(session_id);
    crate::commands::pm_runtime::worker_transition(db, session_id, "failed", Some(&reason))
        .await.map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
    Ok(ThinState::stopped(&reason, "本会话记录"))
}

/// 阶段 2 P0/R1：最终回答只在这一处结算。
///
/// `stop_label` 只用于技术失败签名，调用方不得再自行判断「finished 才算最终」。
#[allow(clippy::too_many_arguments)]
pub async fn settle_outcome(
    db: &SqlitePool,
    session_id: &str,
    root_turn_id: &str,
    finished: bool,
    blocked: bool,
    final_text: &str,
    stop_label: &str,
    external_what: Option<String>,
) -> sqlx::Result<ThinState> {
    // The model transport has settled this request. Leave the original typed
    // failure and its notice intact instead of scheduling the whole turn again.
    if !finished && stop_label == "FailedInternal" {
        let exhausted: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM chat_turn_state WHERE root_turn_id=? AND session_id=?
               AND status='failed_internal' AND terminal_reason='model_output_incomplete')",
        ).bind(root_turn_id).bind(session_id).fetch_one(db).await?;
        if exhausted {
            return end_with_reason(db, session_id, "模型答复未完成，已保留当前进度").await;
        }
    }
    // M179: permission transport/identity reconciliation is system-owned,
    // not a real technical failure. Use the persisted typed turn fact, never
    // model prose or the broad PlatformIncident label alone.
    if !finished && stop_label == "PlatformIncident" {
        let wait_code: Option<String> = sqlx::query_scalar(
            "SELECT terminal_reason FROM chat_turn_state WHERE root_turn_id=?
             AND session_id=? AND status='waiting'
             AND terminal_reason IN ('permission_channel_closed','permission_timed_out','tool_result_unknown')",
        ).bind(root_turn_id).bind(session_id).fetch_optional(db).await?;
        if wait_code.as_deref() == Some("tool_result_unknown") {
            // An interrupted native mutation has no external observer. Keep its
            // evidence, close this turn and never schedule the write as a retry.
            ensure(db).await?;
            let tx = crate::storage::db::begin_write(db).await?;
            return stop_unknown_tool(db, tx, session_id, root_turn_id).await;
        }
        if wait_code.as_deref() == Some("permission_timed_out") {
            // Live expiry is normally resolved inside the gateway. A returned timeout
            // means it could not establish a new approval for the original operation.
            let state = end_with_reason(db, session_id, "需要授权的操作未执行：无法重新发起审批。请在本会话重新请求该操作。").await?;
            project_turn(db, root_turn_id, &state).await?;
            return Ok(state);
        }
        if wait_code.is_some() {
            // M332: a dead approval transport is not a denial. Preserve the
            // typed wait on the original root so startup can recover it once
            // the owning process has exited; do not complete the objective.
            let mut state = ThinState::running();
            state.reason = Some("权限通道已中断；应用重启后将继续原任务，需要时重新请求授权".into());
            save(db, session_id, &state).await?;
            return Ok(state);
        }
    }
    // M160: a bounded delivery stop is not a completed task. Read the typed
    // turn fact, never classify the model's final text.
    if blocked {
        let pending: Option<String> = sqlx::query_scalar("SELECT waiting_reason FROM chat_turn_state WHERE root_turn_id=? AND terminal_reason='delivery_pending'")
            .bind(root_turn_id).fetch_optional(db).await?.flatten();
        if let Some(reason) = pending {
            let state = end_with_reason(db, session_id, &reason).await?;
            project_turn(db, root_turn_id, &state).await?;
            return Ok(state);
        }
    }
    if outcome_settles_final(finished, blocked, final_text) {
        // M210：模型真正跑出一个回合 = 模型等待结束。
        super::usage_windows::model_wait::clear(db, session_id).await?;
        settle_final(db, session_id, root_turn_id, external_what).await
    } else {
        settle_error(
            db,
            session_id,
            root_turn_id,
            &format!("agent loop stopped: {stop_label}"),
        )
        .await
    }
}

pub(crate) async fn end_with_reason(db: &SqlitePool, session_id: &str, reason: &str) -> sqlx::Result<ThinState> {
    let state = ThinState::stopped(reason, "本会话记录");
    save(db, session_id, &state).await?;
    Ok(state)
}

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or("agent loop error").chars().take(160).collect()
}

/// M197/R4：等待标签必须同时写明「在等什么」和「预计何时回来」；两者都不能是空的。
fn waiting_wake_label(state: &ThinState) -> String {
    let what = state.waiting_for.clone()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "外部事项".to_string());
    let when = state.wake_source.clone()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "系统会在下一次检查时自动继续".to_string());
    format!("等唤醒：{what}（{when}）")
}

pub(crate) async fn project_turn(db: &SqlitePool, root_turn_id: &str, state: &ThinState) -> sqlx::Result<()> {
    if state.state == SessionState::Ended
        && !matches!(state.failure_signature.as_deref(), Some("workspace_busy" | "local_store_contended" | "round_stopped"))
        && !state.reason.as_deref().is_some_and(|reason| reason.starts_with("cancelled")) {
        let session: Option<String> = sqlx::query_scalar("SELECT session_id FROM chat_turn_state WHERE root_turn_id=?").bind(root_turn_id).fetch_optional(db).await?;
        if let Some(session) = session {
            if super::thin_derive::unanswered_user(db, &session).await? { return Ok(()); }
        }
    }
    write_turn(db, root_turn_id, state).await
}

async fn write_turn<'a>(db: impl sqlx::Executor<'a, Database=sqlx::Sqlite>, root_turn_id: &str, state: &ThinState) -> sqlx::Result<()> {
    let (phase, kind, label) = match state.state {
        SessionState::Running => ("working", "thin_running", "运行中".to_string()),
        // M197/R4：「等待中」必须写明在等什么、预计何时回来，不允许空原因。
        SessionState::WaitingWake => ("waiting", "thin_waiting_wake", waiting_wake_label(state)),
        SessionState::WaitingUser => ("waiting", "thin_waiting_user", state.question.clone().unwrap_or_default()),
        SessionState::Ended => ("finalizing", "thin_ended", state.reason.clone().unwrap_or_else(|| "已结束".into())),
    };
    let terminal = (state.state == SessionState::Ended).then(|| state.reason.clone().unwrap_or_else(|| "已结束".into()));
    sqlx::query(
        "UPDATE chat_turn_state SET revision=revision+1, phase=?, status=?,
           recent_activity_kind=?, recent_activity_label=?, waiting_reason=?,
           updated_at=?,
           completed_at=CASE WHEN terminal_revision IS NULL AND ? IS NOT NULL THEN ? ELSE completed_at END,
           terminal_reason=CASE WHEN terminal_revision IS NULL AND ? IS NOT NULL THEN ? ELSE terminal_reason END
         WHERE root_turn_id=?",
    )
    .bind(phase).bind(phase).bind(kind).bind(label)
    .bind(state.question.clone().or(state.waiting_for.clone()))
    .bind(now())
    .bind(terminal.as_deref()).bind(now())
    .bind(terminal.as_deref()).bind(terminal.as_deref())
    .bind(root_turn_id)
    .execute(db).await?;
    Ok(())
}

/// A technical failure normally leaves room for recovery. Only retire a finished
/// foreground request when the exact failed root has no remaining owner or wait.
pub(crate) async fn finish_unowned_timeout(db: &SqlitePool, run: &str) -> sqlx::Result<Option<(String, String)>> {
    let Some((session, signature, at)) = sqlx::query_as::<_, (String, String, i64)>(
        "SELECT c.session_id,s.failure_signature,c.settled_at FROM chat_run_controls c
         JOIN thin_session_state s ON s.session_id=c.session_id
         WHERE c.run_instance_id=? AND c.status='completed' AND c.settled_at IS NOT NULL AND s.state='running'
           AND instr(s.failure_signature,'provider_stream_interrupted_no_side_effect: ')>0",
    )
    .bind(run)
    .fetch_optional(db)
    .await?
    else {
        return Ok(None);
    };
    let Some((detail, reason)) = super::model_transport::chatgpt_timeout_detail(&signature) else {
        return Ok(None);
    };
    if crate::session_executor_alive(&session) != Some(false) {
        return Ok(None);
    }
    if super::thin::external_wait_hint(db, &session).await.is_some()
        || super::background_tasks::wake_source_cover(db, &session).await.is_covered()
    {
        return Ok(None);
    }
    let mut tx = crate::storage::db::begin_write(db).await?;
    // Background task storage is initialized lazily.
    if sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='background_tasks')")
        .fetch_one(&mut *tx)
        .await?
        && sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM background_tasks WHERE session_id=? AND status='running')",
        )
        .bind(&session)
        .fetch_one(&mut *tx)
        .await?
    {
        return Ok(None);
    }
    if sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='thin_restart_interruptions')",
    )
    .fetch_one(&mut *tx)
    .await?
        && sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM thin_restart_interruptions i JOIN chat_run_controls c
             ON c.root_turn_id=i.root_turn_id AND c.session_id=i.session_id WHERE c.run_instance_id=?)",
        )
        .bind(run)
        .fetch_one(&mut *tx)
        .await?
    {
        return Ok(None);
    }
    // attempt_snapshots appends skipped candidates after the real request.
    // A newer success or an unfinished request still fences an older failure.
    let Some((root, objective)) = sqlx::query_as::<_, (String, String)>(
        "SELECT t.root_turn_id,o.id FROM chat_run_controls c
         JOIN sessions s ON s.id=c.session_id
         JOIN thin_session_state h ON h.session_id=s.id
         JOIN chat_turn_state t ON t.session_id=s.id AND t.root_turn_id=c.root_turn_id
         JOIN objectives o ON o.id=c.objective_id AND o.id=t.objective_id AND o.session_id=s.id
         JOIN messages u ON u.id=t.root_turn_id AND u.session_id=s.id AND u.role='user'
         JOIN model_route_attempts a ON a.rowid=(SELECT max(rowid) FROM model_route_attempts
             WHERE session_id=s.id AND root_turn_id=t.root_turn_id AND status IS NOT 'skipped')
         WHERE c.run_instance_id=?1 AND c.status='completed' AND c.settled_at=?2
           AND c.cancel_requested_at IS NULL AND s.id=?3 AND h.failure_signature=?4
           AND s.kind='project' AND s.delivery_mode='thin' AND s.model_policy IN ('fixed','prefer')
           AND a.policy=s.model_policy AND a.endpoint='chatgpt'
           AND h.state='running' AND h.question IS NULL AND h.waiting_for IS NULL AND h.wake_source IS NULL
           AND h.updated_at>=c.created_at AND h.reason IS NULL
           AND a.status='failed' AND a.failure_code='PROVIDER_FATAL' AND a.completed_at IS NOT NULL
           AND a.side_effect_started=0 AND instr(a.failure_summary,?5)>0
           AND t.completed_at IS NULL AND t.terminal_revision IS NULL AND t.terminal_reason IS NULL
           AND t.visible_final_message_id IS NULL AND t.status IN ('active','working')
           AND o.status='active' AND o.revision=c.objective_revision AND o.requires_user_action=0
           AND coalesce(nullif(o.resume_cursor,''),o.root_turn_id)=t.root_turn_id
           AND o.remediation_id IS NULL AND o.next_observation_at IS NULL
           AND (o.recovery_owner IS NULL OR o.recovery_owner IN ('objective-supervisor:chat','chat-foreground'))
           AND NOT EXISTS (SELECT 1 FROM side_effect_receipts WHERE objective_id=o.id AND status NOT IN ('committed','reconciled'))
           AND (o.lease_expires_at IS NULL OR o.lease_expires_at<=?2)
           AND NOT EXISTS (SELECT 1 FROM chat_run_controls WHERE session_id=s.id AND (rowid>c.rowid OR status IN ('active','cancel_requested')))
           AND NOT EXISTS (SELECT 1 FROM chat_turn_state WHERE session_id=s.id AND rowid>t.rowid)
           AND NOT EXISTS (SELECT 1 FROM messages WHERE session_id=s.id AND rowid>u.rowid AND role='user')
           AND NOT EXISTS (SELECT 1 FROM session_liveness_leases WHERE session_id=s.id AND status='active' AND deadline_at>?2)
           AND NOT EXISTS (SELECT 1 FROM permission_intents WHERE session_id=s.id AND status='pending')
           AND NOT EXISTS (SELECT 1 FROM queued_dispatch_messages WHERE session_id=s.id AND status IN ('queued','delivering'))
           AND NOT EXISTS (SELECT 1 FROM model_availability_waits WHERE session_id=s.id)
           AND NOT EXISTS (SELECT 1 FROM provider_route_episodes WHERE session_id=s.id AND root_turn_id=t.root_turn_id)
           AND NOT EXISTS (SELECT 1 FROM objective_remediations WHERE objective_id=o.id AND status IN ('pending','claimed'))
           AND NOT EXISTS (SELECT 1 FROM delivery_runs WHERE objective_id=o.id AND status NOT IN ('completed','failed','cancelled','rejected','merged'))",
    ).bind(run).bind(at).bind(&session).bind(&signature).bind(detail).fetch_optional(&mut *tx).await?
    else { return Ok(None); };
    // Error text is untrusted and may be truncated. Require native process
    // metadata bound to the normalized call, never an audit line in stdout.
    // A normal exit proves termination, never success or permission to replay.
    // Thin dispatch deliberately issues no mutation receipt. Only accept that
    // case for this exact native root with no linked effect. Existing receipts
    // still require reconciliation, and uncertain effects above fence the turn.
    let uncertain = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM messages m
         JOIN tool_calls k ON k.message_id=m.id
         WHERE m.session_id=? AND m.rowid>(SELECT rowid FROM messages WHERE id=?)
           AND (k.status<>'done' OR k.result IS NULL)
           AND NOT coalesce(CASE WHEN json_valid(k.metadata) THEN
             k.status='error' AND k.tool_name='bash' AND k.duration_ms>=0
             AND json_extract(k.metadata,'$.native_process_exit.trace_id')=k.id
             AND json_extract(k.metadata,'$.native_process_exit.risk')='low'
             AND json_type(k.metadata,'$.native_process_exit.code')='integer'
             AND json_extract(k.metadata,'$.native_process_exit.code') BETWEEN 1 AND 255
             AND json_type(k.metadata,'$.native_process_exit.duration_ms')='integer'
             AND json_extract(k.metadata,'$.native_process_exit.duration_ms')>=0
             AND ((json_extract(k.metadata,'$.native_process_exit.unreceipted_root')=?2
                   AND NOT EXISTS (SELECT 1 FROM tool_recovery_call_links WHERE tool_call_id=k.id))
               OR EXISTS (SELECT 1 FROM tool_recovery_call_links l JOIN side_effect_receipts r ON r.id=l.receipt_id
                 WHERE l.tool_call_id=k.id AND r.objective_id=?3 AND r.status='reconciled')) END,0))",
    )
    .bind(&session)
    .bind(&root)
    .bind(&objective)
    .fetch_one(&mut *tx)
    .await?;
    if uncertain {
        return Ok(None);
    }
    if crate::session_executor_alive(&session) != Some(false) {
        return Ok(None);
    }
    let state = ThinState {
        failure_signature: Some("provider_failed".into()),
        ..ThinState::ended(reason, "本会话路由失败记录")
    };
    if write_model_failure(&mut tx, &session, &root, &state).await? == 0 {
        return Ok(None);
    }
    write_turn(&mut *tx, &root, &state).await?;
    close_in_tx(&mut tx, &objective, &state).await?;
    tx.commit().await?;
    super::turn_view::changed(&session);
    if let Err(error) =
        crate::commands::pm_runtime::worker_transition(db, &session, "failed", state.reason.as_deref()).await
    {
        tracing::warn!("failed to report thin timeout to project manager: {error}");
    }
    Ok(Some((root, objective)))
}

/// A stopped turn is settled for execution but still owns its local result.
/// Select its exact owner at the point of mutation, never a session-wide flag.
/// Stores predating thin turns have no such ownership projection.
pub(crate) async fn stopped_owner_query(
    db: &mut sqlx::SqliteConnection,
) -> sqlx::Result<&'static str> {
    let has_binding: bool = sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM pragma_table_info('thin_session_state')
                  WHERE name IN ('session_id','state','failure_signature'))=3
            AND (SELECT COUNT(*) FROM pragma_table_info('chat_turn_state')
                  WHERE name IN ('session_id','root_turn_id','objective_id'))=3
            AND (SELECT COUNT(*) FROM pragma_table_info('objectives')
                  WHERE name IN ('id','session_id','status','root_turn_id','resume_cursor'))=5",
    )
    .fetch_one(db)
    .await?;
    if !has_binding {
        return Ok(
            "SELECT NULL AS objective_id, NULL AS session_id, NULL AS root, NULL AS cursor WHERE 0",
        );
    }
    // Directory conflicts can end a resumed wait without changing the
    // objective status. A retired restart can still own the stopped files.
    // A newer turn releases this protection, even in the same session.
    Ok("SELECT o.id AS objective_id, o.session_id, o.root_turn_id AS root, t.root_turn_id AS cursor
          FROM objectives o
          JOIN thin_session_state s ON s.session_id=o.session_id
          JOIN chat_turn_state t ON t.session_id=o.session_id AND t.objective_id=o.id
         WHERE o.status IN ('active','waiting_system','legacy_orphan')
           AND s.state='ended' AND s.failure_signature='round_stopped'
           AND t.root_turn_id=COALESCE(NULLIF(o.resume_cursor,''),o.root_turn_id)
           AND NOT EXISTS (SELECT 1 FROM chat_turn_state newer
                            WHERE newer.session_id=t.session_id AND newer.rowid>t.rowid)")
}

pub(crate) async fn owns_stopped_round(
    db: &mut sqlx::SqliteConnection,
    objective_id: &str,
) -> sqlx::Result<bool> {
    let owners = stopped_owner_query(db).await?;
    sqlx::query_scalar(&format!("SELECT EXISTS(SELECT 1 FROM ({owners}) WHERE objective_id=?)"))
        .bind(objective_id)
        .fetch_one(db)
        .await
}

pub async fn close_objective(db: &SqlitePool, objective_id: &str, state: &ThinState) -> sqlx::Result<()> {
    if state.state != SessionState::Ended || state.failure_signature.as_deref() == Some("round_stopped") {
        return Ok(());
    }
    if has_wakeable_task(&mut *db.acquire().await?, objective_id).await? {
        return Ok(());
    }
    let mut tx = crate::storage::db::begin_write(db).await?;
    close_in_tx(&mut tx, objective_id, state).await?;
    tx.commit().await
}

async fn has_wakeable_task(
    conn: &mut sqlx::SqliteConnection,
    objective_id: &str,
) -> sqlx::Result<bool> {
    // M304/R3：回合结束不等于后台等待结束。仍有可唤醒后台任务时，objective
    // 保持 active，由启动对账或任务收据继续；不得借 legacy_orphan 静默吞掉工作。
    let has_background_tasks: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='background_tasks'",
    ).fetch_one(&mut *conn).await?;
    if has_background_tasks > 0 {
        let has_objective_binding: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pragma_table_info('chat_turn_state') WHERE name='objective_id'",
        ).fetch_one(&mut *conn).await?;
        if has_objective_binding > 0 {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM background_tasks task
                  JOIN chat_turn_state turn ON turn.session_id=task.session_id
                 WHERE turn.objective_id=? AND task.status='running' AND task.wake_state<>'none'",
            ).bind(objective_id).fetch_one(&mut *conn).await?;
            return Ok(waiting > 0);
        }
    }
    Ok(false)
}

async fn close_in_tx(tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>, objective_id: &str, state: &ThinState) -> sqlx::Result<()> {
    let at = now();
    super::objective::transition_objective_in_tx(
        tx, objective_id, "thin_state",
        state.reason.as_deref().unwrap_or("thin_session_ended"), at,
        sqlx::query(
            "UPDATE objectives SET status=?, revision=revision+1,
               failure_code=NULL, failure_signature=NULL, remediation_id=NULL,
               next_observation_at=NULL, completed_at=?, updated_at=?
             WHERE id=? AND status NOT IN ('completed','cancelled','legacy_orphan')",
        ).bind(super::objective::ObjectiveStatus::LegacyOrphan.as_str()).bind(at).bind(at).bind(objective_id),
    ).await?;
    Ok(())
}

#[cfg(test)]
mod settle_tests {
    use super::*;

    #[tokio::test]
    async fn dot030w_unowned_pr_observation_cannot_hold_an_expired_wait() {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        ensure(&db).await.unwrap();
        super::super::thin_derive::ensure_external(&db).await.unwrap();
        sqlx::raw_sql(
            "CREATE TABLE thin_delivery_refs(session_id TEXT PRIMARY KEY, pr_number INTEGER, ceiling TEXT);
             INSERT INTO thin_delivery_refs VALUES ('watch',43,'ThroughMerge');
             INSERT INTO thin_external_observations(session_id,pr_number,ceiling,observed_at)
               VALUES ('watch',42,'ThroughMerge',1);
             INSERT INTO thin_session_state(session_id,state,waiting_for,wake_source,updated_at)
               VALUES ('watch','waiting_wake','PR #42','下次自动检查',1);"
        ).execute(&db).await.unwrap();
        for initialized in [false, true] {
            if initialized {
                sqlx::query("CREATE TABLE background_tasks(session_id TEXT,status TEXT)")
                    .execute(&db).await.unwrap();
            }
            let cover = super::super::background_tasks::wake_source_cover(&db, "watch").await;
            assert_eq!(cover.external_observations, 0);
        }
        assert_eq!(sweep(&db, WAKE_EXPIRY_MS + 2).await.unwrap(), 1);
        assert_eq!(load(&db, "watch").await.unwrap().unwrap().state, SessionState::Ended);
    }

    #[tokio::test]
    async fn dot030w_pr_failure_projects_once_and_cannot_take_over_another_wait() {
        use crate::tools::delivery::{PrObservationChange, PrObservationPhase};
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        ensure(&db).await.unwrap();
        sqlx::raw_sql(
            "INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode)
               VALUES ('s','synthetic','/synthetic','model',1,1,'thin');
             INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('root','s','user','merge',1);
             INSERT INTO objectives(id,kind,session_id,root_turn_id,revision,status,decision_type,domain,requested_acceptance,created_at,updated_at)
               VALUES ('o','delivery','s','root',3,'active','continue','delivery','merged',1,1);
             INSERT INTO chat_turn_state(root_turn_id,session_id,objective_id,phase,status,recent_activity_kind,terminal_reason,started_at,updated_at)
               VALUES ('root','s','o','recovering','waiting','tool_recovery_waiting','thin_pr_observation',1,1);
             INSERT INTO thin_session_state(session_id,state,consecutive_failures,failure_signature,updated_at)
               VALUES ('s','running',2,'old',1);"
        ).execute(&db).await.unwrap();
        let mut change = PrObservationChange {
            phase: PrObservationPhase::Waiting, session_id: "s".into(), root_turn_id: "root".into(),
            objective_id: "o".into(), revision: 3, at: 2, run_id: "run".into(), event_id: "event".into(),
            message_id: "answer".into(), digest: "digest".into(), reason: "PR #42".into(),
        };
        let mut tx = crate::storage::db::begin_write(&db).await.unwrap();
        project_pr_observation_in_tx(&mut tx, &change).await.unwrap();
        tx.commit().await.unwrap();
        let waiting = load(&db, "s").await.unwrap().unwrap();
        assert_eq!(waiting.state, SessionState::WaitingWake);
        assert_eq!((waiting.consecutive_failures, waiting.failure_signature), (0, None));
        assert!(waiting.wake_source.is_some() && waiting.question.is_none());
        change.phase = PrObservationPhase::Failed;
        change.reason = "PR #42 检查失败".into();
        change.at = 3;
        let mut tx = crate::storage::db::begin_write(&db).await.unwrap();
        sqlx::query("UPDATE chat_turn_state SET recent_activity_kind='permission_wait'")
            .execute(&mut *tx).await.unwrap();
        assert!(project_pr_observation_in_tx(&mut tx, &change).await.is_err());
        tx.rollback().await.unwrap();
        let mut tx = crate::storage::db::begin_write(&db).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('answer','s','assistant','failed',3)")
            .execute(&mut *tx).await.unwrap();
        let ended = project_pr_observation_in_tx(&mut tx, &change).await.unwrap();
        assert_eq!(worker_outcome_status(ended.reason.as_deref(), ended.failure_signature.as_deref(), ended.consecutive_failures), "failed");
        assert!(project_pr_observation_in_tx(&mut tx, &change).await.is_err());
        tx.commit().await.unwrap();
        let receipt: (String, String, i64, Option<String>) = sqlx::query_as(
            "SELECT status,visible_final_message_id,terminal_revision,next_action FROM chat_turn_state WHERE root_turn_id='root'"
        ).fetch_one(&db).await.unwrap();
        assert_eq!(receipt, ("failed".into(), "answer".into(), 4, None));
        assert_eq!(load(&db, "s").await.unwrap().unwrap(), ended);
    }

    #[tokio::test]
    async fn m306b_thin_terminal_event_records_previous_status_and_is_atomic() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("m306b.db").display());
        let db = crate::storage::db::connect(&url).await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('m306b','synthetic','/synthetic','model',1,1,'thin')").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO objectives(id,kind,session_id,status,decision_type,domain,requested_acceptance,created_at,updated_at) VALUES ('m306b-objective','informational','m306b','active','continue','chat','informational_answer',1,1)").execute(&db).await.unwrap();
        let ended = ThinState::ended("synthetic completion", "synthetic receipt");
        sqlx::query("CREATE TRIGGER m306b_reject_event BEFORE INSERT ON objective_events BEGIN SELECT RAISE(ABORT, 'synthetic event write failure'); END").execute(&db).await.unwrap();
        assert!(close_objective(&db, "m306b-objective", &ended).await.is_err());
        let before: (String, i64) = sqlx::query_as("SELECT status,revision FROM objectives WHERE id='m306b-objective'").fetch_one(&db).await.unwrap();
        assert_eq!(before.0, "active");
        sqlx::query("DROP TRIGGER m306b_reject_event").execute(&db).await.unwrap();
        close_objective(&db, "m306b-objective", &ended).await.unwrap();
        close_objective(&db, "m306b-objective", &ended).await.unwrap();
        let events: Vec<(String, String, i64, String)> = sqlx::query_as("SELECT event_type,status,revision,detail_json FROM objective_events WHERE objective_id='m306b-objective'").fetch_all(&db).await.unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!((&*events[0].0, &*events[0].1, events[0].2), ("status_transition", "legacy_orphan", before.1 + 1));
        let detail: serde_json::Value = serde_json::from_str(&events[0].3).unwrap();
        assert_eq!(detail["actor"], "thin_state");
        assert_eq!(detail["reason"], "synthetic completion");
        assert_eq!(detail["previous_status"], "active");
    }

    #[tokio::test]
    async fn m231_uncovered_wait_is_rejected_and_contention_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("m231.db").display());
        let db = crate::storage::db::connect(&url).await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('m231','synthetic','/synthetic','model',1,1,'thin')").execute(&db).await.unwrap();
        let uncovered = ThinState { state: SessionState::WaitingWake, waiting_for: Some("本地数据库".into()), wake_source: Some("invented source".into()), ..ThinState::running() };
        save(&db, "m231", &uncovered).await.unwrap();
        let projected = super::super::thin_derive::refresh(&db, "m231").await.unwrap();
        assert_eq!(projected.state, SessionState::Ended);
        assert!(projected.wake_source.is_none());
        assert!(projected.question.is_none());
        assert_eq!(load(&db, "m231").await.unwrap().unwrap().state, SessionState::WaitingWake, "projection must not rewrite legacy state");
        // Exhaust the step's actual write budget on a second connection. The
        // handoff must survive another exhausted acquisition of its own.
        let contended = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1)
            .connect_with(url.parse::<sqlx::sqlite::SqliteConnectOptions>().unwrap()
                .busy_timeout(std::time::Duration::from_millis(5))).await.unwrap();
        crate::commands::queued_delivery::ensure_schema(&db).await.unwrap();
        let holder = db.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let err = crate::storage::db::begin_write(&contended).await.unwrap_err();
        let text = err.to_string();
        let recovery = settle_error(&contended, "m231", "m231-root", &text);
        tokio::pin!(recovery);
        assert!(tokio::time::timeout(std::time::Duration::from_millis(600), &mut recovery).await.is_err());
        assert_ne!(load(&db, "m231").await.unwrap().unwrap().state, SessionState::Ended);
        holder.commit().await.unwrap();
        let state = tokio::time::timeout(std::time::Duration::from_secs(5), recovery).await.unwrap().unwrap();
        assert_eq!(state.state, SessionState::WaitingWake, "a busy database is not a terminal result");
        assert!(state.question.is_none());
        assert!(state.reason.as_deref().unwrap().contains("本地数据库"));
        assert!(super::super::background_tasks::wake_source_cover(&db, "m231").await.is_covered());
        let queued = crate::commands::queued_delivery::claim_next(&db, "m231").await.unwrap().unwrap();
        assert_eq!(queued.client_message_id, "local-store-retry:m231-root");
        assert_eq!(queued.session_id, "m231");
        let stopped = ThinState::ended("cancelled：用户停止", "本会话记录");
        save(&db, "m231", &stopped).await.unwrap();
        let state = settle_error(&db, "m231", "m231-root", "database is locked").await.unwrap();
        assert_eq!(state, load(&db, "m231").await.unwrap().unwrap());
        assert_eq!(state.reason, stopped.reason);
        db.close().await;
    }


    async fn db() -> SqlitePool {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql(
            "CREATE TABLE chat_turn_state (
               root_turn_id TEXT PRIMARY KEY, revision INTEGER NOT NULL DEFAULT 0,
               phase TEXT, status TEXT, recent_activity_kind TEXT,
               recent_activity_label TEXT, waiting_reason TEXT, updated_at INTEGER,
               completed_at INTEGER, terminal_revision INTEGER, terminal_reason TEXT, session_id TEXT);
             CREATE TABLE objectives (id TEXT PRIMARY KEY, status TEXT NOT NULL, decision_type TEXT,
               requires_user_action INTEGER, attention_request_json TEXT, failure_code TEXT,
               failure_signature TEXT, remediation_id TEXT, next_observation_at INTEGER,
               completed_at INTEGER, updated_at INTEGER);
             CREATE TABLE messages (id TEXT PRIMARY KEY, session_id TEXT, role TEXT, content TEXT, created_at INTEGER);
             INSERT INTO chat_turn_state (root_turn_id, session_id) VALUES ('root-1','s-1');
             INSERT INTO objectives (id,status) VALUES ('o-1','active');",
        ).execute(&db).await.unwrap();
        db
    }

    #[tokio::test]
    async fn resume_after_tool_exhaustion_does_not_start_a_new_turn() {
        let db = db().await;
        sqlx::query("UPDATE chat_turn_state SET status='failed_internal',terminal_reason='model_output_incomplete' WHERE root_turn_id='root-1'").execute(&db).await.unwrap();
        let state = settle_outcome(&db, "s-1", "root-1", false, false, "", "FailedInternal", None).await.unwrap();
        assert_eq!(state.state, SessionState::Ended);
        let reason: String = sqlx::query_scalar("SELECT terminal_reason FROM chat_turn_state WHERE root_turn_id='root-1'").fetch_one(&db).await.unwrap();
        assert_eq!(reason, "model_output_incomplete");
    }

    #[tokio::test]
    async fn m333_unrenewable_timeout_ends_with_resume_instruction() {
        let db = db().await;
        sqlx::query("UPDATE chat_turn_state SET status='waiting',terminal_reason='permission_timed_out' WHERE root_turn_id='root-1'").execute(&db).await.unwrap();
        let state = settle_outcome(&db, "s-1", "root-1", false, false, "", "PlatformIncident", None).await.unwrap();
        assert_eq!(state.state, SessionState::Ended);
        let reason = state.reason.unwrap();
        assert!(reason.contains("操作未执行") && reason.contains("重新请求"));
    }

    #[tokio::test]
    async fn m332_expired_permission_preserves_the_original_round() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("permission.db").display());
        let db = crate::storage::db::connect(&url).await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('m179','synthetic','/synthetic','model',1,1,'thin')").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO chat_turn_state(root_turn_id,session_id,status,phase,revision,started_at,updated_at,terminal_reason,waiting_reason) VALUES ('m179-root','m179','waiting','waiting',1,1,1,'permission_channel_closed','系统正在核对权限绑定')").execute(&db).await.unwrap();
        let state = settle_outcome(&db, "m179", "m179-root", false, false, "", "PlatformIncident", None).await.unwrap();
        assert_eq!(state.state, SessionState::Running);
        assert_eq!(state.consecutive_failures, 0);
        assert!(state.question.is_none());
        assert_eq!(crate::agent::retired_schedule_fixture::pending_count(&db, "m179").await, 0);
        let (completed, reason): (Option<i64>, String) = sqlx::query_as("SELECT completed_at, terminal_reason FROM chat_turn_state WHERE root_turn_id='m179-root'").fetch_one(&db).await.unwrap();
        assert!(completed.is_none());
        assert_eq!(reason, "permission_channel_closed");
        db.close().await;
    }

    #[tokio::test]
    async fn m160_delivery_limit_ends_round_without_question() {
        let db = db().await;
        sqlx::query("UPDATE chat_turn_state SET terminal_reason='delivery_pending', waiting_reason='交付仍未完成，改动保留' WHERE root_turn_id='root-1'").execute(&db).await.unwrap();
        let state = settle_outcome(&db, "s-1", "root-1", false, true, "not delivered", "Blocked", None).await.unwrap();
        assert_eq!(state.state, SessionState::Ended);
        assert!(state.question.is_none());
        assert_eq!(state.reason.as_deref(), Some("交付仍未完成，改动保留"));
        assert_eq!(load(&db, "s-1").await.unwrap().unwrap().state, SessionState::Ended);
        close_objective(&db, "o-1", &state).await.unwrap();
        let status: String = sqlx::query_scalar("SELECT status FROM objectives WHERE id='o-1'").fetch_one(&db).await.unwrap();
        assert_eq!(status, "active", "pending delivery must not terminalize the objective");
    }


    #[tokio::test]
    async fn r6_stop_ends_thin_sessions_and_late_errors_cannot_reopen_them() {
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        let store = crate::agent::objective::ObjectiveStore::new(db.clone());
        for mode in ["thin", "legacy"] {
            sqlx::query("INSERT INTO sessions (id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES (?, 'synthetic', '/synthetic', 'model', 1, 1, ?)")
                .bind(mode).bind(mode).execute(&db).await.unwrap();
            if mode == "thin" { save(&db, mode, &ThinState::running()).await.unwrap(); }
            store.request_chat_session_cancel(mode).await.unwrap();
            if mode == "thin" {
                let stopped = load(&db, mode).await.unwrap().unwrap();
                assert_eq!(stopped.state, SessionState::Ended);
                assert_eq!(stopped.reason.as_deref(), Some("cancelled：用户已停止会话"));
                let late = settle_error(&db, mode, "missing-root", "late transport error").await.unwrap();
                assert_eq!(late.state, SessionState::Ended);
                assert_eq!(late.reason, stopped.reason);
                let late_final = settle_final(&db, mode, "missing-root", None).await.unwrap();
                assert_eq!(late_final.reason, stopped.reason);
                save(&db, mode, &ThinState::running()).await.unwrap();
                assert_eq!(load(&db, mode).await.unwrap().unwrap().reason, stopped.reason);
            } else {
                assert!(load(&db, mode).await.unwrap().is_none());
            }
            store.consume_chat_session_cancel(mode).await.unwrap();
        }
    }

    #[tokio::test]
    async fn m331_stop_cancels_pending_wakes_in_every_thin_state() {
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        let store = crate::agent::objective::ObjectiveStore::new(db.clone());
        for (id, state) in [("running", SessionState::Running), ("wait", SessionState::WaitingWake), ("user", SessionState::WaitingUser)] {
            sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES (?,'synthetic','/synthetic','model',1,1,'thin')")
                .bind(id).execute(&db).await.unwrap();
            save(&db, id, &ThinState { state, ..ThinState::running() }).await.unwrap();
            sqlx::query("INSERT INTO model_availability_waits(session_id,reason,resume_at_ms,attempts,updated_at) VALUES (?,'用量上限',9999999999000,1,1)")
                .bind(id).execute(&db).await.unwrap();
        }
        for id in ["running", "wait", "user"] {
            store.request_chat_session_cancel(id).await.unwrap();
            store.consume_chat_session_cancel(id).await.unwrap();
            let ended = load(&db, id).await.unwrap().unwrap();
            assert_eq!(ended.state, SessionState::Ended);
            assert_eq!(ended.reason.as_deref(), Some("cancelled：用户已停止会话"));
            assert!(super::super::usage_windows::model_wait::load(&db, id).await.unwrap().is_none(), "{id}");
            if id == "running" {
                assert!(super::super::usage_windows::model_wait::load(&db, "wait").await.unwrap().is_some());
            }
        }
        db.close().await;
    }

    #[tokio::test]
    async fn r6_exact_objective_cancel_ends_thin_state() {
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::query("INSERT INTO sessions (id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('exact','synthetic','/synthetic','model',1,1,'thin')")
            .execute(&db).await.unwrap();
        use crate::agent::objective::{CreateObjective, ObjectiveKind, ObjectiveStore, RecoveryDomain};
        let store = ObjectiveStore::new(db.clone());
        store.create(CreateObjective {
            id: "exact-objective".into(), kind: ObjectiveKind::Informational,
            session_id: Some("exact".into()), root_turn_id: Some("exact-root".into()),
            domain: RecoveryDomain::Chat, requested_acceptance: "answer".into(), created_surface: "synthetic".into(),
        }).await.unwrap();
        sqlx::query("INSERT INTO chat_turn_state (root_turn_id,session_id,objective_id,phase,status,started_at,updated_at) VALUES ('exact-root','exact','exact-objective','working','active',1,1)")
            .execute(&db).await.unwrap();
        save(&db, "exact", &ThinState::running()).await.unwrap();
        store.cancel_chat_exact("exact", "exact-root", "exact-objective").await.unwrap();
        let ended = load(&db, "exact").await.unwrap().unwrap();
        assert_eq!(ended.state, SessionState::Ended);
        assert!(ended.reason.unwrap().contains("cancelled"));
    }

    #[tokio::test]
    async fn r6_cancelled_outcome_is_terminal_not_a_technical_failure() {
        let db = db().await;
        let state = settle_outcome(&db, "s-1", "root-1", false, false, "", "Cancelled", None).await.unwrap();
        assert_eq!(state.state, SessionState::Ended);
        assert!(state.reason.as_deref().unwrap().contains("cancelled"));
        assert_eq!(state.consecutive_failures, 0);
    }

    #[tokio::test]
    async fn thin_final_settlement_writes_only_the_four_state_authority() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}", dir.path().join("thin-final.sqlite").display());
        let db = crate::storage::db::connect(&url).await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('s-1','synthetic','/synthetic','model',1,1,'thin')").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO objectives(id,kind,session_id,root_turn_id,status,decision_type,domain,requested_acceptance,created_at,updated_at) VALUES ('o-1','informational','s-1','root-1','active','continue','chat','informational_answer',1,1)").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO chat_turn_state(root_turn_id,session_id,objective_id,status,phase,revision,started_at,updated_at) VALUES ('root-1','s-1','o-1','working','working',1,1,1)").execute(&db).await.unwrap();
        let state = settle_final(&db, "s-1", "root-1", None).await.unwrap();
        assert_eq!(state.state, SessionState::Ended);
        close_objective(&db, "o-1", &state).await.unwrap();
        let (kind, terminal): (String, Option<String>) = sqlx::query_as(
            "SELECT recent_activity_kind, terminal_reason FROM chat_turn_state WHERE root_turn_id='root-1'")
            .fetch_one(&db).await.unwrap();
        assert_eq!(kind, "thin_ended");
        assert_eq!(terminal.as_deref(), Some("任务已结束"));
        let failure: Option<String> = sqlx::query_scalar("SELECT failure_code FROM objectives WHERE id='o-1'")
            .fetch_one(&db).await.unwrap();
        assert!(failure.is_none(), "thin settlement must not project a legacy failure code");
    }

    #[tokio::test]
    async fn second_and_third_identical_failure_are_visible_and_terminal() {
        let db = db().await;
        let first = settle_error(&db, "s-1", "root-1", "bash exited 1").await.unwrap();
        assert_eq!(first.state, SessionState::Running);
        let second = settle_error(&db, "s-1", "root-1", "bash exited 1").await.unwrap();
        assert_eq!(second.state, SessionState::Running);
        let third = settle_error(&db, "s-1", "root-1", "bash exited 1").await.unwrap();
        assert_eq!(third.state, SessionState::Ended);
        assert!(third.reason.unwrap().contains("bash exited 1"));
        // A fresh admitted turn, rather than a late error, may resume a terminal task.
        save(&db, "s-1", &ThinState::running()).await.unwrap();
        let model = settle_error(&db, "s-1", "root-1", "no endpoints are available: no_model_available").await.unwrap();
        assert_eq!(model.state, SessionState::Ended);
        assert!(model.wake_source.is_none());
    }
}

#[cfg(test)]
mod m197_tests {
    use super::*;

    /// R4：等待标签不允许只有「等唤醒：」这种空原因。
    #[test]
    fn m197_waiting_label_names_the_wait_and_the_wake_time() {
        let labelled = ThinState {
            state: SessionState::WaitingWake,
            waiting_for: Some("PR #900 合并/CI".into()),
            wake_source: Some("系统 PR 监视（≥180s）".into()),
            ..ThinState::running()
        };
        let label = waiting_wake_label(&labelled);
        assert!(label.contains("PR #900"), "{label}");
        assert!(label.contains("≥180s"), "{label}");
        assert!(!label.trim_end().ends_with('：'), "{label}");

        let empty = ThinState {
            state: SessionState::WaitingWake,
            waiting_for: Some("   ".into()),
            wake_source: None,
            ..ThinState::running()
        };
        let label = waiting_wake_label(&empty);
        assert!(label.contains("外部事项"), "{label}");
        assert!(label.contains("下一次检查"), "{label}");
        assert_ne!(label.trim(), "等唤醒：", "empty wait reason must not be projected");
    }
}

/// M210：没有可用模型 = 「等模型可用」，不是「自动重试用尽」。
#[cfg(test)]
mod m210_tests {
    use super::*;

    async fn db() -> SqlitePool {
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('m210','synthetic','/synthetic','model',1,1,'thin')")
            .execute(&db).await.unwrap();
        db
    }

    /// M210/R4：额度上限 + 致命错误 → `waiting_wake`，唤醒落在 resets_at，没有提问。
    // Preserve scenario registry bindings until the governance update lands.
    #[tokio::test]
    async fn m178_wait_has_reason_and_survives_real_process_restart() {
        if let Ok(url) = std::env::var("CODEFACTORY_M326_REOPEN_MODEL_DB") {
            let reopened = crate::storage::db::connect_startup(&url).await.unwrap();
            let state = load(&reopened, "m178").await.unwrap().unwrap();
            assert_eq!(state.state, SessionState::Ended);
            assert!(state.reason.as_deref().unwrap().contains("没有可用模型"));
            assert_eq!(crate::agent::retired_schedule_fixture::pending_count(&reopened, "m178").await, 0);
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite:{}?mode=rwc", dir.path().join("model-ended.db").display());
        let db = crate::storage::db::connect_startup(&url).await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('m178','fixture','/synthetic','fixture',1,1,'thin')").execute(&db).await.unwrap();
        let state = settle_error(&db, "m178", "root", "no_model_available").await.unwrap();
        assert_eq!(state.state, SessionState::Ended);
        db.close().await;
        let child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "agent::thin_state::m210_tests::m178_wait_has_reason_and_survives_real_process_restart", "--nocapture"])
            .env("CODEFACTORY_M326_REOPEN_MODEL_DB", &url)
            .output().await.unwrap();
        assert!(child.status.success(), "{}\n{}", String::from_utf8_lossy(&child.stdout), String::from_utf8_lossy(&child.stderr));
    }

    #[tokio::test]
    async fn m164_model_wait_persists_exact_wake_across_restart() {
        let db = crate::storage::db::connect_startup("sqlite::memory:").await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('m164','fixture','/synthetic','fixture',1,1,'thin')").execute(&db).await.unwrap();
        let unavailable = crate::agent::failover::ModelUnavailable {
            resume_at_ms: Some(now() + 60_000),
            notice: "fixture 模型暂不可用，预计一分钟后恢复。本轮已结束。".into(),
        };
        let state = settle_error(&db, "m164", "root", &unavailable.encode()).await.unwrap();
        assert_eq!(state.state, SessionState::Ended);
        assert_eq!(state.reason.as_deref(), Some(unavailable.notice.as_str()));
        assert!(state.wake_source.is_none());
        assert_eq!(crate::agent::retired_schedule_fixture::pending_count(&db, "m164").await, 0);
    }

    #[tokio::test]
    async fn m326_model_exhaustion_settles_without_scheduling_or_new_user_turn() {
        let db = crate::storage::db::connect_startup("sqlite::memory:").await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('m326-model','Model','/synthetic','fixture',1,1,'thin')").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('m326-root','m326-model','user','你好',2)").execute(&db).await.unwrap();
        let unavailable = crate::agent::failover::ModelUnavailable {
            notice: "fixture 模型额度不足，预计 22:00 恢复。本轮已结束。".into(),
            resume_at_ms: Some(chrono::Utc::now().timestamp_millis() + 60_000),
        };
        let state = settle_error(&db, "m326-model", "m326-root", &unavailable.encode()).await.unwrap();
        assert_eq!(state.state, SessionState::Ended);
        assert_eq!(state.reason.as_deref(), Some(unavailable.notice.as_str()));
        let transcript: Vec<(String, String)> = sqlx::query_as("SELECT role,content FROM messages WHERE session_id='m326-model' ORDER BY created_at").fetch_all(&db).await.unwrap();
        assert_eq!(transcript, vec![("user".into(), "你好".into()), ("assistant".into(), unavailable.notice)]);
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules").fetch_one(&db).await.unwrap();
        assert_eq!(rows, 0);
    }

    #[tokio::test]
    async fn dot027h_bound_thin_wait() {
        use super::super::usage_windows::model_wait;
        let db = db().await;
        use super::super::failover::{ActiveRouteState, EndpointHealthRegistry, RouteCandidate, RouteCandidatePlan};
        let route = ActiveRouteState::from_plan_with_health(RouteCandidatePlan::new(RouteCandidate {
            endpoint_name: "synthetic".into(), model_id: "fixed".into(),
            base_url: "http://127.0.0.1".into(), credential_ref: Some("fixture".into()),
            legacy_inline_api_key: Some("fixture".into()), supports_vision: true,
            api_style: crate::config::settings::ApiStyle::Openai,
        }), EndpointHealthRegistry::new(std::time::Duration::from_secs(60)));
        for reason in ["HTTP 403 forbidden", "unknown", "暂时无法连接", "auth_missing"] {
            let error = route.model_wait_error(reason);
            settle_error(&db, "m210", "m210-root", &error).await.unwrap();
            assert!(model_wait::load(&db, "m210").await.unwrap().unwrap().resume_at_ms.is_none());
        }
        let reset = now() + 900_000;
        let quota = route.model_wait_error(&format!("subscription_quota_cap:{{\"resets_at_ms\":{reset}}}"));
        settle_error(&db, "m210", "m210-root", &quota).await.unwrap();
        assert_eq!(model_wait::load(&db, "m210").await.unwrap().unwrap().resume_at_ms, Some(reset+250));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let (result, _) = tokio::join!(client.get(url).send(), async {
            let (socket, _) = listener.accept().await.unwrap();
            socket.into_std().unwrap().shutdown(std::net::Shutdown::Both).unwrap();
        });
        let failure = super::super::model_transport::classify_adapter_error(result.unwrap_err().into());
        let reason = failure.message();
        for attempt in 1..=13 {
            let before = now();
            let error = route.model_wait_error(&reason);
            let state = settle_error(&db, "m210", "m210-root", &error).await.unwrap();
            let wait = model_wait::load(&db, "m210").await.unwrap();
            if attempt == 13 {
                assert_eq!(state.state, SessionState::Ended);
                assert!(wait.is_none());
            } else {
                assert_eq!(state.state, SessionState::WaitingWake);
                let at = wait.unwrap().resume_at_ms.expect("missing transient deadline");
                let delay = [1,2,5,10,30][(attempt-1).min(4)] * 60_000 + 250;
                assert!((before + delay..=now()+delay).contains(&at));
                let origin = super::super::thin_restart::ResumeOrigin::ModelAvailability;
                assert!(origin.candidates(&db, at-1, |_| false).await.unwrap().is_empty());
                assert_eq!(origin.candidates(&db, at, |_| false).await.unwrap(), ["m210"]);
                assert!(origin.candidates(&db, at, |_| true).await.unwrap().is_empty());
                if attempt == 1 {
                    sqlx::query("INSERT INTO chat_session_cancel_intents(session_id,status,requested_at,updated_at) VALUES('m210','requested',900,900)").execute(&db).await.unwrap();
                    assert!(origin.candidates(&db, at, |_| false).await.unwrap().is_empty());
                    sqlx::query("DELETE FROM chat_session_cancel_intents WHERE session_id='m210'").execute(&db).await.unwrap();
                }
                let count: i64 = sqlx::query_scalar("SELECT attempts FROM model_transient_retries WHERE session_id='m210' AND endpoint='synthetic'").fetch_one(&db).await.unwrap();
                assert_eq!(count, attempt as i64);
            }
        }
    }

    #[tokio::test]
    async fn m210_quota_cap_plus_fatal_ends_without_scheduling() {
        let db = db().await;
        let reset_at = chrono::Utc::now().timestamp_millis() + 14 * 60 * 1000;
        let notice = format!(
            "当前没有可用模型：ChatGPT / gpt-5.5（本窗口额度已到 80% 上限，{} 恢复）；DeepSeek / deepseek-v4-pro（调用失败：HTTP 500 upstream）。系统自动重试/自愈，到点自动继续。",
            chrono::DateTime::from_timestamp_millis(reset_at)
                .unwrap()
                .with_timezone(&chrono_tz::Asia::Shanghai)
                .format("%H:%M")
        );
        let error = super::super::failover::ModelUnavailable {
            resume_at_ms: Some(reset_at),
            notice: notice.clone(),
        }
        .encode();
        let state = settle_error(&db, "m210", "m210-root", &error).await.unwrap();
        assert_eq!(state.state, SessionState::Ended, "{state:?}");
        assert!(state.question.is_none(), "model availability must never ask the user");
        assert_eq!(state.consecutive_failures, 0);
        assert!(state.wake_source.is_none());
        assert_eq!(state.reason.as_deref(), Some(notice.as_str()));
        assert_eq!(crate::agent::retired_schedule_fixture::pending_count(&db, "m210").await, 0);
        assert!(super::super::usage_windows::model_wait::load(&db, "m210").await.unwrap().is_none());
        db.close().await;
    }

    /// M210：模型真正跑出回合后等待结束，不再重挂唤醒。
    #[tokio::test]
    async fn m220_transient_backoff_is_durable_bounded_and_endpoint_scoped() {
        let db = db().await;
        let error = format!("MODEL_UNAVAILABLE:{}", serde_json::json!({
            "resume_at_ms": now() + 60_250,
            "notice": "当前没有可用模型：DeepSeek 连接出错，1 分钟后重试；系统自动重试/自愈",
            "transient_endpoints": ["deepseek"]
        }));
        let unavailable = super::super::failover::ModelUnavailable::parse(&error).unwrap();
        for attempt in 1..=13 {
            let (wait, terminal) = super::super::usage_windows::model_wait::bound_transient(&db, "m210", &error, unavailable.clone()).await.unwrap();
            assert_eq!(terminal, attempt == 13);
            assert_eq!(wait.resume_at_ms.is_none(), terminal);
            let attempts: i64 = sqlx::query_scalar("SELECT attempts FROM model_transient_retries WHERE session_id='m210' AND endpoint='deepseek'")
                .fetch_one(&db).await.unwrap();
            assert_eq!(attempts, attempt);
        }
        assert_eq!(crate::agent::retired_schedule_fixture::pending_count(&db, "m210").await, 0);
        // A successful response resets only that endpoint; another endpoint keeps its budget.
        let unavailable = super::super::failover::ModelUnavailable::parse(&error).unwrap();
        super::super::usage_windows::model_wait::bound_transient(&db, "m210", &error, unavailable.clone()).await.unwrap();
        let other = error.replace("deepseek\"", "other\"");
        super::super::usage_windows::model_wait::bound_transient(&db, "m210", &other, unavailable).await.unwrap();
        super::super::usage_windows::model_wait::clear_transient_endpoint(&db, "m210", "deepseek").await.unwrap();
        let remaining: Vec<String> = sqlx::query_scalar("SELECT endpoint FROM model_transient_retries WHERE session_id='m210'").fetch_all(&db).await.unwrap();
        assert_eq!(remaining, vec!["other"]);
        // A quota reset can beat a later transient backoff, but not the first retry.
        let mixed = format!("MODEL_UNAVAILABLE:{}", serde_json::json!({
            "resume_at_ms": now() + 60_250, "notice": "ChatGPT 已达上限；DeepSeek 连接出错，1 分钟后重试",
            "transient_endpoints": ["other"], "restriction_resume_at_ms": now() + 90_000
        }));
        let before = now();
        let (wait, terminal) = super::super::usage_windows::model_wait::bound_transient(&db, "m210", &mixed, super::super::failover::ModelUnavailable::parse(&mixed).unwrap()).await.unwrap();
        assert!(!terminal);
        assert!((before + 89_000..=now() + 90_000).contains(&wait.resume_at_ms.unwrap()));
    }

    /// M234/T3：冷却跳过这条新路径同样计入 M220 的 12 次上限，超限后是
    /// **明确失败**（说清试过什么），而不是继续挂着等。
    #[tokio::test]
    async fn m234_cooldown_wait_counts_toward_the_transient_cap() {
        let db = db().await;
        let cooldown_end = now() + 120_000;
        let error = format!("MODEL_UNAVAILABLE:{}", serde_json::json!({
            "resume_at_ms": cooldown_end + 250,
            "notice": "当前没有可用模型：ChatGPT 连接出错，2 分钟后重试；系统自动重试/自愈，届时自动继续。",
            "transient_endpoints": ["chatgpt"],
            "restriction_resume_at_ms": serde_json::Value::Null,
            "transient_not_before_ms": cooldown_end,
        }));
        for attempt in 1..=12 {
            let unavailable = super::super::failover::ModelUnavailable::parse(&error).unwrap();
            let (wait, terminal) = super::super::usage_windows::model_wait::bound_transient(&db, "m234", &error, unavailable).await.unwrap();
            assert!(!terminal, "attempt {attempt} must keep retrying: {wait:?}");
            let at = wait.resume_at_ms.unwrap();
            assert!(at >= cooldown_end, "attempt {attempt} must not wake inside the cooldown: {wait:?}");
            assert!(wait.notice.contains("分钟后重试"), "{wait:?}");
            assert!(!wait.notice.contains("，1 分钟后重试（第 1 次）") || cooldown_end <= now(), "the retry time must match the real wake: {wait:?}");
        }
        let unavailable = super::super::failover::ModelUnavailable::parse(&error).unwrap();
        let (wait, terminal) = super::super::usage_windows::model_wait::bound_transient(&db, "m234", &error, unavailable).await.unwrap();
        assert!(terminal, "more than 12 transient failures must end the wait: {wait:?}");
        assert!(wait.notice.contains("ChatGPT") && wait.notice.contains("12 次"), "{wait:?}");
        assert!(wait.notice.contains("12 次仍连接失败"), "an explicit failure must say what was tried: {wait:?}");
        assert!(wait.resume_at_ms.is_none(), "a terminal wait schedules nothing: {wait:?}");
    }

    #[tokio::test]
    async fn m220_transient_budget_survives_database_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("retry.db").display());
        let error = format!("MODEL_UNAVAILABLE:{}", serde_json::json!({
            "resume_at_ms": now() + 60_250, "notice": "DeepSeek 连接出错，1 分钟后重试",
            "transient_endpoints": ["deepseek"]
        }));
        for minutes in [1, 2, 5] {
            let db = crate::storage::db::connect(&url).await.unwrap();
            let before = now();
            let (wait, terminal) = super::super::usage_windows::model_wait::bound_transient(&db, "restart", &error, super::super::failover::ModelUnavailable::parse(&error).unwrap()).await.unwrap();
            assert!(!terminal);
            assert!(wait.resume_at_ms.unwrap() >= before + minutes * 60_000);
            assert!(wait.notice.contains(&format!("{minutes} 分钟后重试")));
            db.close().await;
        }
    }

    #[tokio::test]
    async fn m252_workspace_busy_is_bounded_system_wait() {
        let db = db().await;
        let error = "MANAGED_WORKSPACE_UNAVAILABLE: repository workspace allocation is owned by another live process";
        for attempt in 1..=3 {
            let state = settle_error(&db, "s-1", "root-1", error).await.unwrap();
            assert_eq!(state.consecutive_failures, attempt);
            assert_eq!(state.state, SessionState::Ended);
            assert!(state.question.is_none());
            assert!(state.reason.as_deref().unwrap().contains(if attempt < 3 { "工作区" } else { "用户消息" }));
            assert!(!state.reason.as_deref().unwrap().contains("凭据"));
            let pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE session_id='s-1' AND status='pending' AND id LIKE 'workspace-retry-%'")
                .fetch_one(&db).await.unwrap();
            assert_eq!(pending, 0, "actual failures are counted without scheduling retries");
        }
    }

    #[tokio::test]
    async fn m210_successful_turn_does_not_rearm_model_wait() {
        let db = db().await;
        let error = super::super::failover::ModelUnavailable {
            resume_at_ms: Some(chrono::Utc::now().timestamp_millis() + 60_000),
            notice: "当前没有可用模型：DeepSeek / deepseek-v4-pro（调用失败：HTTP 500）。".into(),
        }
        .encode();
        let failed = settle_error(&db, "m210", "m210-root", &error).await.unwrap();
        assert_eq!(failed.state, SessionState::Ended);
        assert!(super::super::usage_windows::model_wait::load(&db, "m210").await.unwrap().is_none());
        save(&db, "m210", &ThinState::running()).await.unwrap();
        let state = settle_outcome(&db, "m210", "m210-root", true, false, "任务已完成并交付。", "FinalAnswer", None)
            .await
            .unwrap();
        assert!(state.question.is_none(), "{state:?}");
        assert!(
            super::super::usage_windows::model_wait::load(&db, "m210").await.unwrap().is_none(),
            "a real answer means the model is available again"
        );
        // 等待清掉之后不得再挂模型唤醒：否则「已可用」的会话会被反复叫醒。
        crate::agent::thin_derive::refresh(&db, "m210").await.unwrap();
        let pending: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM wakeup_schedules WHERE session_id='m210' AND status='pending' AND id LIKE 'model-availability-%'",
        ).fetch_one(&db).await.unwrap();
        assert_eq!(pending, 0);
        db.close().await;
    }
}
