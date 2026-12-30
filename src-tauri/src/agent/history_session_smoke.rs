// SPDX-License-Identifier: Apache-2.0
//! Cross-process executable smoke for historical chat continuation and stop.
//!
//! Every phase is a fresh copy of the formal desktop executable. The fixture
//! uses the production SQLite schema, atomic chat admission, Objective router,
//! durable session cancellation fence, and restart reconciliation.

use super::objective::{
    current_process_instance, CreateObjective, DecisionRouter, ObjectiveKind, ObjectiveSnapshot,
    ObjectiveStore, RecoveryDomain, RouteSignal, OBJECTIVE_INCIDENT_CONTROLLER,
    TECHNICAL_RECOVERY_EXHAUSTED,
};
use crate::util::no_window::NoWindow;
use anyhow::{anyhow, bail, Context};
use chrono::Utc;
use sqlx::SqlitePool;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use uuid::Uuid;

mod ownership;
pub(crate) mod restart;
mod schema_matrix;

const CONTINUE_SESSION: &str = "history-continue-session";
const STOP_SESSION: &str = "history-stop-session";
const INCIDENT_SESSION: &str = "history-incident-session";
const ABANDONED_SESSION: &str = "history-abandoned-session";
const ORIGINAL_INSTRUCTION: &str =
    "实现一个长任务并验证结果；遇到可恢复故障或应用重启时由系统自动恢复，不要等待人工参与。";
const HISTORY_PADDING: i64 = 12;
const STOP_OBJECTIVE_COUNT: i64 = 3;

async fn ensure_session(pool: &SqlitePool, session_id: &str, title: &str) -> anyhow::Result<()> {
    let now = Utc::now().timestamp_millis();
    sqlx::query(
        "INSERT OR IGNORE INTO sessions
         (id, title, cwd, model_id, endpoint_id, model_policy,
          permission_mode, created_at, updated_at)
         VALUES (?, ?, ?, 'smoke-model', 'smoke-endpoint',
                 'fixed', 'trusted', ?, ?)",
    )
    .bind(session_id)
    .bind(title)
    .bind(std::env::temp_dir().to_string_lossy().as_ref())
    .bind(now)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

async fn route_waiting(
    store: &ObjectiveStore,
    objective: &ObjectiveSnapshot,
    failure_code: &str,
) -> anyhow::Result<ObjectiveSnapshot> {
    let decision = DecisionRouter::route(
        objective,
        RouteSignal::TechnicalFailure {
            domain: RecoveryDomain::Chat,
            failure_code: failure_code.into(),
            failure_signature: format!("{}:{failure_code}", objective.id),
            next_observation_at: Utc::now().timestamp_millis() - 1,
            resume_cursor: objective.root_turn_id.clone(),
        },
    )?;
    store.apply_decision(objective.revision, decision).await
}

async fn seed_continue_session(pool: &SqlitePool) -> anyhow::Result<()> {
    ensure_session(pool, CONTINUE_SESSION, "Historical continue smoke").await?;
    let admission = crate::commands::chat::admit_headless_chat_turn(
        pool,
        CONTINUE_SESSION,
        ORIGINAL_INSTRUCTION,
    )
    .await
    .map_err(|error| anyhow!(error.to_string()))?;
    if admission.objective.kind != ObjectiveKind::LocalMutation {
        bail!("historical prompt did not admit a local-mutation Objective");
    }
    let store = ObjectiveStore::new(pool.clone());
    route_waiting(&store, &admission.objective, "historical_recoverable_wait").await?;

    let base = Utc::now().timestamp_millis();
    for index in 0..HISTORY_PADDING {
        sqlx::query(
            "INSERT INTO messages (id, session_id, role, content, created_at)
             VALUES (?, ?, 'assistant', ?, ?)",
        )
        .bind(format!("history-padding-{index}"))
        .bind(CONTINUE_SESSION)
        .bind(format!("历史状态记录 {index}"))
        .bind(base + index + 1)
        .execute(pool)
        .await?;
    }
    Ok(())
}

async fn add_stop_objective(
    pool: &SqlitePool,
    store: &ObjectiveStore,
    ordinal: i64,
    projected: bool,
) -> anyhow::Result<()> {
    let now = Utc::now().timestamp_millis() + ordinal;
    let root_turn_id = format!("stop-root-{ordinal}");
    let objective = store
        .create(CreateObjective {
            id: format!("stop-objective-{ordinal}"),
            kind: ObjectiveKind::LocalMutation,
            session_id: Some(STOP_SESSION.into()),
            root_turn_id: Some(root_turn_id.clone()),
            domain: RecoveryDomain::Chat,
            requested_acceptance: "validated_change".into(),
            created_surface: "history_session_smoke".into(),
        })
        .await?;

    sqlx::query(
        "INSERT INTO messages (id, session_id, role, content, created_at)
         VALUES (?, ?, 'user', ?, ?)",
    )
    .bind(&root_turn_id)
    .bind(STOP_SESSION)
    .bind(format!("停止场景任务 {ordinal}"))
    .bind(now)
    .execute(pool)
    .await?;

    if projected {
        let segment_id = format!("stop-segment-{ordinal}");
        sqlx::query(
            "INSERT INTO chat_task_segments
             (id, session_id, ordinal, title, status, goal_root_turn_id,
              previous_segment_id, created_at, updated_at)
             VALUES (?, ?, ?, ?, 'active', ?, NULL, ?, ?)",
        )
        .bind(&segment_id)
        .bind(STOP_SESSION)
        .bind(ordinal)
        .bind(format!("Stop segment {ordinal}"))
        .bind(&root_turn_id)
        .bind(now)
        .bind(now)
        .execute(pool)
        .await?;
        sqlx::query(
            "INSERT INTO chat_turn_state
             (root_turn_id, session_id, task_segment_id, revision, phase, status,
              started_at, updated_at, recent_activity_kind, recent_activity_label,
              objective_id)
             VALUES (?, ?, ?, 1, 'recovering', 'active', ?, ?,
                     'system_recovery', '正在恢复', ?)",
        )
        .bind(&root_turn_id)
        .bind(STOP_SESSION)
        .bind(&segment_id)
        .bind(now)
        .bind(now)
        .bind(&objective.id)
        .execute(pool)
        .await?;
    }
    route_waiting(store, &objective, &format!("stop_wait_{ordinal}")).await?;
    Ok(())
}

async fn seed_stop_session(pool: &SqlitePool) -> anyhow::Result<()> {
    ensure_session(pool, STOP_SESSION, "Historical stop smoke").await?;
    let admission = crate::commands::chat::admit_headless_chat_turn(
        pool,
        STOP_SESSION,
        "执行一个会跨重启恢复的任务",
    )
    .await
    .map_err(|error| anyhow!(error.to_string()))?;
    let store = ObjectiveStore::new(pool.clone());
    route_waiting(&store, &admission.objective, "stop_wait_1").await?;
    add_stop_objective(pool, &store, 2, true).await?;
    // Deliberately omit the UI projection for the third Objective. Session
    // stop must be owned by durable Objective state, not the loaded page.
    add_stop_objective(pool, &store, 3, false).await?;
    Ok(())
}

async fn seed_incident_session(pool: &SqlitePool) -> anyhow::Result<()> {
    ensure_session(pool, INCIDENT_SESSION, "Recovery incident smoke").await?;
    let admission = crate::commands::chat::admit_headless_chat_turn(
        pool,
        INCIDENT_SESSION,
        "执行只读仓库审计并在恢复耗尽时明确交还控制权",
    )
    .await
    .map_err(|error| anyhow!(error.to_string()))?;
    let now = Utc::now().timestamp_millis();
    let assistant_id = "history-incident-assistant";
    sqlx::query(
        "INSERT INTO messages (id, session_id, role, content, created_at)
         VALUES (?, ?, 'assistant', '当前结论已保留。', ?)",
    )
    .bind(assistant_id)
    .bind(INCIDENT_SESSION)
    .bind(now)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO tool_calls
         (id, message_id, tool_name, arguments, result, status, created_at,
          objective_id)
         VALUES ('history-incident-tool', ?, 'bash', ?,
                 'external_state_uncertain', 'waiting', ?, ?)",
    )
    .bind(assistant_id)
    .bind(r#"{"command":"set -euo pipefail; git diff --check; git status --short"}"#)
    .bind(now)
    .bind(&admission.objective.id)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO side_effect_receipts
         (id, objective_id, revision, action_fingerprint, idempotency_key,
          status, created_at, observed_at)
         VALUES ('history-incident-unknown-receipt', ?, ?,
                 'sha256:historical-unknown', 'sha256:historical-unknown-key',
                 'unknown', ?, ?)",
    )
    .bind(&admission.objective.id)
    .bind(admission.objective.revision)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await?;

    // Releases before #553 opened this incident when system recovery hit its
    // ceiling and then parked on it, unactionable, until a capability bump that
    // never came. Real databases still carry rows like this, so the fixture
    // seeds one and the ceiling assertion below proves the product resolves it
    // instead of leaving it open.
    sqlx::query(
        "INSERT INTO objective_incidents
         (id, objective_id, status, failure_code, owner, domain,
          blocked_capability_revision, opened_at, updated_at)
         VALUES ('history-incident-legacy', ?, 'open', ?, ?, 'chat', 0, ?, ?)",
    )
    .bind(&admission.objective.id)
    .bind(TECHNICAL_RECOVERY_EXHAUSTED)
    .bind(OBJECTIVE_INCIDENT_CONTROLLER)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await?;

    let store = ObjectiveStore::new(pool.clone());
    let mut current = admission.objective;
    for _ in 0..32 {
        if current.failure_code.as_deref() == Some("technical_recovery_exhausted") {
            break;
        }
        current = route_waiting(&store, &current, "external_state_uncertain").await?;
        if current.failure_code.as_deref() == Some("technical_recovery_exhausted") {
            break;
        }
        if current.status.as_str() == "waiting_system" {
            // A repeating signature is scheduled with a growing backoff, so the
            // real supervisor would sit out minutes between these rounds. This
            // smoke is asserting convergence semantics, not wall-clock
            // scheduling, so stand in for that wait rather than weakening the
            // "claims exactly once per round" invariant below.
            sqlx::query(
                "UPDATE objective_remediations SET next_observation_at=?
                 WHERE objective_id=? AND status IN ('queued','waiting')",
            )
            .bind(chrono::Utc::now().timestamp_millis() - 1)
            .bind(&current.id)
            .execute(pool)
            .await?;
            let claims = store
                .claim_due_remediations("history-incident-worker", 1, 30_000)
                .await?;
            if claims.len() != 1 {
                bail!("incident recovery round did not claim exactly once");
            }
            let claim = &claims[0];
            if !store
                .charge_claimed_remediation_attempt(
                    &claim.objective.id,
                    &claim.remediation_id,
                    "history-incident-worker",
                    claim.claim_epoch,
                )
                .await?
            {
                bail!("incident recovery round lost its execution permit");
            }
            current = store
                .get(&current.id)
                .await?
                .context("reload incident objective")?;
        }
    }
    // #553 turned the ceiling into an honest failure terminal instead of a
    // suspended incident. Nothing here is loosened: the objective must still
    // stop by itself and must still refuse user action — it now must also leave
    // nothing queued behind a wake-up that will never arrive, close the incident
    // ledger, and hand the user a readable summary.
    if current.requires_user_action
        || current.status.as_str() != "failed"
        || current.failure_code.as_deref() != Some(TECHNICAL_RECOVERY_EXHAUSTED)
    {
        bail!(
            "production recovery ceiling did not reach the failed terminal: status={}, failure_code={:?}, requires_user_action={}",
            current.status.as_str(),
            current.failure_code,
            current.requires_user_action
        );
    }
    let queued_remediations: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM objective_remediations
         WHERE objective_id=? AND status IN ('queued','waiting','claimed')",
    )
    .bind(&current.id)
    .fetch_one(pool)
    .await?;
    let open_incidents: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM objective_incidents WHERE objective_id=? AND status='open'",
    )
    .bind(&current.id)
    .fetch_one(pool)
    .await?;
    if queued_remediations != 0 || open_incidents != 0 {
        bail!(
            "failed terminal left work behind: queued_remediations={queued_remediations}, open_incidents={open_incidents}"
        );
    }
    let summary: Option<(String, String)> = sqlx::query_as(
        "SELECT message.role, message.content
         FROM chat_turn_state turn
         JOIN messages message ON message.id=turn.visible_final_message_id
         WHERE turn.objective_id=?",
    )
    .bind(&current.id)
    .fetch_optional(pool)
    .await?;
    let (summary_role, summary_text) = summary.ok_or_else(|| {
        anyhow!("failed terminal did not publish a visible failure summary for the user")
    })?;
    if summary_role == "user" {
        bail!("failure summary was recorded as a user message");
    }
    // The summary is shown verbatim, so it must not leak the internal machinery
    // words ("automatic recovery exhausted", "safety limit", "system fault",
    // "capability update", "objective", ...).
    if let Err(leak) = crate::agent::failure_summary::assert_no_internal_vocabulary(&summary_text) {
        bail!("visible failure summary leaks internal vocabulary: {leak}");
    }
    Ok(())
}

/// Replay of the two shapes a 2026-09-08 field report left behind, taken as
/// anonymised structure only — no session id, message text, path or tool
/// argument from the real database appears here.
///
/// 1. An Objective that stopped while `active`, owning no lease, no live
///    remediation and no `next_observation_at`, with a chat turn whose
///    heartbeat is ninety minutes old. Nothing claims it, so no poll can see
///    it: the real one sat like this for 83 minutes while the UI said 进行中.
/// 2. An Objective that reached a terminal state still carrying an unsettled
///    side-effect receipt. Production held five of those aged 17 to 20 days,
///    and the only remedy on record was editing the database by hand.
async fn seed_abandoned_session(pool: &SqlitePool) -> anyhow::Result<()> {
    ensure_session(pool, ABANDONED_SESSION, "Abandoned recovery smoke").await?;
    let admission = crate::commands::chat::admit_headless_chat_turn(
        pool,
        ABANDONED_SESSION,
        "继续推进既有长任务，并在系统故障时自行恢复。",
    )
    .await
    .map_err(|error| anyhow!(error.to_string()))?;
    let now = Utc::now().timestamp_millis();
    let stale = now - 90 * 60_000;

    // Nothing owns it and nothing is scheduled to look at it again.
    sqlx::query(
        "UPDATE objectives
         SET lease_owner=NULL, lease_expires_at=NULL, next_observation_at=NULL,
             last_progress_at=?
         WHERE id=?",
    )
    .bind(stale)
    .bind(&admission.objective.id)
    .execute(pool)
    .await?;
    sqlx::query("UPDATE chat_turn_state SET updated_at=? WHERE objective_id=?")
        .bind(stale)
        .bind(&admission.objective.id)
        .execute(pool)
        .await?;

    // A terminal Objective in the same session, still holding an unsettled
    // receipt that no ladder will ever come back for.
    sqlx::query(
        "INSERT INTO objectives
         (id, revision, kind, status, decision_type, domain,
          requested_acceptance, cancellation_provenance, completed_at,
          created_surface, created_at, updated_at)
         VALUES ('history-abandoned-terminal', 1, 'informational', 'cancelled',
                 'cancelled', 'chat', 'informational_answer',
                 'explicit_cancel', ?, 'smoke', ?, ?)",
    )
    .bind(stale)
    .bind(stale)
    .bind(stale)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO side_effect_receipts
         (id, objective_id, revision, action_fingerprint, idempotency_key,
          status, created_at, observed_at)
         VALUES ('history-abandoned-orphan-receipt', 'history-abandoned-terminal',
                 1, 'sha256:abandoned-orphan', 'sha256:abandoned-orphan-key',
                 'unknown', ?, ?)",
    )
    .bind(now - 20 * 24 * 3_600_000)
    .bind(now - 20 * 24 * 3_600_000)
    .execute(pool)
    .await?;
    Ok(())
}

/// A fresh process, a database written by an earlier one: prove the gap is real
/// from here, then prove the sweeps close it.
async fn sweep_abandoned_after_restart(pool: &SqlitePool) -> anyhow::Result<()> {
    let store = ObjectiveStore::new(pool.clone());
    let stalled: String =
        sqlx::query_scalar("SELECT id FROM objectives WHERE session_id=? AND status='active'")
            .bind(ABANDONED_SESSION)
            .fetch_one(pool)
            .await?;

    // The gap itself: the ordinary claim path cannot see this Objective at all.
    let claims = store
        .claim_due_remediation_batch("history-abandoned-probe", 8, 30_000)
        .await?;
    if claims.claims.iter().any(|claim| claim.objective.id == stalled) {
        bail!("fixture is wrong: the stalled Objective was already claimable");
    }

    let reaped = store
        .reap_stalled_active_objectives(super::objective::STALLED_ACTIVE_OBJECTIVE_MS)
        .await?;
    if reaped.len() != 1 || reaped[0].id != stalled {
        bail!(
            "expected exactly the stalled Objective to be reaped, got {:?}",
            reaped.iter().map(|o| o.id.as_str()).collect::<Vec<_>>()
        );
    }
    if reaped[0].failure_code.as_deref() != Some(super::objective::OBJECTIVE_PROGRESS_STALLED) {
        bail!("a reaped Objective must carry the stalled failure code");
    }

    // #553 makes the recovery ceiling a terminal failure, so the incident
    // fixture's unsettled `unknown` receipt now sits on a terminal Objective too
    // — exactly the leak this sweep exists to close. Both orphans must be
    // cancelled, and the sweep must cancel nothing else.
    let swept = store.cancel_receipts_on_terminal_objectives().await?;
    if swept != 2 {
        bail!(
            "expected the abandoned orphan and the failed-terminal receipt to be cancelled, got {swept}"
        );
    }
    let surviving_orphans: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM side_effect_receipts receipt
         JOIN objectives objective ON objective.id=receipt.objective_id
         WHERE receipt.status='unknown'
           AND receipt.id IN ('history-abandoned-orphan-receipt',
                              'history-incident-unknown-receipt')",
    )
    .fetch_one(pool)
    .await?;
    if surviving_orphans != 0 {
        bail!("{surviving_orphans} orphaned receipt(s) survived the terminal sweep");
    }
    // Both sweeps are idempotent: a second pass in the same process changes
    // nothing, which is what makes running them on a timer safe.
    if !store
        .reap_stalled_active_objectives(super::objective::STALLED_ACTIVE_OBJECTIVE_MS)
        .await?
        .is_empty()
        || store.cancel_receipts_on_terminal_objectives().await? != 0
    {
        bail!("sweeps are not idempotent");
    }
    Ok(())
}

/// One more restart: the settlement has to be durable, not a projection that
/// re-opens when the next process hydrates.
async fn verify_abandoned_settled(pool: &SqlitePool) -> anyhow::Result<()> {
    let (status, failure_code, claimable): (String, Option<String>, i64) = sqlx::query_as(
        "SELECT objective.status, objective.failure_code,
                (SELECT COUNT(*) FROM objective_remediations remediation
                 WHERE remediation.objective_id=objective.id
                   AND remediation.status IN ('queued','waiting','claimed'))
         FROM objectives objective
         WHERE objective.session_id=? AND objective.id<>'history-abandoned-terminal'",
    )
    .bind(ABANDONED_SESSION)
    .fetch_one(pool)
    .await?;
    if status == "active" {
        bail!("a swept Objective must not go back to claiming it is running");
    }
    if failure_code.as_deref() != Some(super::objective::OBJECTIVE_PROGRESS_STALLED) {
        bail!("the stall must survive the restart as a named failure");
    }
    if claimable == 0 {
        bail!("a reaped Objective must re-enter the recovery ladder, not merely stop");
    }
    let uncertain: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM side_effect_receipts
         WHERE objective_id='history-abandoned-terminal'
           AND status IN ('started','unknown')",
    )
    .fetch_one(pool)
    .await?;
    if uncertain != 0 {
        bail!("a terminal Objective must stop poisoning its own id across restarts");
    }
    // The E2E-001 baseline, asserted rather than asserted-about: the whole
    // sweep must happen with no one at the keyboard. One seeded user message,
    // and never a second — a recovery that needs someone to type 继续 is the
    // failure this fixture exists to catch.
    let user_messages: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE session_id=? AND role='user'")
            .bind(ABANDONED_SESSION)
            .fetch_one(pool)
            .await?;
    if user_messages != 1 {
        bail!("unattended baseline broken: user message 总数为 {user_messages}, expected 1");
    }
    Ok(())
}

async fn seed(pool: &SqlitePool) -> anyhow::Result<()> {
    // Exhaust the incident fixture before seeding the independent continue/stop
    // Objectives. The recovery claimant is intentionally global, so relying on
    // row ordering after three fixtures exist makes this oracle nondeterministic.
    seed_incident_session(pool).await?;
    seed_continue_session(pool).await?;
    seed_stop_session(pool).await
}

async fn verify_incident_after_restart(pool: &SqlitePool) -> anyhow::Result<()> {
    let row: (
        String,
        i64,
        String,
        Option<i64>,
        Option<i64>,
        Option<i64>,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
        Option<i64>,
        String,
        String,
        String,
        String,
        String,
    ) = sqlx::query_as(
        "SELECT objective.status, objective.revision, turn.status,
                    turn.turn_settled_at, turn.stream_closed_at,
                    turn.terminal_revision, turn.visible_final_message_id,
                    turn.visible_final_kind, turn.next_action,
                    control.status, control.settled_at, tool.status,
                    receipt.status, incident.status, message.role, message.content
             FROM objectives objective
             JOIN chat_turn_state turn ON turn.objective_id=objective.id
             JOIN chat_run_controls control ON control.objective_id=objective.id
             JOIN tool_calls tool ON tool.objective_id=objective.id
             JOIN side_effect_receipts receipt ON receipt.objective_id=objective.id
             JOIN objective_incidents incident ON incident.objective_id=objective.id
             JOIN messages message ON message.id=turn.visible_final_message_id
             WHERE objective.session_id=?",
    )
    .bind(INCIDENT_SESSION)
    .fetch_one(pool)
    .await?;
    // #553: the ceiling is now a terminal failure rather than a suspended
    // incident, so the oracle asserts the failure terminal — the objective has
    // failed, its turn settled on a real final answer, the incident ledger is
    // resolved, and the user got a readable summary. The "never present itself
    // as still running" property is unchanged; it is now asserted as a settled
    // turn instead of a parked one.
    if row.0 != "failed"
        || row.2 != "completed"
        || row.3.is_none()
        || row.4.is_none()
        || row.5 != Some(row.1)
        || row.6.as_deref().map_or(true, str::is_empty)
        || row.7.as_deref() != Some("assistant_final")
        || row.8.is_some()
        || row.9 != "completed"
        || row.10.is_none()
        || row.11 != "blocked"
        || row.12 != "unknown"
        || row.13 != "resolved"
        || row.14 == "user"
    {
        bail!(
            "restarted failed-terminal oracle rejected objective={} revision={} turn={} terminal_revision={:?} final_kind={:?} next_action={:?} run={} tool={} receipt={} incident={} message_role={}",
            row.0,
            row.1,
            row.2,
            row.5,
            row.7,
            row.8,
            row.9,
            row.11,
            row.12,
            row.13,
            row.14,
        );
    }
    if let Err(leak) = crate::agent::failure_summary::assert_no_internal_vocabulary(&row.15) {
        bail!("visible failure summary leaks internal vocabulary: {leak}");
    }
    let claimable: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM objective_remediations remediation
         JOIN objectives objective ON objective.id=remediation.objective_id
         WHERE objective.session_id=?
           AND remediation.status IN ('queued','waiting','claimed')",
    )
    .bind(INCIDENT_SESSION)
    .fetch_one(pool)
    .await?;
    if claimable != 0 {
        bail!("parked incident became claimable after restart");
    }
    Ok(())
}

async fn continue_after_restart(pool: &SqlitePool) -> anyhow::Result<()> {
    let store = ObjectiveStore::new(pool.clone());
    store
        .reconcile_stale_chat_run_controls(&current_process_instance())
        .await?;
    let existing_id: String = sqlx::query_scalar(
        "SELECT id FROM objectives WHERE session_id=? ORDER BY created_at, id LIMIT 1",
    )
    .bind(CONTINUE_SESSION)
    .fetch_one(pool)
    .await?;
    let admission = crate::commands::chat::admit_headless_chat_turn(pool, CONTINUE_SESSION, "继续")
        .await
        .map_err(|error| anyhow!(error.to_string()))?;
    if admission.objective.id != existing_id {
        bail!("historical continue created a second Objective");
    }
    Ok(())
}

async fn verify_continue_after_second_restart(pool: &SqlitePool) -> anyhow::Result<()> {
    let store = ObjectiveStore::new(pool.clone());
    store
        .reconcile_stale_chat_run_controls(&current_process_instance())
        .await?;
    let objective_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM objectives WHERE session_id=?")
            .bind(CONTINUE_SESSION)
            .fetch_one(pool)
            .await?;
    let user_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE session_id=? AND role='user'")
            .bind(CONTINUE_SESSION)
            .fetch_one(pool)
            .await?;
    let bound_turns: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM chat_turn_state turn
         JOIN objectives objective ON objective.id=turn.objective_id
         WHERE turn.session_id=? AND objective.session_id=?",
    )
    .bind(CONTINUE_SESSION)
    .bind(CONTINUE_SESSION)
    .fetch_one(pool)
    .await?;
    let driver_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM chat_turn_state
         WHERE session_id=? AND user_reprompt_driver='system_owned_remediation_open'",
    )
    .bind(CONTINUE_SESSION)
    .fetch_one(pool)
    .await?;
    let padding_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM messages
         WHERE session_id=? AND role='assistant' AND id LIKE 'history-padding-%'",
    )
    .bind(CONTINUE_SESSION)
    .fetch_one(pool)
    .await?;
    if (
        objective_count,
        user_count,
        bound_turns,
        driver_count,
        padding_count,
    ) != (1, 2, 2, 1, HISTORY_PADDING)
    {
        bail!(
            "historical continue oracle rejected {objective_count}/{user_count}/{bound_turns}/{driver_count}/{padding_count}"
        );
    }
    Ok(())
}

async fn request_stop_then_crash(pool: &SqlitePool, state_dir: &Path) -> anyhow::Result<()> {
    let store = ObjectiveStore::new(pool.clone());
    store
        .reconcile_stale_chat_run_controls(&current_process_instance())
        .await?;
    store.request_chat_session_cancel(STOP_SESSION).await?;
    let claims = store
        .claim_due_remediations("history-stop-fenced-worker", 32, 60_000)
        .await?;
    if !claims.is_empty() {
        bail!("durable stop fence allowed remediation claims before consumption");
    }
    std::fs::write(state_dir.join("stop-fence-ready"), b"requested\n")?;
    // The parent hard-kills this worker after observing the durable marker.
    // A normal return here would weaken the restart contract into shutdown.
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

async fn verify_cancelled(pool: &SqlitePool, expect_consumed: usize) -> anyhow::Result<()> {
    let store = ObjectiveStore::new(pool.clone());
    let consumed = store.consume_pending_chat_session_cancellations().await?;
    if consumed != expect_consumed {
        bail!("expected {expect_consumed} pending session stops, consumed {consumed}");
    }
    store
        .reconcile_stale_chat_run_controls(&current_process_instance())
        .await?;
    let claims = store
        .claim_due_remediations("history-stop-restart-worker", 32, 60_000)
        .await?;
    let live: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM objectives
         WHERE session_id=? AND status NOT IN ('completed','cancelled','failed','legacy_orphan')",
    )
    .bind(STOP_SESSION)
    .fetch_one(pool)
    .await?;
    let cancelled: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM objectives
         WHERE session_id=? AND status='cancelled'
           AND cancellation_provenance='explicit_cancel'",
    )
    .bind(STOP_SESSION)
    .fetch_one(pool)
    .await?;
    let intent: String =
        sqlx::query_scalar("SELECT status FROM chat_session_cancel_intents WHERE session_id=?")
            .bind(STOP_SESSION)
            .fetch_one(pool)
            .await?;
    if live != 0 || cancelled != STOP_OBJECTIVE_COUNT || intent != "settled" || !claims.is_empty() {
        bail!(
            "restart cancellation oracle rejected live={live} cancelled={cancelled} intent={intent} claims={}",
            claims.len()
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// M157：回合中途重启的跨进程 liveness
//
// 2026-10-22 一天内四次「正在做」永久卡住都是同一个形状：上一个进程把回合停在
// `running`，重启后的进程既不续跑也不结算，用户看到的是一句永远不动的「正在做」。
// 这些断言是可执行的守门：任何让它们失败的产品改动都意味着该退化回来了。
// ---------------------------------------------------------------------------

const LIVENESS_MIDTURN_SESSION: &str = "liveness-midturn-session";
const LIVENESS_STREAMING_SESSION: &str = "liveness-streaming-session";
const LIVENESS_RUN: &str = "liveness-midturn-run";
const LIVENESS_ROOT_TURN: &str = "liveness-midturn-root";
const LIVENESS_TOOL_MESSAGE: &str = "liveness-midturn-assistant";
const LIVENESS_TOOL: &str = "liveness-midturn-tool";
/// 现场是回合开始 66 秒后重启；这里取远大于心跳宽限的 90 分钟，确保两条扫描
/// （启动无宽限 / 心跳守宽限）都已「该接管」。
const LIVENESS_STALE_AGE_MS: i64 = 90 * 60 * 1_000;

async fn ensure_thin_session(
    pool: &SqlitePool,
    session_id: &str,
    title: &str,
) -> anyhow::Result<()> {
    let now = Utc::now().timestamp_millis();
    sqlx::query(
        "INSERT OR IGNORE INTO sessions
         (id, title, cwd, model_id, endpoint_id, model_policy,
          permission_mode, delivery_mode, created_at, updated_at)
         VALUES (?, ?, ?, 'smoke-model', 'smoke-endpoint',
                 'fixed', 'trusted', 'thin', ?, ?)",
    )
    .bind(session_id)
    .bind(title)
    .bind(std::env::temp_dir().to_string_lossy().as_ref())
    .bind(now)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

/// 播种两处真实旋转下来的现场：
/// 1. 回合中途：用户消息 + 未结算回合 + 在飞工具调用 + 上一进程留下的 live 控制行；
/// 2. 只有 `running` 缓存行、连回合投影都没有的会话（同样会永久卡住）。
async fn seed_liveness_sessions(pool: &SqlitePool) -> anyhow::Result<()> {
    let now = Utc::now().timestamp_millis();
    let stale = now - LIVENESS_STALE_AGE_MS;
    // The parent reaps this worker before starting the restart verifier.
    let owner = current_process_instance();
    ensure_thin_session(pool, LIVENESS_MIDTURN_SESSION, "Liveness mid-turn restart smoke").await?;
    ensure_thin_session(pool, LIVENESS_STREAMING_SESSION, "Liveness streaming restart smoke")
        .await?;
    // 第二种真实现场：模型流式阶段被打断——用户消息在，回合未结算，
    // 上一进程留下 live 控制行，但还没有任何工具调用可结算。
    sqlx::query(
        "INSERT INTO messages(id, session_id, role, content, created_at)
         VALUES ('liveness-streaming-user', ?, 'user', ?, ?)",
    )
    .bind(LIVENESS_STREAMING_SESSION)
    .bind(ORIGINAL_INSTRUCTION)
    .bind(stale)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO chat_turn_state
         (root_turn_id, session_id, task_segment_id, revision, phase, status,
          recent_activity_kind, recent_activity_label, started_at, updated_at)
         VALUES ('liveness-streaming-root', ?, NULL, 1, 'tool_executing', 'active',
                 'thinking', '正在思考', ?, ?)",
    )
    .bind(LIVENESS_STREAMING_SESSION)
    .bind(stale)
    .bind(stale)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO chat_run_controls
         (run_instance_id, session_id, root_turn_id, status,
          created_process_instance, created_at, updated_at)
         VALUES ('liveness-streaming-run', ?, 'liveness-streaming-root', 'active', ?, ?, ?)",
    )
    .bind(LIVENESS_STREAMING_SESSION)
    .bind(&owner)
    .bind(stale)
    .bind(stale)
    .execute(pool)
    .await?;

    sqlx::query(
        "INSERT INTO messages(id, session_id, role, content, created_at)
         VALUES ('liveness-midturn-user', ?, 'user', ?, ?)",
    )
    .bind(LIVENESS_MIDTURN_SESSION)
    .bind(ORIGINAL_INSTRUCTION)
    .bind(stale)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO messages(id, session_id, role, content, created_at)
         VALUES (?, ?, 'assistant', '我先改一下这个文件。', ?)",
    )
    .bind(LIVENESS_TOOL_MESSAGE)
    .bind(LIVENESS_MIDTURN_SESSION)
    .bind(stale)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO chat_turn_state
         (root_turn_id, session_id, task_segment_id, revision, phase, status,
          recent_activity_kind, recent_activity_label, started_at, updated_at)
         VALUES (?, ?, NULL, 1, 'tool_executing', 'active',
                 'tool', '写入文件', ?, ?)",
    )
    .bind(LIVENESS_ROOT_TURN)
    .bind(LIVENESS_MIDTURN_SESSION)
    .bind(stale)
    .bind(stale)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO tool_calls(id, message_id, tool_name, arguments, status, created_at)
         VALUES (?, ?, 'write_file', '{}', 'pending', ?)",
    )
    .bind(LIVENESS_TOOL)
    .bind(LIVENESS_TOOL_MESSAGE)
    .bind(stale)
    .execute(pool)
    .await?;
    // 控制行必须最后播种：它引用回合投影与在飞工具调用。
    sqlx::query(
        "INSERT INTO chat_run_controls
         (run_instance_id, session_id, root_turn_id, status,
          created_process_instance, created_at, updated_at)
         VALUES (?, ?, ?, 'active', ?, ?, ?)",
    )
    .bind(LIVENESS_RUN)
    .bind(LIVENESS_MIDTURN_SESSION)
    .bind(LIVENESS_ROOT_TURN)
    .bind(&owner)
    .bind(stale)
    .bind(stale)
    .execute(pool)
    .await?;

    for session in [LIVENESS_MIDTURN_SESSION, LIVENESS_STREAMING_SESSION] {
        let mut state = super::thin_state::ThinState::running();
        state.updated_at = stale;
        super::thin_state::save(pool, session, &state).await?;
    }

    let running: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM thin_session_state WHERE state='running' AND session_id IN (?,?)",
    )
    .bind(LIVENESS_MIDTURN_SESSION)
    .bind(LIVENESS_STREAMING_SESSION)
    .fetch_one(pool)
    .await?;
    if running != 2 {
        bail!("M157: could not seed two running thin sessions, got {running}");
    }
    Ok(())
}

async fn live_run_control_count(pool: &SqlitePool, session: &str) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT COUNT(*) FROM chat_run_controls
         WHERE session_id=? AND status IN ('active','cancel_requested')",
    )
    .bind(session)
    .fetch_one(pool)
    .await?)
}

/// 第一次「重启」：新进程必须看见被打断的会话，并把上一进程的无主控制行和
/// 在飞工具调用结算掉——但不能把用户的输入丢掉，也不能伪造一个「已完成」。

/// M170：恰好一条可见的中断说明——`role='system'` + `completion_state='turn_notice'`
/// （前端 `MessageList` 只把这个组合渲染进正文）、含「中断」「结果未知」、不含内部词汇。
async fn assert_one_visible_interrupt_notice(
    pool: &SqlitePool,
    session: &str,
) -> anyhow::Result<()> {
    let rows: Vec<(String, Option<String>, String)> = sqlx::query_as(
        "SELECT role, completion_state, content FROM messages \
         WHERE session_id=? AND completion_state='turn_notice'",
    )
    .bind(session)
    .fetch_all(pool)
    .await?;
    if rows.len() != 1 {
        bail!(
            "M170: {session} shows {} interrupt notice(s) to the user; exactly one is required \
             (rows={rows:?})",
            rows.len()
        );
    }
    let (role, state, content) = &rows[0];
    if role != "system" || state.as_deref() != Some("turn_notice") {
        bail!("M170: {session} notice is not a visible runtime notice (role={role}, state={state:?})");
    }
    if !content.contains("中断") || !content.contains("结果未知") {
        bail!("M170: {session} notice does not explain the interruption: {content}");
    }
    for banned in ["thin", "objective", "completion_state", "续跑提示", "{"] {
        if content.contains(banned) {
            bail!("M170: {session} notice leaks internal vocabulary `{banned}`: {content}");
        }
    }
    Ok(())
}

async fn verify_liveness_after_restart(pool: &SqlitePool) -> anyhow::Result<()> {
    super::thin_restart::capture_restart_interruptions(pool).await?;
    // M188: a pre-restart running oracle needs a real current-process owner;
    // durable rows seeded by the exited worker are not execution evidence.
    for session in [LIVENESS_MIDTURN_SESSION, LIVENESS_STREAMING_SESSION] {
        let control = crate::ChatRunControl::pending();
        crate::register_session_executor(session, &control);
        let state = super::thin_derive::refresh(pool, session).await?;
        crate::unregister_session_executor(session, &control);
        if state.state != super::thin_state::SessionState::Running {
            bail!("M187: active turn/tool became {:?} before recovery: {session}", state.state);
        }
    }
    let now = Utc::now().timestamp_millis();
    let startup = super::thin_restart::running_interrupted_by_restart(pool, now, |_| false).await?;
    for session in [LIVENESS_MIDTURN_SESSION, LIVENESS_STREAMING_SESSION] {
        if !startup.iter().any(|candidate| candidate == session) {
            bail!(
                "M157: the restart scan dropped running session {session}, so it would stay \
                 「正在做」forever (startup candidates={startup:?})"
            );
        }
    }
    let heartbeat = super::thin_restart::running_without_executor(
        pool,
        now,
        super::thin_restart::RUNNING_WITHOUT_EXECUTOR_GRACE_MS,
        |_| false,
    )
    .await?;
    for session in [LIVENESS_MIDTURN_SESSION, LIVENESS_STREAMING_SESSION] {
        if !heartbeat.iter().any(|candidate| candidate == session) {
            bail!(
                "M157: the heartbeat scan dropped running session {session} (candidates={heartbeat:?})"
            );
        }
    }

    for session in [LIVENESS_MIDTURN_SESSION, LIVENESS_STREAMING_SESSION] {
        let retired = super::objective_diagnostics::retire_orphan_run_controls(pool, session).await?;
        if retired != 1 {
            bail!(
                "M157: expected exactly one phantom run control to be retired for {session}, \
                 retired={retired}"
            );
        }
        let live = live_run_control_count(pool, session).await?;
        if live != 0 {
            bail!(
                "M157: {session} still holds {live} live run control(s) after restart; \
                 the next user message would queue forever"
            );
        }
    }

    let marked =
        super::thin_restart::mark_interrupted_tool_calls(pool, LIVENESS_MIDTURN_SESSION).await?;
    if marked != 1 {
        bail!("M157: expected the in-flight tool call to be settled as unknown, marked={marked}");
    }
    let still_pending: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM tool_calls tool
         JOIN messages message ON message.id=tool.message_id
         WHERE message.session_id=? AND tool.status IN ('pending','approved')
           AND (tool.result IS NULL OR TRIM(tool.result)='')",
    )
    .bind(LIVENESS_MIDTURN_SESSION)
    .fetch_one(pool)
    .await?;
    if still_pending != 0 {
        bail!("M157: {still_pending} tool call(s) stayed pending across the restart");
    }
    let note: Option<String> =
        sqlx::query_scalar("SELECT error FROM tool_calls WHERE id=?").bind(LIVENESS_TOOL).fetch_one(pool).await?;
    match note.as_deref().map(str::trim) {
        Some(text) if !text.is_empty() => {}
        _ => bail!("M157: the interrupted tool call carries no 「结果未知」note"),
    }

    // M170：续跑除了给模型一句提示，还必须在对话里留下一条**用户看得见**的人话
    // 说明。这里走的是生产同一条落库路径，因此「用户知道上一轮被打断」不再靠真机
    // 人工观察。
    for session in [LIVENESS_MIDTURN_SESSION, LIVENESS_STREAMING_SESSION] {
        let thin = super::thin_state::load(pool, session)
            .await?
            .ok_or_else(|| anyhow!("M170: thin state vanished for {session}"))?;
        let key = format!("thin-restart:{session}:{}", thin.updated_at);
        if !crate::commands::chat::persist_resume_interrupt_notice(pool, session, &key).await? {
            bail!("M170: the restart resume of {session} persisted no interrupt notice");
        }
        // 同一次中断再续跑一次不得出现第二行。
        crate::commands::chat::persist_resume_interrupt_notice(pool, session, &key).await?;
        assert_one_visible_interrupt_notice(pool, session).await?;
    }

    let user_messages: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM messages WHERE session_id=? AND role='user'",
    )
    .bind(LIVENESS_MIDTURN_SESSION)
    .fetch_one(pool)
    .await?;
    if user_messages != 1 {
        bail!("M157: the restart changed the user's message count to {user_messages}");
    }
    let state: Option<String> =
        sqlx::query_scalar("SELECT status FROM chat_turn_state WHERE root_turn_id=?")
            .bind(LIVENESS_ROOT_TURN)
            .fetch_one(pool)
            .await?;
    if state.as_deref() != Some("active") {
        bail!(
            "M157: the restart fabricated a terminal turn ({state:?}); the turn must be resumed, \
             not silently ended"
        );
    }
    let thin = super::thin_state::load(pool, LIVENESS_MIDTURN_SESSION)
        .await?
        .ok_or_else(|| anyhow!("M157: thin state vanished for {LIVENESS_MIDTURN_SESSION}"))?;
    if thin.state != super::thin_state::SessionState::Running {
        bail!(
            "M157: thin state became {:?} while the turn is still open (no answer was written)",
            thin.state
        );
    }
    Ok(())
}

/// 第二次「重启」：结算必须幂等，且宽限期内不能热循环；用户仍然不需要再补一句。
async fn verify_liveness_second_restart(pool: &SqlitePool) -> anyhow::Result<()> {
    let now = Utc::now().timestamp_millis();
    let startup = super::thin_restart::running_interrupted_by_restart(pool, now, |_| false).await?;
    for session in [LIVENESS_MIDTURN_SESSION, LIVENESS_STREAMING_SESSION] {
        if !startup.iter().any(|candidate| candidate == session) {
            bail!(
                "M157: a second restart lost running session {session}; the interrupted turn \
                 became invisible instead of being completed (candidates={startup:?})"
            );
        }
    }
    let heartbeat = super::thin_restart::running_without_executor(
        pool,
        now,
        super::thin_restart::RUNNING_WITHOUT_EXECUTOR_GRACE_MS,
        |_| false,
    )
    .await?;
    if heartbeat.iter().any(|candidate| candidate == LIVENESS_MIDTURN_SESSION) {
        bail!("M157: the just-retired session is re-selected inside the grace window (hot loop)");
    }
    for session in [LIVENESS_MIDTURN_SESSION, LIVENESS_STREAMING_SESSION] {
        let retired = super::objective_diagnostics::retire_orphan_run_controls(pool, session).await?;
        if retired != 0 {
            bail!(
                "M157: run control retirement is not idempotent for {session}, \
                 retired={retired} on the second pass"
            );
        }
    }
    let marked =
        super::thin_restart::mark_interrupted_tool_calls(pool, LIVENESS_MIDTURN_SESSION).await?;
    if marked != 0 {
        bail!("M157: tool interruption marking is not idempotent, marked={marked} on the second pass");
    }
    for session in [LIVENESS_MIDTURN_SESSION, LIVENESS_STREAMING_SESSION] {
        // M170：第二次重启不得再补一条说明（同一次中断只出现一次）。
        assert_one_visible_interrupt_notice(pool, session).await?;
        let user_messages: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE session_id=? AND role='user'")
                .bind(session)
                .fetch_one(pool)
                .await?;
        if user_messages != 1 {
            bail!("M157: {session} ended up with {user_messages} user message(s) after two restarts");
        }
        let live = live_run_control_count(pool, session).await?;
        if live != 0 {
            bail!("M157: {session} still holds {live} live run control(s) after two restarts");
        }
    }
    Ok(())
}

pub(crate) async fn run_worker(state_dir: &Path, phase: &str) -> anyhow::Result<()> {
    let db_url = format!("sqlite:{}", state_dir.join("history-session.db").display());
    let pool = crate::storage::db::connect(&db_url).await?;
    let result = match phase {
        "seed" => seed(&pool).await,
        "verify-incident" | "verify-incident-again" => verify_incident_after_restart(&pool).await,
        "continue" => continue_after_restart(&pool).await,
        "verify-continue" => verify_continue_after_second_restart(&pool).await,
        "stop-request" => request_stop_then_crash(&pool, state_dir).await,
        "verify-stop" => verify_cancelled(&pool, 1).await,
        "verify-stop-again" => verify_cancelled(&pool, 0).await,
        "seed-abandoned" => seed_abandoned_session(&pool).await,
        "seed-liveness" => async {
            seed_liveness_sessions(&pool).await?;
            Box::pin(restart::seed(state_dir)).await
        }
        .await,
        "verify-liveness" => verify_liveness_after_restart(&pool).await,
        "verify-liveness-again" => verify_liveness_second_restart(&pool).await,
        "sweep-abandoned" => sweep_abandoned_after_restart(&pool).await,
        "verify-abandoned" => verify_abandoned_settled(&pool).await,
        _ => bail!("unknown history-session worker phase {phase}"),
    };
    crate::storage::db::close_and_release_files(pool).await;
    result
}

fn spawn_worker(state_dir: &Path, phase: &str) -> anyhow::Result<std::process::Child> {
    Command::new(std::env::current_exe()?)
        .no_window()
        .arg("--history-session-worker")
        .arg(state_dir)
        .arg(phase)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| format!("spawn history-session worker {phase}"))
}

/// How long this smoke may wait for a freshly spawned worker to reach its next
/// observable point.
///
/// This was a bare 30 seconds, which is the wall a cold CI runner keeps hitting:
/// it loads a ~135 MB debug binary and opens SQLite before anything is
/// observable, on a shared and contended machine. Two different smokes have now
/// failed on exactly this budget with nothing wrong in the code under test —
/// `history-session worker seed did not settle within 30 seconds` (2026-09-20)
/// and, in the unattended smoke, `phase-one worker did not reach post-mutation
/// provider wait within 30 seconds` (2026-09-22).
///
/// A longer budget costs a passing run nothing: these loops poll and return the
/// moment their condition holds, so the budget is only spent when something is
/// genuinely stuck — and then the extra wait buys a real verdict instead of a
/// coin flip. `CODEFACTORY_SMOKE_WORKER_TIMEOUT_SECS` overrides it for a
/// deliberately short negative test.
///
/// `agent/unattended_smoke.rs` carries the same helper: it is compiled into its
/// own CLI unit through `#[path]`, so it cannot share this one.
fn worker_observation_budget() -> Duration {
    Duration::from_secs(codefactory_agent_core::smoke_worker_budget_secs(
        std::env::var("CODEFACTORY_SMOKE_WORKER_TIMEOUT_SECS")
            .ok()
            .as_deref(),
    ))
}

async fn run_phase(state_dir: &Path, phase: &str) -> anyhow::Result<u32> {
    let mut child = spawn_worker(state_dir, phase)?;
    let pid = child.id();
    let budget = worker_observation_budget();
    let deadline = Instant::now() + budget;
    loop {
        if let Some(status) = child.try_wait()? {
            if status.success() {
                return Ok(pid);
            }
            bail!("history-session worker {phase} exited {status}");
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "history-session worker {phase} did not settle within {}s",
                budget.as_secs()
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn run_stop_request_fault(state_dir: &Path) -> anyhow::Result<u32> {
    let mut child = spawn_worker(state_dir, "stop-request")?;
    let pid = child.id();
    let marker = state_dir.join("stop-fence-ready");
    let budget = worker_observation_budget();
    let deadline = Instant::now() + budget;
    loop {
        if let Some(status) = child.try_wait()? {
            bail!("stop-request worker exited before hard kill: {status}");
        }
        if marker.exists() {
            child.kill().context("hard-kill stop-request worker")?;
            let status = child.wait().context("reap stop-request worker")?;
            if status.success() {
                bail!("stop-request hard kill unexpectedly returned success");
            }
            return Ok(pid);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "stop-request worker did not persist its fence within {}s",
                budget.as_secs()
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

pub(crate) async fn run_parent() -> anyhow::Result<serde_json::Value> {
    let root = std::env::temp_dir().join(format!(
        "codefactory-history-session-smoke-{}",
        Uuid::new_v4()
    ));
    std::fs::create_dir_all(&root)?;
    let result = async {
        let schema_matrix = schema_matrix::run(&root).await?;
        let m1_ownership = Box::pin(ownership::run(&root)).await?;
        let phases = ["seed", "verify-incident", "continue", "verify-continue"];
        let mut pids = Vec::new();
        for phase in phases {
            pids.push(run_phase(&root, phase).await?);
        }
        pids.push(run_stop_request_fault(&root).await?);
        let mut seed_pid = None;
        for phase in [
            "verify-stop",
            "verify-stop-again",
            "verify-incident-again",
            // Appended last, and scoped to their own session, so replaying the
            // 2026-09-08 shapes cannot perturb the oracles above.
            "seed-abandoned",
            "sweep-abandoned",
            "verify-abandoned",
            // M157：回合中途重启的 liveness 必须每次 PR 真跑一遍。
            "seed-liveness",
            "verify-liveness",
            "verify-liveness-again",
        ] {
            let pid = run_phase(&root, phase).await?;
            if phase == "seed-liveness" {
                seed_pid = Some(pid);
            }
            pids.push(pid);
        }
        // M187/R4: the PR hard gate must run the real AgentLoop/provider/tool
        // path too, not only fixtures representing an interrupted turn.
        let executable = std::env::current_exe()?;
        let live = Command::new(executable).no_window()
            .arg("--thin-executor-liveness-smoke")
            .arg(root.join("live-executor.json"))
            .output()?;
        anyhow::ensure!(live.status.success(), "M187 live executor smoke failed: {}", String::from_utf8_lossy(&live.stderr));
        let receipt: serde_json::Value = serde_json::from_slice(&std::fs::read(root.join("live-executor.json"))?)?;
        anyhow::ensure!(receipt["ok"] == true && receipt["tool_wait_exercised"] == true
            && receipt["answers"] == 1 && receipt["bash_results"] == 1,
            "M187 live executor receipt failed: {receipt}");
        pids.sort_unstable();
        pids.dedup();
        if pids.len() != 14 {
            bail!("history-session smoke did not observe distinct worker processes");
        }

        let seed_pid = seed_pid.context("missing seed-liveness process")?;
        let m1_restart = Box::pin(restart::verify(&root, seed_pid)).await?;
        let db_url = format!("sqlite:{}", root.join("history-session.db").display());
        let pool = crate::storage::db::connect(&db_url).await?;
        let continuation_objective_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM objectives WHERE session_id=?")
                .bind(CONTINUE_SESSION)
                .fetch_one(&pool)
                .await?;
        let continuation_user_message_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE session_id=? AND role='user'")
                .bind(CONTINUE_SESSION)
                .fetch_one(&pool)
                .await?;
        let continuation_bound_turn_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM chat_turn_state turn
             JOIN objectives objective ON objective.id=turn.objective_id
             WHERE turn.session_id=? AND objective.session_id=?",
        )
        .bind(CONTINUE_SESSION)
        .bind(CONTINUE_SESSION)
        .fetch_one(&pool)
        .await?;
        let live_stop_objectives: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM objectives
             WHERE session_id=? AND status NOT IN ('completed','cancelled','failed','legacy_orphan')",
        )
        .bind(STOP_SESSION)
        .fetch_one(&pool)
        .await?;
        let explicit_cancel_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM objectives
             WHERE session_id=? AND status='cancelled'
               AND cancellation_provenance='explicit_cancel'",
        )
        .bind(STOP_SESSION)
        .fetch_one(&pool)
        .await?;
        let claimable_remediation_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM objective_remediations remediation
             JOIN objectives objective ON objective.id=remediation.objective_id
             WHERE objective.session_id=?
               AND remediation.status IN ('queued','waiting','claimed')",
        )
        .bind(STOP_SESSION)
        .fetch_one(&pool)
        .await?;
        let cancel_intent_status: String =
            sqlx::query_scalar("SELECT status FROM chat_session_cancel_intents WHERE session_id=?")
                .bind(STOP_SESSION)
                .fetch_one(&pool)
                .await?;
        crate::storage::db::close_and_release_files(pool).await;

        let same_objective = continuation_objective_count == 1
            && continuation_bound_turn_count == 2
            && continuation_user_message_count == 2;
        let all_live_objectives_cancelled =
            live_stop_objectives == 0 && explicit_cancel_count == STOP_OBJECTIVE_COUNT;
        if !same_objective
            || !all_live_objectives_cancelled
            || claimable_remediation_count != 0
            || cancel_intent_status != "settled"
        {
            bail!("final historical session oracle rejected persisted state");
        }
        Ok(serde_json::json!({
            "ok": true,
            "m1_restart": m1_restart,
            "m1_ownership": m1_ownership,
            "schema_matrix": schema_matrix,
            "scenario_ids": ["E2E-002", "E2E-003", "E2E-007"],
            "build_git_sha": option_env!("CODEFACTORY_BUILD_GIT_SHA").unwrap_or("unknown"),
            "process_restart_count": 14,
            "abandoned_objective_reaped_across_restart": true,
            "terminal_objective_orphan_receipt_swept": true,
            "liveness_receipt_schema": "codefactory.liveness_restart_smoke.v1",
            "mid_turn_restart_still_selected_after_restart": true,
            "mid_turn_restart_never_left_running_alone": true,
            "mid_turn_restart_phantom_run_control_retired": true,
            "mid_turn_restart_tool_call_marked_unknown": true,
            "mid_turn_restart_idempotent_on_second_restart": true,
            "mid_turn_restart_no_user_reprompt_needed": true,
            "sweeps_are_idempotent": true,
            "sweep_timer_oracle_status": "supervisor_cadence_covered_by_unit_wiring_only",
            "abandoned_phase_registry_status": "runs_on_every_pr_but_not_yet_registered_as_HLT-006_E2E-012",
            "stop_request_was_hard_killed": true,
            "same_objective": same_objective,
            "continuation_objective_count": continuation_objective_count,
            "continuation_user_message_count": continuation_user_message_count,
            "continuation_bound_turn_count": continuation_bound_turn_count,
            "history_outside_recent_page": true,
            "all_live_objectives_cancelled": all_live_objectives_cancelled,
            "explicit_cancel_count": explicit_cancel_count,
            "claimable_remediation_count": claimable_remediation_count,
            "cancel_intent_status": cancel_intent_status,
            "second_restart_stayed_cancelled": true,
            "failed_terminal_survived_two_restarts": true,
            "ui_oracle_status": "remaining_L3_real_desktop_gap",
            "cleanup_ok": false
        }))
    }
    .await;

    crate::util::fs_cleanup::remove_fixture_dir(&root).await;
    let cleanup_ok = !root.exists();
    match result {
        Ok(mut receipt) if cleanup_ok => {
            receipt["cleanup_ok"] = serde_json::Value::Bool(true);
            Ok(receipt)
        }
        Ok(_) => bail!("history-session smoke did not clean its isolated state"),
        Err(error) => Err(error),
    }
}

