// SPDX-License-Identifier: Apache-2.0
//! Desktop persistence backend (keystone slice 4.4b).
//!
//! `SqlitePersistence` is the in-process implementation of agent-loop's
//! [`Persistence`] trait. It owns ONLY `{db, session_id, anonymous}` — NO
//! `AppHandle` — so the unit-test EXE can construct it from a bare pool and it
//! links no Tauri entrypoints (#166). The SQL bodies here are MOVED verbatim
//! from the `AgentLoop` inherent helpers, which now delegate to this; call
//! sites are unchanged, so the existing anonymous / #135-#136 / persist-cancelled
//! tests pin behaviour byte-for-byte.
//!
//! The `anonymous` flag lives here and every DB write returns the "not written"
//! value when set — centralizing the no-DB-trace guarantee. (The three NON-DB
//! anonymous guards — the KB-tool strip and hook disabling — deliberately stay
//! in the loop; folding them here would silently re-enable KB tools / hooks in
//! anonymous runs.)

use chrono::Utc;
use codefactory_agent_loop::journal::{
    PersistError, PersistResult, Persistence, RecoveryAttemptRow, SteerResult, TurnActivityUpdate, UsageRow,
};
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::openrouter::types::ToolCall;

/// Map any error into the tauri-free `PersistError` (agent-loop can't see
/// `sqlx::Error` or the bin's `AppError`, so we stringify at the boundary).
fn perr<E: std::fmt::Display>(e: E) -> PersistError {
    PersistError {
        message: e.to_string(),
    }
}

pub async fn persist_model_route_attempts(
    db: &SqlitePool,
    session_id: &str,
    root_turn_id: &str,
    policy: &str,
    attempts: &[super::failover::RouteAttemptSnapshot],
    output_started: bool,
    side_effect_started: bool,
) -> PersistResult<()> {
    if attempts.is_empty() {
        return Ok(());
    }
    let now = Utc::now().to_rfc3339();
    let mut tx = crate::storage::db::begin_write(db).await.map_err(perr)?;
    for attempt in attempts {
        sqlx::query(
            "INSERT INTO model_route_attempts
             (id, root_turn_id, session_id, endpoint, model, policy, status,
              failure_code, provider_status, failure_summary,
              output_started, side_effect_started, created_at, completed_at)
             VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(root_turn_id)
        .bind(session_id)
        .bind(&attempt.endpoint)
        .bind(&attempt.model)
        .bind(policy)
        .bind(&attempt.status)
        .bind(&attempt.failure_code)
        .bind(attempt.provider_status)
        .bind(&attempt.failure_summary)
        .bind(i64::from(output_started))
        .bind(i64::from(side_effect_started))
        .bind(&now)
        .bind(&now)
        .execute(&mut *tx)
        .await
        .map_err(perr)?;
    }
    tx.commit().await.map_err(perr)?;
    Ok(())
}

/// Gate control states that are pure forensics: the loop injects them as
/// prompts, `replayable_history` excludes them from the model's context, and
/// the UI excludes them from the transcript. They belong in `gate_events`, not
/// in the conversation store — a control loop decides what the agent does next,
/// it does not get to write rows into the user's conversation.
///
/// `gate_warning` / `turn_notice` / `turn_error` are deliberately NOT here:
/// those are user-facing notices that the transcript is supposed to show.
///
/// `rejected_candidate` is not a state passed through here either — it marks
/// an existing assistant row rather than injecting a new one, so it arrives
/// via [`Persistence::mark_rejected_candidate`] and is recorded as a
/// `gate_events` row that points at the message id.
fn is_gate_control_state(state: &str) -> bool {
    matches!(
        state,
        "gate_recovery" | "gate_ready" | "gate_blocked" | "command_recovery"
    )
}

/// In-process persistence for the desktop app. Owns the pool + session + the
/// `anonymous` no-trace flag. No `AppHandle` (#166).
pub(super) struct SqlitePersistence {
    pub(super) db: SqlitePool,
    pub(super) session_id: String,
    pub(super) anonymous: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct FailedWrite {
    db: SqlitePool,
    trace: String,
    message: String,
    attempt: String,
    started: i64,
}

pub(crate) const UNKNOWN_WRITE: &str = "工具执行已结束，结果写回失败，结果未知。请先核实实际状态，不要重放。";

struct Owner {
    session: String,
    run: String,
    failed: std::sync::Arc<std::sync::Mutex<Vec<FailedWrite>>>,
    fresh: std::cell::RefCell<std::collections::HashMap<String, FailedWrite>>,
}

tokio::task_local! { static OWNER: Owner; }

/// A cancellation can race the assistant's tool declarations and results.
/// Only dispatch needs an active run. Keep the check under the same SQLite
/// writer lock as the mutation, including the provider's replay message.
pub(crate) enum ToolWrite<'a> {
    Declare(&'a str),
    Dispatch,
    Receipt,
}

pub(crate) async fn check_tool_owner(
    tx: &mut sqlx::SqliteConnection,
    session: &str,
    trace: &str,
    kind: ToolWrite<'_>,
) -> crate::errors::Result<()> {
    let Ok((expected_session, run, binding)) = OWNER.try_with(|owner| {
        let binding = owner.fresh.borrow().get(trace)
            .map(|entry| (entry.message.clone(), entry.attempt.clone()));
        (owner.session.clone(), owner.run.clone(), binding)
    }) else {
        // Independent reconciliation has no live chat executor.
        return Ok(());
    };
    let stale = || crate::errors::AppError::Other("tool receipt owner changed".into());
    if expected_session != session {
        return Err(stale());
    }
    let (message, attempt) = match kind {
        ToolWrite::Declare(message) => (message.to_owned(), None),
        _ => {
            let (message, attempt) = binding.ok_or_else(stale)?;
            (message, Some(attempt))
        }
    };
    let current: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM chat_run_controls c JOIN messages m ON m.session_id=c.session_id
            WHERE c.session_id=? AND c.run_instance_id=? AND m.id=? AND c.settled_at IS NULL
              AND (c.status='active' OR (c.status='cancel_requested' AND ?))
              AND (? IS NULL OR EXISTS (
                  SELECT 1 FROM tool_calls t WHERE t.id=? AND t.message_id=m.id
                    AND json_extract(t.metadata,'$.write_owner.run')=c.run_instance_id
                    AND json_extract(t.metadata,'$.write_owner.attempt')=?
              ))
        )")
        .bind(session).bind(run).bind(message).bind(!matches!(kind, ToolWrite::Dispatch))
        .bind(&attempt).bind(trace).bind(&attempt).fetch_one(tx).await?;
    if !current { return Err(stale()); }
    Ok(())
}

pub(crate) async fn with_write_owner<F: std::future::Future>(
    flag: Option<&std::sync::Arc<std::sync::atomic::AtomicBool>>, future: F,
) -> F::Output {
    let owner = flag.and_then(|flag| {
        let live = crate::session_executors().lock().ok()?;
        let (session, (run, _, _, failed)) = live.iter().find(|(_, entry)| {
            entry.1.upgrade().is_some_and(|f| std::sync::Arc::ptr_eq(&f, flag))
        })?;
        Some(Owner { session: session.clone(), run: run.clone(), failed: failed.upgrade()?, fresh: Default::default() })
    });
    match owner { Some(owner) => OWNER.scope(owner, future).await, None => future.await }
}

/// Pin dispatch to the attempt held by this future. A replacement executor
/// can have the same session, provider id and even the same run id.
pub(super) fn dispatch_owner(session: &str, trace: &str) -> Option<(String, String, String)> {
    OWNER.try_with(|owner| {
        if owner.session != session { return None; }
        let fresh = owner.fresh.borrow();
        let binding = fresh.get(trace)?;
        Some((owner.run.clone(), binding.message.clone(), binding.attempt.clone()))
    }).ok().flatten()
}

pub(crate) async fn close_failed_writes(session: &str, control: &crate::ChatRunControl) {
    if crate::session_executor_alive(session) != Some(false) { return; }
    let pending = match control.failed_writes.lock() {
        Ok(mut list) => std::mem::take(&mut *list),
        Err(_) => return,
    };
    for item in pending {
        let write = async {
            let mut tx = crate::storage::db::begin_write(&item.db).await?;
            sqlx::query("UPDATE tool_calls SET status='error',error=? WHERE id=? AND message_id=?
                AND status='pending' AND result IS NULL AND error IS NULL
                AND json_extract(metadata,'$.write_owner.run')=?
                AND json_extract(metadata,'$.write_owner.attempt')=?
                AND json_extract(metadata,'$.execution_started_at_ms')=?
                AND EXISTS(SELECT 1 FROM messages m JOIN chat_run_controls c ON c.session_id=m.session_id
                    WHERE m.id=tool_calls.message_id AND m.session_id=? AND c.run_instance_id=?
                    AND c.status IN ('completed','cancelled') AND c.settled_at IS NOT NULL)")
                .bind(UNKNOWN_WRITE).bind(&item.trace).bind(&item.message).bind(&control.run_instance_id)
                .bind(&item.attempt).bind(item.started).bind(session).bind(&control.run_instance_id)
                .execute(&mut *tx).await?;
            tx.commit().await?;
            Ok::<_, anyhow::Error>(())
        };
        if let Err(error) = write.await {
            tracing::warn!(%error, "tool receipt settlement deferred");
            if let Ok(mut list) = control.failed_writes.lock() { list.push(item); }
        }
    }
}

#[cfg(test)]
pub(crate) async fn contended_outcome(db: &SqlitePool, url: &str) {
    let writer = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1)
        .connect_with(url.parse::<sqlx::sqlite::SqliteConnectOptions>().unwrap()
            .busy_timeout(std::time::Duration::ZERO)).await.unwrap();
    let p = SqlitePersistence { db: writer, session_id: "s".into(), anonymous: false };
    let tc: ToolCall = serde_json::from_value(serde_json::json!({
        "id":"one", "type":"function", "function":{"name":"fixture","arguments":"{}"}
    })).unwrap();
    sqlx::query("INSERT INTO messages(id,session_id,role,content,tool_calls,created_at) VALUES ('m','s','assistant','',?,?)")
        .bind(serde_json::to_string(&[&tc]).unwrap()).bind(chrono::Utc::now().timestamp_millis())
        .execute(db).await.unwrap();
    let prior: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM tool_calls WHERE id='s:one' AND message_id='prior')")
        .fetch_one(db).await.unwrap();
    let declared = p.record_tool_call_started("m", &tc).await;
    let started = p.tool_execution_started_at_ms(&tc, chrono::Utc::now().timestamp_millis() as u64).await;
    let annotated = crate::trajectory::record_tool_call_metadata(&p.db, "s", &tc.id, &serde_json::json!({"fixture":true})).await;
    if prior {
        assert!(declared.is_err() && started.is_err() && annotated.is_err());
        assert!(sqlx::query_scalar::<_,bool>("SELECT metadata IS NULL FROM tool_calls WHERE id='s:one'")
            .fetch_one(db).await.unwrap());
    } else {
        declared.unwrap();
        started.unwrap();
        annotated.unwrap();
    }
    let output = uuid::Uuid::new_v4().to_string();
    let lock = db.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let failure = p.record_tool_call_outcome(&tc, "done", Some(&output), None, 1).await.unwrap_err();
    assert!(crate::storage::db::is_lock_contention_message(&failure.message));
    lock.rollback().await.unwrap();
    // Keep the pool available for settlement after the failed write.
}

impl SqlitePersistence {
    // Without an answer or an unused root-scoped id, only an independently
    // confirmed successful result can release this provider id for another tool.
    async fn has_complete_receipt(&self, trace: &str) -> PersistResult<bool> {
        use sha2::{Digest, Sha256};
        let row = sqlx::query_as::<_, (String, String, String)>(
            "SELECT t.result, json_extract(r.content,'$.content'), json_extract(t.metadata,'$.write_owner.replay_sha256')
             FROM tool_calls t JOIN messages r ON r.id=t.id||':result' AND r.session_id=? AND r.role='tool'
             WHERE t.id=? AND t.status='done' AND t.result IS NOT NULL AND t.error IS NULL
               AND json_valid(t.metadata) AND json_type(t.metadata,'$.write_owner.replay_sha256')='text'
               AND json_valid(r.content) AND json_type(r.content,'$.content')='text'
               AND json_extract(r.content,'$.status')='done'
               AND t.id=r.session_id||':'||json_extract(r.content,'$.tool_call_id')"
        ).bind(&self.session_id).bind(trace).fetch_optional(&self.db).await.map_err(perr)?;
        Ok(row.is_some_and(|(preview, content, hash)| {
            crate::trajectory::redact_text(&content, crate::trajectory::MAX_RESULT_CHARS) == preview
                && format!("{:x}", Sha256::digest(content.as_bytes())) == hash
        }))
    }

    /// Move the session's "last activity" marker forward.
    ///
    /// The sidebar shows and orders by `sessions.updated_at`
    /// (`SessionSidebar.tsx`, `ORDER BY updated_at DESC`,
    /// `groupSessionsByProject`), so that column has to mean "when did anything
    /// real last happen here". Nothing advanced it when messages arrived — only
    /// changing the model or setting the title did, and the title is generated
    /// once at the start — so it froze near creation time and a long
    /// conversation sank below sessions nobody had touched in days.
    ///
    /// Deliberately best-effort: a session list that is one row stale is a far
    /// smaller problem than losing the message that was just written, so a
    /// failure here logs and moves on rather than failing the persist.
    async fn touch_session(&self, at_ms: i64) {
        if let Err(error) = sqlx::query("UPDATE sessions SET updated_at = ? WHERE id = ?")
            .bind(at_ms)
            .bind(&self.session_id)
            .execute(&self.db)
            .await
        {
            tracing::warn!(
                session_id = %self.session_id,
                "could not advance session activity time: {error}"
            );
        }
    }

    /// Append one gate control event to the side table. Content is stored raw:
    /// these rows exist to answer "why did the loop keep going", so redacting
    /// them would defeat the only reason to keep them.
    async fn record_gate_event(
        &self,
        kind: &str,
        content: &str,
        message_id: Option<&str>,
    ) -> PersistResult<()> {
        sqlx::query(
            "INSERT INTO gate_events (id, session_id, kind, content, message_id, created_at) \
             VALUES (?,?,?,?,?,?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(&self.session_id)
        .bind(kind)
        .bind(content)
        .bind(message_id)
        .bind(Utc::now().timestamp_millis())
        .execute(&self.db)
        .await
        .map_err(perr)?;
        Ok(())
    }
}

// Setup has no pending steer to claim. Fence it against the exact live
// executor and, on a scheduled resume, the original claim generation.
pub(crate) async fn stop_legacy_document_setup(
    db: &sqlx::SqlitePool, session: &str, root: &str, run: &str,
    objective: &super::objective::ObjectiveSnapshot,
    permit: Option<&codefactory_agent_loop::tool::MutationPermit>,
) -> anyhow::Result<bool> {
    use super::objective::{ObjectiveStatus, ObjectiveStore};
    let mut tx = crate::storage::db::begin_write(db).await?;
    let owns = match (objective.status, permit) {
        (ObjectiveStatus::Active, None) => true,
        (ObjectiveStatus::WaitingSystem, Some(permit)) if permit.objective_id == objective.id =>
            ObjectiveStore::claim_is_current_in(&mut tx, permit).await?,
        _ => false,
    };
    if !owns || !sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM chat_run_controls r
         JOIN sessions s ON s.id=r.session_id AND s.delivery_mode='legacy'
         JOIN chat_turn_state t USING(session_id,root_turn_id,objective_id)
         JOIN objectives o ON o.id=r.objective_id AND o.session_id=r.session_id
         JOIN gate_events d ON d.id='turn-directory:'||r.root_turn_id AND d.session_id=r.session_id
         WHERE r.session_id=? AND r.root_turn_id=? AND r.run_instance_id=? AND r.objective_id=?
           AND r.created_process_instance=? AND r.objective_revision=? AND o.revision=r.objective_revision
           AND o.status=? AND COALESCE(NULLIF(o.resume_cursor,''),o.root_turn_id)=r.root_turn_id
           AND r.status='active' AND r.settled_at IS NULL AND r.cancel_requested_at IS NULL
           AND d.kind='turn_directory' AND json_extract(d.content,'$.objective')=o.id
           AND json_extract(d.content,'$.source')<>json_extract(d.content,'$.execution')
           AND t.completed_at IS NULL AND t.terminal_reason IS NULL AND t.terminal_revision IS NULL
           AND t.visible_final_message_id IS NULL
           AND NOT EXISTS(SELECT 1 FROM chat_turn_state n WHERE n.session_id=t.session_id AND n.rowid>t.rowid)
           AND NOT EXISTS(SELECT 1 FROM chat_run_controls n WHERE n.session_id=r.session_id AND n.rowid>r.rowid)
           AND NOT EXISTS(SELECT 1 FROM chat_session_cancel_intents c WHERE c.session_id=r.session_id AND c.status='requested'))"
    ).bind(session).bind(root).bind(run).bind(&objective.id).bind(super::objective::current_process_instance())
        .bind(objective.revision).bind(objective.status.as_str()).fetch_one(&mut *tx).await? {
        tx.rollback().await?;
        return Ok(false);
    }
    let now = Utc::now().timestamp_millis();
    stop_legacy_document(&mut tx, session, root, run, now).await?;
    let closed = sqlx::query("UPDATE chat_run_controls SET status='completed', settled_at=?, updated_at=?
        WHERE run_instance_id=? AND status='active' AND settled_at IS NULL AND cancel_requested_at IS NULL")
        .bind(now).bind(now).bind(run).execute(&mut *tx).await?;
    anyhow::ensure!(closed.rows_affected()==1, "attachment setup control changed");
    tx.commit().await?;
    super::turn_view::changed(session);
    Ok(true)
}

// Both callers check ownership and cancellation under this same writer.
// Legacy recovery follows the objective, so ending only the turn would
// wake the unverified input again.
async fn stop_legacy_document(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>, session: &str, root: &str, run: &str, now: i64,
) -> sqlx::Result<()> {
    use crate::commands::chat::attachment_staging::{LEGACY_STEER_REJECTED, UNVERIFIED};
    let (objective, revision, claim): (String, i64, Option<String>) = sqlx::query_as(
        "SELECT r.objective_id,r.objective_revision,o.remediation_id
         FROM chat_run_controls r JOIN objectives o ON o.id=r.objective_id AND o.session_id=r.session_id
         WHERE r.run_instance_id=? AND r.session_id=? AND r.root_turn_id=?
           AND r.status='active' AND r.settled_at IS NULL AND r.cancel_requested_at IS NULL"
    ).bind(run).bind(session).bind(root).fetch_one(&mut **tx).await?;
    let changed = super::objective::transition_objective_in_tx(
        tx, &objective, "chat_command", LEGACY_STEER_REJECTED, now,
        sqlx::query(
            "UPDATE objectives SET status=?, decision_type='failed_internal', revision=revision+1,
               requires_user_action=0, request_key=NULL, decision_key=NULL, attention_request_json=NULL,
               failure_code=?, failure_signature=NULL, recovery_owner=NULL, remediation_id=NULL,
               next_observation_at=NULL, lease_owner=NULL, lease_expires_at=NULL, completed_at=?, updated_at=?
             WHERE id=? AND session_id=? AND revision=? AND status IN ('active','waiting_system')
               AND COALESCE(NULLIF(resume_cursor,''),root_turn_id)=?"
        ).bind(super::objective::ObjectiveStatus::Failed.as_str())
            .bind(LEGACY_STEER_REJECTED).bind(now).bind(now).bind(&objective).bind(session).bind(revision).bind(root)
    ).await?;
    if changed != 1 {
        return Err(sqlx::Error::RowNotFound);
    }
    if let Some(claim) = claim {
        sqlx::query(
            "UPDATE objective_remediations SET status='superseded', lease_owner=NULL, lease_expires_at=NULL,
               last_progress_at=?, updated_at=? WHERE objective_id=? AND id=?
               AND status NOT IN ('completed','cancelled','superseded')"
        ).bind(now).bind(now).bind(&objective).bind(claim).execute(&mut **tx).await?;
    }
    let stopped = sqlx::query(
        "UPDATE chat_turn_state SET revision=revision+1, phase='finalizing', status='failed_internal',
           recent_activity_kind='failed_internal', recent_activity_label=?, waiting_reason=NULL,
           objective_revision=?, terminal_revision=?, terminal_reason=?, completed_at=?, updated_at=?
         WHERE session_id=? AND root_turn_id=? AND objective_id=? AND completed_at IS NULL
           AND terminal_revision IS NULL AND terminal_reason IS NULL AND visible_final_message_id IS NULL"
    ).bind(UNVERIFIED).bind(revision + 1).bind(revision + 1).bind(UNVERIFIED).bind(now).bind(now)
        .bind(session).bind(root).bind(&objective).execute(&mut **tx).await?;
    if stopped.rows_affected() != 1 {
        return Err(sqlx::Error::RowNotFound);
    }
    Ok(())
}

#[async_trait::async_trait]
impl Persistence for SqlitePersistence {
    async fn record_recovery_attempt(&self, attempt: &RecoveryAttemptRow) -> PersistResult<()> {
        if self.anonymous {
            return Ok(());
        }
        let now = Utc::now().timestamp_millis();
        let process_instance = format!(
            "{}:{}",
            std::process::id(),
            crate::storage::db::current_process_start_token()
                .unwrap_or_else(|| "unknown-start".into())
        );
        let mut tx = crate::storage::db::begin_write(&self.db).await.map_err(perr)?;
        sqlx::query(
            "UPDATE chat_turn_state
             SET recovery_attempt=recovery_attempt+1, updated_at=?
             WHERE root_turn_id=?",
        )
        .bind(now)
        .bind(&attempt.root_turn_id)
        .execute(&mut *tx)
        .await
        .map_err(perr)?;
        let objective_id = sqlx::query_scalar::<_, Option<String>>(
            "SELECT objective_id FROM chat_turn_state WHERE root_turn_id=?",
        )
        .bind(&attempt.root_turn_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(perr)?
        .flatten()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            perr(format!(
                "recovery attempt refused without unified objective identity for root turn {}",
                attempt.root_turn_id
            ))
        })?;
        sqlx::query(
            "INSERT INTO objective_recovery_attempts
             (id, objective_id, root_turn_id, delivery_run_id, domain, attempt_index,
              failure_code, failure_class, output_started, side_effect_started,
              queue_wait_ms, runtime_ms, process_instance, resume_owner,
              terminal_decision, created_at)
             VALUES (?, ?, ?, NULL, ?, ?, ?, ?, ?, ?, NULL, NULL, ?, 'agent_loop', ?, ?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(objective_id)
        .bind(&attempt.root_turn_id)
        .bind(&attempt.domain)
        .bind(attempt.attempt_index)
        .bind(&attempt.failure_code)
        .bind(&attempt.failure_class)
        .bind(i64::from(attempt.output_started))
        .bind(i64::from(attempt.side_effect_started))
        .bind(&process_instance)
        .bind(&attempt.terminal_decision)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(perr)?;
        tx.commit().await.map_err(perr)?;
        Ok(())
    }

    async fn pending_project_tests(
        &self,
        root_turn_id: Option<&str>,
        permit: Option<&codefactory_agent_loop::tool::MutationPermit>,
        change: codefactory_agent_loop::journal::ProjectTestChange<'_>,
    ) -> PersistResult<bool> {
        use codefactory_agent_loop::journal::ProjectTestChange;
        use std::collections::BTreeSet;
        let Some(root) = root_turn_id.filter(|_| !self.anonymous) else { return Ok(false) };
        let owner = OWNER.try_with(|owner| {
            (owner.session == self.session_id).then(|| owner.run.clone())
        }).ok().flatten();
        // Standalone/non-chat loops have no persisted chat control. Never
        // borrow a newer run's authority when an old caller has lost its lease.
        let mut tx = if matches!(change, ProjectTestChange::Inspect) {
            self.db.begin().await.map_err(perr)?
        } else {
            crate::storage::db::begin_write(&self.db).await.map_err(perr)?
        };
        let binding: Option<(String, i64)> = sqlx::query_as(
            "SELECT o.id, o.revision FROM chat_turn_state t
             JOIN objectives o ON o.id=t.objective_id AND o.session_id=t.session_id
             WHERE t.root_turn_id=? AND t.session_id=?
               AND o.status NOT IN ('completed','cancelled','failed','legacy_orphan')",
        ).bind(root).bind(&self.session_id).fetch_optional(&mut *tx).await.map_err(perr)?;
        let Some((objective, revision)) = binding else {
            if owner.is_none() && permit.is_none() {
                let tracked: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM chat_turn_state WHERE root_turn_id=?
                        AND session_id=? AND objective_id IS NOT NULL)",
                ).bind(root).bind(&self.session_id).fetch_one(&mut *tx).await.map_err(perr)?;
                if !tracked { return Ok(false); }
            }
            return Err(perr("stale project test binding"));
        };
        // Recovery workers can hold a remediation claim after their original
        // chat control was settled. Validate that exact claim, never a new run.
        if let Some(permit) = permit {
            if permit.objective_id != objective
                || !super::objective::ObjectiveStore::claim_is_current_in(&mut tx, permit)
                    .await.map_err(perr)?
            {
                return Err(perr("stale project test recovery claim"));
            }
        }
        let control: Option<(String, bool)> = sqlx::query_as(
            "SELECT run_instance_id, status='active' AND root_turn_id IS ? AND objective_id IS ?
                AND objective_revision IS ?
             FROM chat_run_controls WHERE session_id=? AND status IN ('active','cancel_requested')",
        ).bind(root).bind(&objective).bind(revision).bind(&self.session_id)
            .fetch_optional(&mut *tx).await.map_err(perr)?;
        match (owner, control) {
            (Some(owner), Some((run, true))) if owner == run => {}
            (None, None) if permit.is_some() => {}
            _ => return Err(perr("project test owner is no longer current")),
        }
        let previous: Option<String> = sqlx::query_scalar(
            "SELECT detail_json FROM objective_events
             WHERE objective_id=? AND revision=? AND event_type='project_tests_v1'
             ORDER BY rowid DESC LIMIT 1",
        ).bind(&objective).bind(revision).fetch_optional(&mut *tx).await.map_err(perr)?;
        let mut keys: BTreeSet<String> = serde_json::from_str(previous.as_deref().unwrap_or("[]")).map_err(perr)?;
        let changed = match change {
            ProjectTestChange::Inspect => false,
            ProjectTestChange::Start(key) => keys.insert(key.into()),
            ProjectTestChange::Passed(passed) => {
                let count = keys.len();
                keys.retain(|key| !passed.contains(key));
                keys.len() != count
            }
        };
        if keys.iter().any(|key| key.len() != 64 || !key.bytes().all(|b| b.is_ascii_hexdigit())) {
            return Err(perr("invalid project test identity"));
        }
        if changed {
            let written = sqlx::query(
                "INSERT INTO objective_events
                 (id,objective_id,revision,event_type,status,decision_type,domain,detail_json,created_at)
                 SELECT ?,id,revision,'project_tests_v1',status,decision_type,'chat',?,?
                 FROM objectives WHERE id=? AND revision=?",
            ).bind(Uuid::new_v4().to_string()).bind(serde_json::to_string(&keys).map_err(perr)?)
                .bind(Utc::now().timestamp_millis()).bind(&objective).bind(revision)
                .execute(&mut *tx).await.map_err(perr)?;
            if written.rows_affected() != 1 { return Err(perr("project test write lost its binding")); }
        }
        tx.commit().await.map_err(perr)?;
        Ok(!keys.is_empty())
    }

    /// R1: persist one completion-gate rejection with its structured blockers
    /// into `objective_events.detail_json`.
    ///
    /// Best-effort by construction: an anonymous run, a missing root turn, an
    /// unprojected Objective, or an empty blocker list all return `Ok(())`.
    /// This records a diagnosis of a verdict the loop already made; failing to
    /// write it must never be able to change that verdict.
    async fn record_completion_gate_verdict(
        &self,
        root_turn_id: Option<&str>,
        verdict: &str,
        blockers_json: &str,
    ) -> PersistResult<()> {
        if self.anonymous || blockers_json.trim().is_empty() {
            return Ok(());
        }
        let Some(root_turn_id) = root_turn_id else {
            return Ok(());
        };
        let objective_id = sqlx::query_scalar::<_, Option<String>>(
            "SELECT objective_id FROM chat_turn_state WHERE root_turn_id=?",
        )
        .bind(root_turn_id)
        .fetch_optional(&self.db)
        .await
        .map_err(perr)?
        .flatten()
        .filter(|value| !value.is_empty());
        let Some(objective_id) = objective_id else {
            return Ok(());
        };
        sqlx::query(
            "INSERT INTO objective_events
             (id, objective_id, revision, event_type, status, decision_type,
              domain, failure_code, detail_json, created_at)
             SELECT ?, id, revision, 'completion_gate_verdict', status,
                    decision_type, 'chat', ?, ?, ? FROM objectives WHERE id=?",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(verdict)
        .bind(blockers_json)
        .bind(Utc::now().timestamp_millis())
        .bind(&objective_id)
        .execute(&self.db)
        .await
        .map_err(perr)?;
        Ok(())
    }

    async fn update_turn_activity(&self, update: &TurnActivityUpdate) -> PersistResult<i64> {
        if self.anonymous {
            return Ok(0);
        }
        let now = Utc::now().timestamp_millis();
        let terminal = matches!(
            update.status.as_str(),
            "completed"
                | "blocked"
                | "cancelled"
                | "interrupted"
                | "failed_internal"
                | "platform_incident"
        );
        let projected = sqlx::query(
            "UPDATE chat_turn_state SET
               revision=revision+1, phase=?, status=?,
               recent_activity_kind=?, recent_activity_label=?,
               waiting_reason=?, updated_at=?,
               completed_at=CASE WHEN ? THEN COALESCE(completed_at, ?) ELSE NULL END,
               terminal_reason=?
             WHERE root_turn_id=?
               AND NOT EXISTS (
                 SELECT 1 FROM objectives objective
                 WHERE objective.id=chat_turn_state.objective_id
                   AND objective.status IN ('completed','cancelled','failed')
               )",
        )
        .bind(&update.phase)
        .bind(&update.status)
        .bind(&update.recent_activity_kind)
        .bind(&update.recent_activity_label)
        .bind(&update.waiting_reason)
        .bind(now)
        .bind(terminal)
        .bind(now)
        .bind(&update.terminal_reason)
        .bind(&update.root_turn_id)
        .execute(&self.db)
        .await
        .map_err(perr)?
        .rows_affected()
            == 1;
        // `chat_task_segments` is the durable objective projection, not the
        // transport-turn lifecycle. A Done/failed_internal/platform_incident
        // settles the current turn above but cannot complete or fail the
        // business objective. Only reopening work or an explicit user cancel
        // changes the segment here; CompletionArbiter owns completed.
        if projected && (update.status == "active" || update.status == "cancelled") {
            sqlx::query(
                "UPDATE chat_task_segments SET status=?, updated_at=?
                 WHERE id=(SELECT task_segment_id FROM chat_turn_state WHERE root_turn_id=?)",
            )
            .bind(&update.status)
            .bind(now)
            .bind(&update.root_turn_id)
            .execute(&self.db)
            .await
            .map_err(perr)?;
        }
        if terminal {
            let settings = crate::config::settings::load();
            crate::agent::daily_spend_live::refresh(&settings, true).await;
        }
        sqlx::query_scalar("SELECT revision FROM chat_turn_state WHERE root_turn_id=?")
            .bind(&update.root_turn_id)
            .fetch_optional(&self.db)
            .await
            .map_err(perr)
            .map(|value| value.unwrap_or(0))
    }

    async fn bind_restart_tool_ids(
        &self,
        root: &str,
        calls: &mut [ToolCall],
    ) -> PersistResult<std::collections::HashMap<String, String>> {
        use std::collections::{HashMap, HashSet};
        let mut wire = HashMap::new();
        let Some((session, run)) = OWNER.try_with(|o| (o.session.clone(), o.run.clone())).ok()
            .filter(|_| !self.anonymous && !calls.is_empty()) else { return Ok(wire) };
        let ids: HashSet<_> = calls.iter().map(|c| c.id.as_str()).collect();
        if session != self.session_id || ids.len() != calls.len() || ids.contains("") {
            return Err(perr("invalid tool batch identity"));
        }
        // Indexed lookup for this batch only. The normal first-use path does
        // not depend on restart tables (absent until the first recovery).
        let collisions: Vec<String> = sqlx::query_scalar(
            "SELECT i.value FROM json_each(?) i JOIN tool_calls t ON t.id=?||':'||i.value",
        ).bind(serde_json::to_string(&ids).map_err(perr)?).bind(&session)
            .fetch_all(&self.db).await.map_err(perr)?;
        if collisions.is_empty() { return Ok(wire); }
        if crate::session_executor_run(&session).as_deref() != Some(run.as_str())
            || !super::thin::is_thin(&self.db, &session).await {
            return Err(perr("tool call already recorded"));
        }
        // Some providers restart their counter at each user message. Separate
        // this case from same-turn recovery: it never inherits a tool result.
        let (admission, restart): (bool, bool) = sqlx::query_as(
            "SELECT count(*) FILTER (WHERE name IN ('thin_system_wake_roots','queued_dispatch_messages'))=2,
                    count(*) FILTER (WHERE name IN ('thin_restart_claims','thin_restart_interruptions'))=2
             FROM sqlite_master WHERE type='table'",
        ).fetch_one(&self.db).await.map_err(perr)?;
        for id in collisions {
            let call = calls.iter_mut().find(|c| c.id == id)
                .ok_or_else(|| perr("missing tool call"))?;
            // A second use within the new turn must hit the same local id,
            // even after another process takes over. The batch transaction
            // still rejects an existing id before writing any messages.
            use sha2::{Digest, Sha256};
            let key = serde_json::to_vec(&(&session, root, &id)).map_err(perr)?;
            let digest = format!("{:x}", Sha256::digest(key));
            let scoped = format!("call_{}", &digest[..32]);
            let trace = crate::trajectory::trace_record_id(&session, &id);
            let local = crate::trajectory::trace_record_id(&session, &scoped);
            let used: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM tool_calls WHERE id=?)")
                .bind(&local).fetch_one(&self.db).await.map_err(perr)?;
            // Fresh ids belong to a new user turn, independently of tool type.
            // A later batch in this same execution can recycle a different id.
            // Missing, malformed or foreign owners still exclude a fresh binding.
            // Reusing an action below still requires a matching recovery owner.
            let model_wake = super::thin_restart::is_model_wake(&session, root, &run);
            let fresh = if !used && admission { sqlx::query_scalar::<_, bool>(
                "SELECT answer.id IS NOT NULL FROM chat_run_controls c
                   JOIN chat_turn_state fresh USING(session_id,root_turn_id,objective_id)
                   JOIN messages u ON u.id=c.root_turn_id AND u.session_id=c.session_id AND u.role='user'
                   JOIN tool_calls t ON t.id=? AND t.status IN ('done','denied','error')
                   JOIN messages m ON m.id=t.message_id AND m.session_id=c.session_id AND m.role='assistant'
                   JOIN chat_run_controls old ON old.session_id=c.session_id AND json_valid(t.metadata)
                     AND old.run_instance_id=json_extract(t.metadata,'$.write_owner.run')
                   JOIN chat_turn_state prior ON prior.session_id=c.session_id AND prior.root_turn_id=old.root_turn_id
                   LEFT JOIN messages answer ON answer.id=prior.visible_final_message_id AND answer.session_id=c.session_id
                   JOIN messages r ON r.id=t.id||':result' AND r.session_id=c.session_id AND r.role='tool'
                   WHERE c.session_id=? AND c.root_turn_id=? AND c.run_instance_id=? AND c.created_process_instance=?
                     AND c.status='active' AND c.settled_at IS NULL AND fresh.completed_at IS NULL
                     AND fresh.terminal_reason IS NULL AND u.completion_state IS NULL
                     AND old.root_turn_id<>c.root_turn_id AND old.status='completed' AND old.settled_at IS NOT NULL
                     AND prior.completed_at IS NOT NULL AND prior.status IN ('completed','finalizing')
                     AND m.seq<r.seq AND r.seq<u.seq
                     AND ((answer.role='assistant' AND length(trim(answer.content))>0
                           AND r.seq<answer.seq AND answer.seq<u.seq)
                       OR (prior.visible_final_message_id IS NULL AND prior.status='finalizing'
                           AND prior.recent_activity_kind='thin_ended' AND prior.terminal_reason='tool_result_unknown'
                           AND prior.completed_at<=u.created_at))
                     AND CASE WHEN json_valid(r.content) THEN json_extract(r.content,'$.status')=t.status
                         AND t.id=c.session_id||':'||json_extract(r.content,'$.tool_call_id') ELSE 0 END
                     AND NOT EXISTS(SELECT 1 FROM chat_run_controls other WHERE other.session_id=c.session_id
                         AND other.root_turn_id=c.root_turn_id AND other.run_instance_id<>c.run_instance_id
                         AND NOT COALESCE((? AND answer.id IS NOT NULL
                           AND other.status='completed' AND other.settled_at IS NOT NULL
                           AND other.cancel_requested_at IS NULL AND other.rowid<c.rowid
                           AND other.objective_id IS c.objective_id AND other.objective_revision<=c.objective_revision
                           AND NOT EXISTS (SELECT 1 FROM messages step JOIN tool_calls tool ON tool.message_id=step.id
                                          WHERE step.session_id=c.session_id AND step.seq>u.seq
                                            AND CASE WHEN json_valid(tool.metadata)
                                                THEN json_extract(tool.metadata,'$.write_owner.run') IS NOT c.run_instance_id
                                                ELSE 1 END)),0))
                     AND NOT EXISTS(SELECT 1 FROM thin_system_wake_roots WHERE root_turn_id=c.root_turn_id)
                     AND NOT EXISTS(SELECT 1 FROM queued_dispatch_messages q WHERE q.session_id=c.session_id
                         AND q.root_turn_id=c.root_turn_id AND (q.client_message_id IS NULL
                         OR q.client_message_id GLOB 'pm-*' OR q.client_message_id GLOB 'local-store-retry:*'))",
            ).bind(&trace).bind(&session).bind(root).bind(&run).bind(super::objective::current_process_instance()).bind(model_wake)
                .fetch_optional(&self.db).await.map_err(perr)? } else { None };
            if let Some(has_answer) = fresh {
                // A technical handoff is not a final answer. Never reopen its
                // unknown operation, or let it reserve a confirmed sibling's id.
                if !has_answer && !self.has_complete_receipt(&trace).await? {
                    return Err(perr("tool call already recorded"));
                }
                call.id = scoped;
                wire.insert(call.id.clone(), id);
                continue;
            }
            // Never dispatch an old action just because the model recycled
            // its id. An unrelated tool needs evidence it is new to this turn.
            let args = serde_json::from_str(&call.function.arguments).map_err(perr)?;
            let receipt_wake = super::tool_backend::is_receipt_wake(
                &session, root, &run, &call.function.name, &args,
            );
            if !restart && !receipt_wake { return Err(perr("tool call already recorded")); }
            let owners = super::thin_restart::receipt_owners(receipt_wake);
            let (action, _, exact, legacy_null) = super::tool_backend::thin_write_action(
                &session, root, &call.function.name, &args,
            );
            let binding: Option<i64> = sqlx::query_scalar(&format!(
                "SELECT CASE
                   WHEN t.tool_name=?1 AND json_extract(t.metadata,'$.write_owner.action') IN (?2,?7,?9) THEN 1
                   WHEN NOT ?8 AND t.tool_name<>?1 AND t.status='done' AND t.result IS NOT NULL AND t.error IS NULL
                     AND EXISTS(SELECT 1 FROM messages r WHERE r.id=t.id||':result'
                         AND r.session_id=m.session_id AND r.role='tool'
                         AND CASE WHEN json_valid(r.content) THEN json_extract(r.content,'$.status')='done'
                             AND t.id=m.session_id||':'||json_extract(r.content,'$.tool_call_id') ELSE 0 END)
                     AND NOT EXISTS(SELECT 1 FROM messages sibling JOIN tool_calls prior ON prior.message_id=sibling.id
                         WHERE sibling.session_id=m.session_id AND sibling.seq>=u.seq AND prior.tool_name=?1)
                     THEN 2 ELSE 0 END
                   FROM {owners}
                   JOIN messages u ON u.id=current.root_turn_id AND u.session_id=current.session_id AND u.role='user'
                   JOIN messages m ON m.session_id=current.session_id AND m.role='assistant'
                   JOIN tool_calls t ON t.message_id=m.id
                 WHERE current.session_id=?3 AND current.root_turn_id=?4 AND current.run_instance_id=?5
                   AND current.status='active' AND current.settled_at IS NULL
                   AND t.id=?6 AND m.seq>u.seq AND json_valid(t.metadata)
                   AND json_extract(t.metadata,'$.write_owner.run')=old.run_instance_id",
            )).bind(&call.function.name).bind(action).bind(&session).bind(root).bind(&run)
                .bind(if used { &local } else { &trace }).bind(exact).bind(receipt_wake).bind(legacy_null)
                .fetch_optional(&self.db).await.map_err(perr)?;
            call.id = match binding {
                Some(1) => format!("call_{}", Uuid::new_v4().simple()),
                Some(2) if !used => scoped,
                Some(2) if admission && self.has_complete_receipt(&local).await? => {
                    // The scoped id was spent by this same user turn before
                    // restart. Allocate exactly one more stable slot for it.
                    let next = format!("call_{}", &digest[32..]);
                    if sqlx::query_scalar::<_, bool>(
                        "SELECT EXISTS(SELECT 1 FROM tool_calls WHERE id=?)
                             OR EXISTS(SELECT 1 FROM thin_system_wake_roots WHERE root_turn_id=?)
                             OR EXISTS(SELECT 1 FROM queued_dispatch_messages WHERE session_id=? AND root_turn_id=?
                                AND (client_message_id IS NULL OR client_message_id GLOB 'pm-*'
                                     OR client_message_id GLOB 'local-store-retry:*'))"
                    ).bind(crate::trajectory::trace_record_id(&session,&next)).bind(root)
                        .bind(&session).bind(root).fetch_one(&self.db).await.map_err(perr)? {
                        return Err(perr("tool call already recorded"));
                    }
                    next
                }
                _ => return Err(perr("tool call already recorded")),
            };
            wire.insert(call.id.clone(), id);
        }
        Ok(wire)
    }

    async fn persist_steer(
        &self,
        root_turn_id: Option<&str>,
        capability: super::TurnCapability,
        content: &str,
        queue_id: Option<&str>,
    ) -> PersistResult<Option<String>> {
        match self.persist_steer_for_model(root_turn_id, capability, content, queue_id, None).await? {
            SteerResult::Continue { message_id, .. } => Ok(message_id),
            SteerResult::Rejected { error, .. } => Err(error),
        }
    }

    async fn persist_steer_for_model(
        &self,
        root_turn_id: Option<&str>,
        capability: super::TurnCapability,
        content: &str,
        queue_id: Option<&str>,
        workspace: Option<&std::path::Path>,
    ) -> PersistResult<SteerResult> {
        use crate::commands::chat::attachment_staging::{self, PublishedSteer, SteerBatch};
        if self.anonymous {
            return Ok(SteerResult::Continue { message_id: None, model_text: None });
        }
        let session = self.session_id.as_str();
        let owner = OWNER.try_with(|o| (o.session.clone(), o.run.clone())).ok();
        if owner.as_ref().is_some_and(|(bound, _)| bound != session) {
            return Err(perr("steer session changed"));
        }
        let binding = root_turn_id.zip(owner.as_ref().map(|(_, run)| run.as_str()));
        if binding.is_none() && queue_id.is_none() {
            return self
                .persist_message("user", content, None, None, None, None, None, None, None)
                .await.map(|message_id| SteerResult::Continue { message_id, model_text: None });
        }
        let id = Uuid::new_v4().to_string();
        // Prepare before taking the writer. The winning claim, message,
        // capability marker and document receipt commit together below.
        let prepared = match (workspace, binding, queue_id) {
            (Some(cwd), Some((root, run)), Some(queue)) => {
                SteerBatch::prepare(&self.db, session, root, run, queue, content, cwd, capability)
                    .await.map_err(|_| perr(attachment_staging::UNVERIFIED))?
            }
            _ => None,
        };
        let now = Utc::now().timestamp_millis();
        let mut tx = crate::storage::db::begin_write(&self.db)
            .await
            .map_err(perr)?;
        if let Some(key) = queue_id {
            if !crate::commands::interjections::claim_message_tx(&mut tx, session, key, content)
                .await
                .map_err(perr)?
            {
                tx.rollback().await.map_err(perr)?;
                return Ok(SteerResult::Continue { message_id: None, model_text: None });
            }
        }
        let mode: String = sqlx::query_scalar("SELECT delivery_mode FROM sessions WHERE id=?")
            .bind(session)
            .fetch_one(&mut *tx)
            .await
            .map_err(perr)?;
        sqlx::query(
            "INSERT INTO messages(id,session_id,role,content,created_at) VALUES (?,?,'user',?,?)",
        )
        .bind(&id)
        .bind(session)
        .bind(crate::trajectory::redact_derived_message_for_storage(
            content,
        ))
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(perr)?;
        // Legacy plain text can be unbound. Any staged document, in either
        // mode, must carry the original live executor and its capability.
        if mode != "legacy" || prepared.is_some() {
            let (root, run) = binding.ok_or_else(|| perr("steer requires a bound executor"))?;
            let kind = attachment_staging::steer_marker(capability);
            let linked = sqlx::query(
                "INSERT INTO gate_events(id,session_id,kind,content,message_id,created_at)
                 SELECT ?,r.session_id,?,r.run_instance_id,?,?
                 FROM chat_run_controls r JOIN chat_turn_state t USING(session_id,root_turn_id,objective_id)
                 WHERE r.session_id=? AND r.run_instance_id=? AND r.root_turn_id=?
                   AND r.created_process_instance=? AND r.status='active' AND r.settled_at IS NULL
                   AND r.cancel_requested_at IS NULL AND t.completed_at IS NULL AND t.terminal_reason IS NULL")
                .bind(Uuid::new_v4().to_string()).bind(kind).bind(&id).bind(now)
                .bind(session).bind(run).bind(root).bind(crate::agent::objective::current_process_instance())
                .execute(&mut *tx).await.map_err(perr)?;
            if linked.rows_affected() != 1 {
                tx.rollback().await.map_err(perr)?;
                return Err(perr("steer owner changed"));
            }
        }
        let staged = if let Some(batch) = prepared {
            let result = batch.publish(&mut tx, &id).await.map_err(|_| perr(attachment_staging::UNVERIFIED))?;
            if let PublishedSteer::Failed = result {
                // The original instruction is in the transcript. A later
                // root must never retry this queue item against a new file.
                let root = root_turn_id.ok_or_else(|| perr("missing steer root"))?;
                let key = queue_id.ok_or_else(|| perr("missing steer queue id"))?;
                let client_message_id: Option<String> = sqlx::query_scalar(
                    "SELECT client_message_id FROM pending_steer_messages
                     WHERE session_id=? AND id=? AND status='delivered'"
                ).bind(session).bind(key).fetch_one(&mut *tx).await.map_err(perr)?;
                if mode == "legacy" {
                    let (_, run) = binding.ok_or_else(|| perr("missing steer owner"))?;
                    stop_legacy_document(&mut tx, session, root, run, now).await.map_err(perr)?;
                    tx.commit().await.map_err(perr)?;
                    super::turn_view::changed(session);
                } else if let Err(error) = super::thin_state::stop_interrupted_restart(
                    &self.db, tx, session, root, attachment_staging::UNVERIFIED,
                ).await {
                    // A worker notification can fail after commit. Never
                    // acknowledge a failed transaction or an unrelated stop.
                    let committed: bool = sqlx::query_scalar(
                        "SELECT EXISTS(SELECT 1 FROM messages m JOIN chat_turn_state t USING(session_id)
                         JOIN pending_steer_messages q USING(session_id)
                         WHERE m.id=? AND m.session_id=? AND t.root_turn_id=? AND t.completed_at IS NOT NULL
                           AND t.terminal_reason=? AND q.id=? AND q.status='delivered')"
                    ).bind(&id).bind(session).bind(root).bind(attachment_staging::UNVERIFIED).bind(key)
                     .fetch_one(&self.db).await.map_err(perr)?;
                    if !committed {
                        return Err(perr(error));
                    }
                    tracing::warn!(%error, "steer rejection notification failed after commit");
                }
                self.touch_session(now).await;
                return Ok(SteerResult::Rejected {
                    message_id: id, client_message_id, root_turn_id: root.to_owned(),
                    error: perr(attachment_staging::UNVERIFIED),
                });
            }
            if let PublishedSteer::Document(temp, model) = result { Some((temp, model)) } else { None }
        } else {
            None
        };
        tx.commit().await.map_err(perr)?;
        let model_text = staged.map(|(temp, text)| {
            let _ = temp.keep();
            text
        });
        self.touch_session(now).await;
        Ok(SteerResult::Continue { message_id: Some(id), model_text })
    }

    async fn persist_message(
        &self,
        role: &str,
        content: &str,
        input_tokens: Option<i64>,
        output_tokens: Option<i64>,
        tool_calls: Option<&[ToolCall]>,
        reasoning_content: Option<&str>,
        endpoint_id: Option<&str>,
        model_id: Option<&str>,
        usage_request_id: Option<&str>,
    ) -> PersistResult<Option<String>> {
        // Anonymous runs never touch the DB — the assistant turn lives only in
        // the in-memory `messages` vec for the rest of this run. The `None`
        // return is load-bearing: callers key mark_rejected_candidate /
        // tool-start off the id.
        if self.anonymous {
            return Ok(None);
        }
        let msg_id = Uuid::new_v4().to_string();
        let now = Utc::now().timestamp_millis();
        let persisted_content = crate::trajectory::redact_derived_message_for_storage(content);
        let persisted_reasoning =
            reasoning_content.map(crate::trajectory::redact_derived_message_for_storage);
        let tool_calls_json = tool_calls
            .filter(|tcs| !tcs.is_empty())
            .map(|tcs| crate::trajectory::redact_tool_calls_for_storage(tcs).unwrap_or_default());

        // The loop declares every tool before dispatching the first one.
        // Reject a conflicting batch before writing any part of its transcript.
        let owner = OWNER.try_with(|o| (o.session.clone(), o.run.clone())).ok();
        let mut batch = None;
        if let (Some(calls), Some((session, run))) = (tool_calls.filter(|c| !c.is_empty()), owner) {
            let mut ids = std::collections::HashSet::new();
            if session != self.session_id || calls.iter().any(|c| !ids.insert(c.id.as_str())) {
                return Err(perr("invalid tool batch identity"));
            }
            let mut tx = crate::storage::db::begin_write(&self.db).await.map_err(perr)?;
            let valid: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM chat_run_controls WHERE session_id=? AND run_instance_id=?
                    AND settled_at IS NULL AND status IN ('active','cancel_requested'))
                 AND NOT EXISTS(SELECT 1 FROM json_each(?) i
                    JOIN tool_calls t ON t.id=?||':'||json_extract(i.value,'$.id'))")
                .bind(&session).bind(run).bind(&tool_calls_json).bind(&session)
                .fetch_one(&mut *tx).await.map_err(perr)?;
            if !valid { return Err(perr("tool batch owner changed or call already recorded")); }
            batch = Some(tx);
        }
        let insert = sqlx::query(
            "INSERT INTO messages (id, session_id, role, content, endpoint_id, model_id, input_tokens, output_tokens, tool_calls, reasoning_content, usage_request_id, created_at) \
             VALUES (?,?,?,?,?,?,?,?,?,?,?,?)",
        )
        .bind(&msg_id)
        .bind(&self.session_id)
        .bind(role)
        .bind(persisted_content)
        .bind(endpoint_id)
        .bind(model_id)
        .bind(input_tokens)
        .bind(output_tokens)
        .bind(tool_calls_json)
        .bind(persisted_reasoning)
        .bind(usage_request_id)
        .bind(now);
        if let Some(mut tx) = batch {
            insert.execute(&mut *tx).await.map_err(perr)?;
            tx.commit().await.map_err(perr)?;
            // Only the current batch can still receive execution metadata.
            OWNER.with(|owner| owner.fresh.borrow_mut().clear());
        } else {
            insert.execute(&self.db).await.map_err(perr)?;
        }
        self.touch_session(now).await;
        Ok(Some(msg_id))
    }

    async fn persist_gate_message(&self, content: &str, state: &str) -> PersistResult<()> {
        if self.anonymous {
            return Ok(());
        }
        if is_gate_control_state(state) {
            return self.record_gate_event(state, content, None).await;
        }
        // What's left is user-facing: a warning, a runtime notice, or a turn
        // error. Notices are internal provenance rather than new user intent,
        // so they stay role=system and out of replay.
        let role = if state == "turn_notice" {
            "system"
        } else {
            "user"
        };
        sqlx::query(
            "INSERT INTO messages (id, session_id, role, content, completion_state, created_at) \
             VALUES (?,?,?,?,?,?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(&self.session_id)
        .bind(role)
        .bind(content)
        .bind(state)
        .bind(Utc::now().timestamp_millis())
        .execute(&self.db)
        .await
        .map_err(perr)?;
        Ok(())
    }

    async fn persist_gate_message_once(
        &self,
        marker: &str,
        content: &str,
        state: &str,
    ) -> PersistResult<bool> {
        if self.anonymous {
            return Ok(false);
        }
        let marker_id = format!("notice-marker:{}:{marker}", self.session_id);
        let mut tx = crate::storage::db::begin_write(&self.db).await.map_err(perr)?;
        let inserted = if is_gate_control_state(state) {
            sqlx::query(
                "INSERT OR IGNORE INTO gate_events \
                 (id, session_id, kind, content, message_id, created_at) \
                 VALUES (?,?,?,?,NULL,?)",
            )
            .bind(&marker_id)
            .bind(&self.session_id)
            .bind(state)
            .bind(content)
            .bind(Utc::now().timestamp_millis())
            .execute(&mut *tx)
            .await
            .map_err(perr)?
            .rows_affected()
        } else {
            sqlx::query(
                "INSERT OR IGNORE INTO gate_events \
                 (id, session_id, kind, content, message_id, created_at) \
                 VALUES (?,?,'notice_marker',?,NULL,?)",
            )
            .bind(&marker_id)
            .bind(&self.session_id)
            .bind(marker)
            .bind(Utc::now().timestamp_millis())
            .execute(&mut *tx)
            .await
            .map_err(perr)?
            .rows_affected()
        };
        if inserted == 0 {
            tx.rollback().await.map_err(perr)?;
            return Ok(false);
        }
        if !is_gate_control_state(state) {
            let role = if state == "turn_notice" {
                "system"
            } else {
                "user"
            };
            sqlx::query(
                "INSERT INTO messages \
                 (id, session_id, role, content, completion_state, created_at) \
                 VALUES (?,?,?,?,?,?)",
            )
            .bind(Uuid::new_v4().to_string())
            .bind(&self.session_id)
            .bind(role)
            .bind(content)
            .bind(state)
            .bind(Utc::now().timestamp_millis())
            .execute(&mut *tx)
            .await
            .map_err(perr)?;
        }
        tx.commit().await.map_err(perr)?;
        Ok(true)
    }

    async fn root_turn_tool_call_count(&self, root_turn_id: &str) -> PersistResult<usize> {
        if self.anonymous {
            return Ok(0);
        }
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*)
             FROM tool_calls tc
             JOIN messages assistant ON assistant.id = tc.message_id
             WHERE assistant.session_id = ?
               AND assistant.rowid > COALESCE(
                 (SELECT rowid FROM messages WHERE id = ? AND session_id = ?),
                 9223372036854775807
               )
               AND assistant.rowid < COALESCE(
                 (
                   SELECT MIN(next_user.rowid)
                   FROM messages next_user
                   WHERE next_user.session_id = ?
                     AND next_user.role = 'user'
                     AND (next_user.completion_state IS NULL OR next_user.completion_state = '')
                     AND EXISTS (
                       SELECT 1 FROM chat_turn_state registered_root
                       WHERE registered_root.root_turn_id = next_user.id
                     )
                     AND next_user.rowid > (
                       SELECT rowid FROM messages WHERE id = ? AND session_id = ?
                     )
                 ),
                 9223372036854775807
               )",
        )
        .bind(&self.session_id)
        .bind(root_turn_id)
        .bind(&self.session_id)
        .bind(&self.session_id)
        .bind(root_turn_id)
        .bind(&self.session_id)
        .fetch_one(&self.db)
        .await
        .map_err(perr)?;
        Ok(count.max(0) as usize)
    }

    /// Record that the gate rejected this assistant turn as a premature final
    /// answer. The assistant row itself is left exactly as written — a control
    /// loop does not get to rewrite what already happened. The rejection is an
    /// annotation beside the conversation, and `load_agent_history` reads it to
    /// keep rejected drafts out of the model's replayed context.
    async fn mark_rejected_candidate(&self, message_id: Option<&str>) -> PersistResult<()> {
        let Some(message_id) = message_id else {
            return Ok(());
        };
        if self.anonymous {
            return Ok(());
        }
        self.record_gate_event("rejected_candidate", "", Some(message_id))
            .await
    }

    async fn record_tool_call_started(
        &self,
        message_id: &str,
        tool_call: &ToolCall,
    ) -> PersistResult<()> {
        if self.anonymous {
            return Ok(());
        }
        let args = serde_json::from_str(&tool_call.function.arguments).unwrap_or_default();
        let trace = crate::trajectory::trace_record_id(&self.session_id, &tool_call.id);
        let attempt = uuid::Uuid::new_v4().to_string();
        let owner = OWNER.try_with(|owner| {
            if owner.session != self.session_id { return None; }
            Some(serde_json::json!({"write_owner":{"run":owner.run,"attempt":attempt}}).to_string())
        }).ok().flatten();
        let inserted = crate::trajectory::record_bound_start(
            &self.db, &self.session_id, message_id, &tool_call.id, &tool_call.function.name, &args, owner,
        ).await.map_err(perr)?;
        if inserted {
            let _ = OWNER.try_with(|owner| {
                if owner.session == self.session_id {
                    owner.fresh.borrow_mut().insert(trace.clone(), FailedWrite {
                        db: self.db.clone(), trace, message: message_id.into(), attempt, started: 0,
                    });
                }
            });
        }
        Ok(())
    }

    async fn tool_execution_started_at_ms(&self, tool_call: &ToolCall, now_ms: u64) -> PersistResult<u64> {
        if self.anonymous {
            return Ok(now_ms);
        }
        let id = crate::trajectory::trace_record_id(&self.session_id, &tool_call.id);
        let mut tx = crate::storage::db::begin_write(&self.db).await.map_err(perr)?;
        check_tool_owner(&mut tx, &self.session_id, &id, ToolWrite::Dispatch).await.map_err(perr)?;
        let started: i64 = sqlx::query_scalar(
            "UPDATE tool_calls SET metadata = json_set(COALESCE(metadata, '{}'), \
             '$.execution_started_at_ms', COALESCE(json_extract(metadata, '$.execution_started_at_ms'), ?)) \
             WHERE id = ? RETURNING json_extract(metadata, '$.execution_started_at_ms')",
        )
        .bind(now_ms.min(i64::MAX as u64) as i64)
        .bind(id)
        .fetch_one(&mut *tx)
        .await
        .map_err(perr)?;
        tx.commit().await.map_err(perr)?;
        let _ = OWNER.try_with(|owner| {
            let mut fresh = owner.fresh.borrow_mut();
            let trace = crate::trajectory::trace_record_id(&self.session_id, &tool_call.id);
            if let Some(entry) = fresh.get_mut(&trace) {
                // Keep the identity for metadata even when an ambiguous start
                // disqualifies this attempt from deferred lock-error settlement.
                entry.started = if entry.started == 0 { started } else { -1 };
            }
        });
        Ok(started.max(0) as u64)
    }

    async fn record_tool_call_outcome(
        &self,
        tool_call: &ToolCall,
        status: &str,
        result: Option<&str>,
        error: Option<&str>,
        duration_ms: u64,
    ) -> PersistResult<()> {
        self.record_tool_call_receipt(tool_call, status, result, error, duration_ms, None).await
    }

    async fn record_tool_call_receipt(
        &self,
        tool_call: &ToolCall,
        status: &str,
        result: Option<&str>,
        error: Option<&str>,
        duration_ms: u64,
        metadata: Option<&serde_json::Value>,
    ) -> PersistResult<()> {
        if self.anonymous {
            return Ok(());
        }
        // Only completed tool outputs reach this boundary. Their text is data,
        // never evidence of a local storage failure.
        let write = crate::trajectory::record_terminal_tool_receipt(
            &self.db,
            &self.session_id,
            &tool_call.id,
            status,
            result,
            error,
            duration_ms.min(i64::MAX as u64) as i64,
            metadata,
        ).await;
        let _ = OWNER.try_with(|owner| {
            let trace = crate::trajectory::trace_record_id(&self.session_id, &tool_call.id);
            // Keep the binding for any later annotation of this same attempt.
            if write.is_ok() { return; }
            if let Some(item) = owner.fresh.borrow_mut().remove(&trace) {
                if item.started > 0 && matches!(status, "done" | "error" | "blocked" | "waiting")
                    && write.as_ref().is_err_and(|e| crate::storage::db::is_lock_contention_message(&e.to_string())) {
                    if let Ok(mut list) = owner.failed.lock() { list.push(item); }
                }
            }
        });
        write.map_err(perr)
    }

    async fn record_tool_call_metadata(
        &self,
        tool_call: &ToolCall,
        metadata: &serde_json::Value,
    ) -> PersistResult<()> {
        if self.anonymous {
            return Ok(());
        }
        crate::trajectory::record_tool_call_metadata(
            &self.db,
            &self.session_id,
            &tool_call.id,
            metadata,
        )
        .await
        .map_err(perr)
    }

    async fn persist_cancelled_tool_batch(
        &self,
        remaining: &[ToolCall],
    ) -> PersistResult<Vec<String>> {
        // Delegates to the already-extracted free fn (tested at mod.rs:4379);
        // the content strings come back even in anonymous runs (UI path needs
        // them), only the per-item DB write is anonymous-gated.
        super::persist_cancelled_tool_batch(&self.db, &self.session_id, self.anonymous, remaining)
            .await
            .map_err(perr)
    }

    async fn record_usage(&self, row: UsageRow<'_>) -> PersistResult<bool> {
        if self.anonymous {
            return Ok(false);
        }
        let mut event = crate::commands::costs::UsageEventInput {
            request_id: row.request_id,
            session_id: row.session_id.to_string(),
            task_id: row.task_id,
            surface: row.surface.to_string(),
            provider: row.provider,
            endpoint: row.endpoint.to_string(),
            model: row.model.to_string(),
            input_tokens: row.input_tokens,
            output_tokens: row.output_tokens,
            reasoning_tokens: row.reasoning_tokens,
            cached_tokens: row.cached_tokens,
            actual_cost_usd: row.actual_cost_usd,
            estimated_cost_usd: None,
            cost_source: row.cost_source,
            created_at: None,
        };
        // M286 R5: For the OpenAI USD-billed API route, persist a price-table
        // estimate into the usage row when the provider did not send an actual
        // cost. This keeps the USD ledger, the dashboard and the per-request
        // event in sync, and replaces the previous 'unknown' source.
        if event.actual_cost_usd.is_none()
            && crate::agent::openai_api::is_usd_endpoint(&event.endpoint)
        {
            let est = crate::agent::openai_api::estimate_cost_usd(
                &event.model,
                event.input_tokens,
                event.cached_tokens,
                event.output_tokens,
            );
            event.estimated_cost_usd = Some(est);
            if event.cost_source == "unknown" {
                event.cost_source = "model_price_estimate".into();
            }
        }
        let inserted = crate::commands::costs::record_usage_event(&self.db, event)
            .await
            .map_err(perr)?;
        // CNY persistence and deduplicated accumulation belong to the shared
        // recorder, including non-agent callers and provider USD events.
        Ok(inserted)
    }
}

#[cfg(test)]
mod tests {
    //! `SqlitePersistence` owns no `AppHandle`, so these construct it from a
    //! bare in-memory pool — the #166-safe pattern — and lock the invariants the
    //! delegators depend on: a written gate row, and the anonymous no-op path.
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;

    async fn recycled_id_fixture(session: &str, unknown: bool, multiple: bool) {
        use crate::agent::{objective, thin_state};
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        crate::commands::queued_delivery::ensure_schema(&db).await.unwrap();
        sqlx::raw_sql(&format!("
            CREATE TABLE IF NOT EXISTS thin_system_wake_roots(root_turn_id TEXT PRIMARY KEY);
            INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode)
                VALUES ('{session}','fixture','/synthetic','fixture',1,1,'thin');
            INSERT INTO messages(id,session_id,role,content,created_at)
                VALUES ('first','{session}','user','first',1),('m','{session}','assistant','',2);
            INSERT INTO chat_run_controls(run_instance_id,session_id,root_turn_id,status,created_process_instance,created_at,updated_at,settled_at)
                VALUES ('prior','{session}','first','completed','old',1,3,3);
            INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at,terminal_reason)
                VALUES ('first','{session}','waiting','waiting',1,3,'tool_result_unknown');"))
            .execute(&db).await.unwrap();
        for (id, status) in [("zero","done"),("other",if unknown { "waiting" } else { "done" })] {
            crate::trajectory::record_bound_start(&db, session, "m", id, "read_file", &serde_json::json!({}),
                Some(serde_json::json!({"write_owner":{"run":"prior","attempt":id}}).to_string())).await.unwrap();
            crate::trajectory::record_terminal_tool_outcome(&db, session, id, status, Some("fixture"), None, 1).await.unwrap();
        }
        if unknown {
            thin_state::settle_outcome(&db, session, "first", false, false, "", "PlatformIncident", None).await.unwrap();
        } else {
            sqlx::raw_sql(&format!("INSERT INTO messages(id,session_id,role,content,created_at)
                VALUES ('answer','{session}','assistant','Done',3);
                UPDATE chat_turn_state SET terminal_reason='completed',completed_at=3,status='finalizing',
                visible_final_message_id='answer' WHERE root_turn_id='first';")).execute(&db).await.unwrap();
        }
        let at = Utc::now().timestamp_millis() + 1;
        sqlx::raw_sql(&format!("INSERT INTO messages(id,session_id,role,content,created_at)
            VALUES ('second','{session}','user','new request',{at});
            INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at)
            VALUES ('second','{session}','working','working',{at},{at});")).execute(&db).await.unwrap();
        let job = objective::ObjectiveStore::new(db.clone()).ensure_chat_objective(
            session, "second", objective::ObjectiveKind::LocalMutation, "validated_change",
        ).await.unwrap();
        let journal = SqlitePersistence { db:db.clone(), session_id:session.into(), anonymous:false };
        let bind = |name: &str| serde_json::from_value::<ToolCall>(serde_json::json!({
            "id":"zero","type":"function","function":{"name":name,"arguments":"{}"}
        })).unwrap();
        if !unknown {
            // The new user waited for a model before their first tool. A
            // provider can then restart its counter at the previous turn's id.
            sqlx::query("INSERT INTO chat_run_controls(run_instance_id,session_id,root_turn_id,objective_id,
                objective_revision,status,created_process_instance,created_at,updated_at,settled_at)
                VALUES ('paused',?,'second',?,?,'completed','previous',4,5,5)")
                .bind(session).bind(&job.id).bind(job.revision).execute(&db).await.unwrap();
        }
        for restart in [false, true] {
            let control = crate::ChatRunControl::pending();
            if restart {
                sqlx::raw_sql(&format!("UPDATE chat_run_controls SET status='completed',settled_at=6,
                        created_process_instance='previous' WHERE root_turn_id='second';
                    CREATE TABLE thin_restart_claims(session_id TEXT,root_turn_id TEXT,claimed_at INTEGER);
                    CREATE TABLE thin_restart_interruptions(session_id TEXT,root_turn_id TEXT,process_instance TEXT);
                    INSERT INTO thin_restart_claims VALUES ('{session}','second',7);
                    INSERT INTO thin_restart_interruptions VALUES ('{session}','second','previous');"))
                    .execute(&db).await.unwrap();
            }
            crate::commands::chat::bind_thin_restart(&db,&control,session,"second",&job.id,job.revision)
                .await.unwrap();
            crate::register_session_executor(session,&control);
            with_write_owner(Some(&control.cancel), async {
                if !unknown && !restart {
                    for name in ["read_file", "list_dir", "grep", "bash", "write_file", "edit_file"] {
                        assert!(journal.bind_restart_tool_ids("second", &mut [bind(name)]).await.is_err());
                        let mut calls = [bind(name)];
                        let owner = (session.to_owned(), "second".to_owned(), control.run_instance_id.clone());
                        let wire = crate::agent::thin_restart::MODEL_WAKE
                            .scope(owner, journal.bind_restart_tool_ids("second", &mut calls))
                            .await.unwrap_or_else(|e| panic!("fresh user first {name} after model wake: {e:?}"));
                        assert_ne!(calls[0].id, "zero");
                        assert_eq!(wire.get(&calls[0].id).map(String::as_str), Some("zero"));
                    }
                    let owner = (session.to_owned(), "second".to_owned(), control.run_instance_id.clone());
                    let wrong = (session.to_owned(), "second".to_owned(), "another-run".to_owned());
                    let wake = &crate::agent::thin_restart::MODEL_WAKE;
                    assert!(wake.scope(wrong, journal.bind_restart_tool_ids("second", &mut [bind("read_file")])).await.is_err());
                    sqlx::query("UPDATE chat_run_controls SET cancel_requested_at=5 WHERE run_instance_id='paused'")
                        .execute(&db).await.unwrap();
                    assert!(wake.scope(owner.clone(), journal.bind_restart_tool_ids("second", &mut [bind("bash")])).await.is_err());
                    sqlx::query("UPDATE chat_run_controls SET cancel_requested_at=NULL WHERE run_instance_id='paused'")
                        .execute(&db).await.unwrap();
                    if multiple {
                        // The first call has been persisted by this executor. A
                        // provider using a counter can now recycle the next id too.
                        let mut calls = [bind("read_file")];
                        wake.scope(owner.clone(), journal.bind_restart_tool_ids("second", &mut calls)).await.unwrap();
                        let m = journal.persist_message("assistant","",None,None,Some(&calls),None,None,None,None).await.unwrap().unwrap();
                        journal.record_tool_call_started(&m,&calls[0]).await.unwrap();
                        journal.record_tool_call_outcome(&calls[0],"done",Some("current"),None,1).await.unwrap();
                        let mut next = [ToolCall { id:"other".into(), ..bind("list_dir") }];
                        let wire = wake.scope(owner.clone(), journal.bind_restart_tool_ids("second", &mut next))
                            .await.expect("next recycled id after current wake executor persisted its own first tool");
                        assert_ne!(calls[0].id, next[0].id);
                        assert_eq!(wire.get(&next[0].id).map(String::as_str), Some("other"));
                        assert!(wake.scope(owner.clone(), journal.bind_restart_tool_ids("second", &mut [bind("read_file")])).await.is_err());
                        // Unknown ownership and a previous executor's action must
                        // both block fresh allocation even for another provider id.
                        for data in [None, Some("not-json"), Some("{}"), Some(r#"{"write_owner":{"run":"paused"}}"#)] {
                            sqlx::query("UPDATE tool_calls SET metadata=? WHERE message_id=?")
                                .bind(data).bind(&m).execute(&db).await.unwrap();
                            let mut other = [ToolCall { id:"other".into(), ..bind("list_dir") }];
                            assert!(wake.scope(owner.clone(), journal.bind_restart_tool_ids("second", &mut other)).await.is_err());
                        }
                        return;
                    }
                    sqlx::query("DELETE FROM chat_run_controls WHERE run_instance_id='paused'")
                        .execute(&db).await.unwrap();
                }
                if unknown {
                    assert!(journal.bind_restart_tool_ids("second", &mut [ToolCall { id:"other".into(), ..bind("list_dir") }]).await.is_err());
                    sqlx::query("UPDATE messages SET created_at=1 WHERE id='second'").execute(&db).await.unwrap();
                    assert!(journal.bind_restart_tool_ids("second",&mut [bind("list_dir")]).await.is_err());
                    sqlx::query("UPDATE messages SET created_at=? WHERE id='second'").bind(at).execute(&db).await.unwrap();
                }
                if unknown || restart {
                    sqlx::query("INSERT INTO thin_system_wake_roots VALUES ('second')").execute(&db).await.unwrap();
                    assert!(journal.bind_restart_tool_ids("second", &mut [bind("list_dir")]).await.is_err());
                    sqlx::query("DELETE FROM thin_system_wake_roots").execute(&db).await.unwrap();
                    sqlx::query("UPDATE messages SET content=json_set(content,'$.content','changed') WHERE role='tool'").execute(&db).await.unwrap();
                    assert!(journal.bind_restart_tool_ids("second", &mut [bind("list_dir")]).await.is_err());
                    sqlx::query("UPDATE messages SET content=json_set(content,'$.content','fixture') WHERE role='tool'").execute(&db).await.unwrap();
                }
                if restart {
                    assert!(journal.bind_restart_tool_ids("second",&mut [bind("read_file")]).await.is_err());
                }
                let mut calls = [bind(if restart { "list_dir" } else { "read_file" })];
                let wire = journal.bind_restart_tool_ids("second",&mut calls).await
                    .expect("a complete independent receipt must not reserve the provider id");
                assert_eq!(wire.get(&calls[0].id).map(String::as_str), Some("zero"));
                let m = journal.persist_message("assistant","",None,None,Some(&calls),None,None,None,None).await.unwrap().unwrap();
                journal.record_tool_call_started(&m,&calls[0]).await.unwrap();
                journal.record_tool_call_outcome(&calls[0],"done",Some("fixture"),None,1).await.unwrap();
                assert!(journal.bind_restart_tool_ids("second",&mut [bind("list_dir")]).await.is_err());
                if restart {
                    assert!(journal.bind_restart_tool_ids("second",&mut [bind("new_name")]).await.is_err());
                }
            }).await;
            crate::unregister_session_executor(session,&control);
            if unknown || multiple { break; }
        }
    }

    #[tokio::test]
    async fn complete_sibling_can_reuse_id_after_unknown_handoff() {
        recycled_id_fixture("new-after-unknown", true, false).await;
    }

    #[tokio::test]
    async fn restarted_second_turn_can_change_tools_after_reusing_an_id() {
        recycled_id_fixture("restart-second", false, false).await;
    }

    #[tokio::test]
    async fn model_wake_allows_sequential_ids_only_from_the_current_executor() {
        recycled_id_fixture("wake-multiple", false, true).await;
    }


    async fn receipt_fixture() -> (SqlitePersistence, ToolCall, Owner) {
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql("
            INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at) VALUES ('s','fixture','/synthetic','fixture',1,1);
            INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('m','s','assistant','',1);
            INSERT INTO chat_run_controls(run_instance_id,session_id,status,created_process_instance,created_at,updated_at)
              VALUES ('r','s','active','p',1,1);
        ").execute(&db).await.unwrap();
        let call = serde_json::from_value(serde_json::json!({
            "id":"one", "type":"function", "function":{"name":"fixture","arguments":"{}"}
        })).unwrap();
        (SqlitePersistence { db, session_id: "s".into(), anonymous: false }, call,
         Owner { session: "s".into(), run: "r".into(), failed: Default::default(), fresh: Default::default() })
    }

    #[tokio::test]
    async fn legacy_steer_does_not_require_a_thin_restart_owner() {
        let (p, _, owner) = receipt_fixture().await;
        OWNER
            .scope(owner, async {
                let msg = p
                    .persist_steer(
                        Some("unbound"),
                        crate::agent::TurnCapability::Implement,
                        "continue",
                        None,
                    )
                    .await;
                assert!(matches!(msg, Ok(Some(_))));
                let events: i64 = sqlx::query_scalar("SELECT count(*) FROM gate_events")
                    .fetch_one(&p.db)
                    .await
                    .unwrap();
                assert_eq!(events, 0);
            })
            .await;
    }

    #[tokio::test]
    async fn steer_crash_after_snapshot_keeps_uncommitted_rows_pending() {
        use crate::agent::TurnCapability::Implement;
        use crate::commands::interjections::{persist_steer, SessionSteerInbox};
        use codefactory_agent_loop::services::SteerInbox;
        const CHILD: &str = "CF_STEER_CRASH_AT_SNAPSHOT";
        let inbox = |db| SessionSteerInbox {
            queue: Default::default(),
            session_id: "s".into(),
            delivery_authorized: false,
            db: Some(db),
        };
        if let Some(url) = std::env::var_os(CHILD) {
            let db = crate::storage::db::connect(url.to_str().unwrap())
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at)
                         VALUES ('s','fixture','/synthetic','fixture',1,1)",
            )
            .execute(&db)
            .await
            .unwrap();
            for (id, text) in [("z", "first"), ("a", "second"), ("m", "last")] {
                persist_steer(&db, "s", id, text, Some(id)).await.unwrap();
            }
            // Two messages in the same millisecond, then a clock rollback.
            sqlx::query(
                "UPDATE pending_steer_messages SET created_at=CASE id WHEN 'm' THEN 1 ELSE 2 END",
            )
            .execute(&db)
            .await
            .unwrap();
            assert_eq!(inbox(db).pending().await.unwrap().len(), 3);
            std::process::exit(73);
        }

        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite:{}?mode=rwc", dir.path().join("steers.db").display());
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "agent::persistence::tests::steer_crash_after_snapshot_keeps_uncommitted_rows_pending"])
            .env(CHILD, &url).output().unwrap();
        assert_eq!(child.status.code(), Some(73), "{child:?}");
        let db = crate::storage::db::connect(&url).await.unwrap();
        let journal = SqlitePersistence {
            db: db.clone(),
            session_id: "s".into(),
            anonymous: false,
        };
        let reader = inbox(db.clone());
        let rows = reader.pending().await.unwrap();
        assert_eq!(
            rows.iter()
                .map(|item| item.content.as_str())
                .collect::<Vec<_>>(),
            ["first", "second", "last"]
        );
        for item in &rows {
            let key = item.queue_id.as_deref();
            assert!(journal
                .persist_steer(None, Implement, &item.content, key)
                .await
                .unwrap()
                .is_some());
            assert!(journal
                .persist_steer(None, Implement, &item.content, key)
                .await
                .unwrap()
                .is_none());
        }
        assert!(reader.pending().await.unwrap().is_empty());
        let history = sqlx::query_scalar::<_, String>(
            "SELECT content FROM messages WHERE session_id='s' AND role='user' ORDER BY rowid",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(history, ["first", "second", "last"]);
        db.close().await;
    }

    #[tokio::test]
    async fn pending_steer_commits_once_and_does_not_consume_stale_content() {
        use crate::agent::TurnCapability::Implement;
        use crate::commands::interjections::{persist_steer, unrecovered_steers};
        let (p, _, _) = receipt_fixture().await;
        persist_steer(&p.db, "s", "first", "same", Some("one"))
            .await
            .unwrap();
        persist_steer(&p.db, "s", "second", "same", Some("two"))
            .await
            .unwrap();
        assert!(p
            .persist_steer(None, Implement, "other", Some("first"))
            .await
            .unwrap()
            .is_none());
        let (a, b) = tokio::join!(
            p.persist_steer(None, Implement, "same", Some("first")),
            p.persist_steer(None, Implement, "same", Some("first")),
        );
        assert_ne!(a.unwrap().is_some(), b.unwrap().is_some());
        let left = unrecovered_steers(&p.db, "s").await.unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id, "second");
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM messages WHERE role='user'")
            .fetch_one(&p.db)
            .await
            .unwrap();
        assert_eq!(count, 1);
    }

    async fn steer_fixture() -> (SqlitePersistence, Owner, String) {
        let (p, _, owner) = receipt_fixture().await;
        sqlx::query("UPDATE sessions SET delivery_mode='thin' WHERE id='s'")
            .execute(&p.db)
            .await
            .unwrap();
        sqlx::raw_sql(
            "INSERT INTO messages(id,session_id,role,content,created_at)
            VALUES ('turn','s','user','Make a local change',2);
            INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at)
            VALUES ('turn','s','running','running',2,2);",
        )
        .execute(&p.db)
        .await
        .unwrap();
        let job = crate::agent::objective::ObjectiveStore::new(p.db.clone())
            .ensure_chat_objective(
                "s",
                "turn",
                crate::agent::objective::ObjectiveKind::LocalMutation,
                "validated_change",
            )
            .await
            .unwrap();
        sqlx::query("UPDATE chat_turn_state SET objective_id=?")
            .bind(&job.id)
            .execute(&p.db)
            .await
            .unwrap();
        sqlx::query("UPDATE chat_run_controls SET root_turn_id='turn',objective_id=?,objective_revision=?,created_process_instance=?")
            .bind(&job.id).bind(job.revision).bind(crate::agent::objective::current_process_instance())
            .execute(&p.db).await.unwrap();
        (p, owner, job.id)
    }

    async fn git_steer_fixture(tmp: &std::path::Path) -> (SqlitePersistence, Owner, String, std::path::PathBuf, String) {
        use crate::agent::execution_workspace::{allocate_or_attach, ExecutionWorkspaceRequest};
        use crate::commands::chat::turn_directory::identity;
        use crate::util::no_window::NoWindow;
        let (p, owner, objective) = steer_fixture().await;
        let src = tmp.join("src");
        std::fs::create_dir(&src).unwrap();
        for args in [&["init", "-b", "main"][..], &["commit", "--allow-empty", "-m", "test"]] {
            let out = std::process::Command::new("git").no_window()
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false"])
                .args(args).current_dir(&src).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        }
        sqlx::query("UPDATE sessions SET cwd=?,delivery_mode='legacy' WHERE id='s'")
            .bind(src.to_str().unwrap()).execute(&p.db).await.unwrap();
        let work = allocate_or_attach(&p.db, ExecutionWorkspaceRequest {
            objective_id: objective.clone(),
            session_id: Some("s".into()),
            source_cwd: src.clone(),
            workspace_container: tmp.join("managed"),
            process_instance: crate::agent::objective::current_process_instance(),
        }).await.unwrap().worktree_path;
        let binding = serde_json::json!({
            "source": identity(&src).unwrap(), "execution": identity(&work).unwrap(), "objective": objective
        });
        sqlx::query("INSERT INTO gate_events(id,session_id,kind,content,created_at)
                     VALUES ('turn-directory:turn','s','turn_directory',?,1)")
            .bind(binding.to_string()).execute(&p.db).await.unwrap();
        let input = src.join(".codefactory/attachments/extra file.txt");
        std::fs::create_dir_all(input.parent().unwrap()).unwrap();
        let path = input.to_str().unwrap();
        let text = format!("- [extra](<file://{path}>) (0.1 KB) — 本地路径: {path}");
        (p, owner, objective, work, text)
    }

    async fn legacy_git_steer(tmp: &std::path::Path) -> (SqlitePersistence, Owner, String, std::path::PathBuf, String) {
        let (p, owner, objective, work, text) = git_steer_fixture(tmp).await;
        crate::commands::interjections::persist_steer(&p.db, "s", "one", &text, Some("client")).await.unwrap();
        (p, owner, objective, work, text)
    }

    // Exercise the durable inbox in the order used by the agent loop. A
    // read-only correction can accompany an upload or precede a later one.
    async fn review_steer_sequence(
        thin: bool, managed: bool, mut capability: crate::agent::TurnCapability, steps: &[&str],
    ) {
        use crate::agent::TurnCapability::{Deliver, ReviewOnly};
        use crate::commands::chat::{attachment_staging::UNVERIFIED, turn_directory::identity};
        use crate::commands::interjections::{persist_steer, SessionSteerInbox};
        use codefactory_agent_loop::services::SteerInbox;
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let input = src.join(".codefactory/attachments/extra file.txt");
        let (p, owner, objective, work, doc) = if managed {
            git_steer_fixture(tmp.path()).await
        } else {
            let (p, owner, objective) = steer_fixture().await;
            std::fs::create_dir_all(input.parent().unwrap()).unwrap();
            let binding = serde_json::json!({
                "source": identity(&src).unwrap(), "execution": identity(&src).unwrap(), "objective": objective
            });
            sqlx::query("INSERT INTO gate_events(id,session_id,kind,content,created_at)
                         VALUES ('turn-directory:turn','s','turn_directory',?,1)")
                .bind(binding.to_string()).execute(&p.db).await.unwrap();
            let doc = format!("- [extra](<file://{0}>) (0.1 KB) — 本地路径: {0}", input.display());
            (p, owner, objective, src.clone(), doc)
        };
        sqlx::query("UPDATE sessions SET delivery_mode=?,cwd=? WHERE id='s'")
            .bind(if thin { "thin" } else { "legacy" }).bind(src.to_str().unwrap()).execute(&p.db).await.unwrap();
        if thin {
            crate::agent::thin_state::ensure(&p.db).await.unwrap();
            crate::agent::usage_windows::model_wait::ensure(&p.db).await.unwrap();
        }
        std::fs::write(&input, "first").unwrap();
        let inbox = SessionSteerInbox { session_id: "s".into(), queue: Default::default(),
            delivery_authorized: capability == Deliver, db: Some(p.db.clone()) };
        let cache = work.join(".codefactory-cache");
        OWNER.scope(owner, async {
            let mut copies = 0;
            let mut rejected = false;
            for (i, step) in steps.iter().enumerate() {
                let id = format!("steer-{i}");
                let review = "只分析，不要修改任何文件。";
                let text = match *step {
                    "review" => review.to_owned(),
                    "combined" => format!("{review}\n{doc}"),
                    "document" | "rollback" => doc.clone(),
                    "text" => "继续".to_owned(),
                    "revoke" => "取消交付授权".to_owned(),
                    _ => unreachable!(),
                };
                persist_steer(&p.db, "s", &id, &text, Some(&id)).await.unwrap();
                let items = inbox.pending().await.unwrap();
                assert_eq!(items.len(), 1);
                let item = &items[0];
                assert_eq!(item.queue_id.as_deref(), Some(id.as_str()));
                capability = inbox.capability_override(&item.content)
                    .filter(|_| capability != ReviewOnly).unwrap_or(capability);
                if matches!(*step, "review" | "combined") { assert_eq!(capability, ReviewOnly); }
                let apply = |cwd| p.persist_steer_for_model(Some("turn"), capability, &item.content,
                    item.queue_id.as_deref(), Some(cwd));
                if *step == "rollback" {
                    assert!(apply(&src).await.is_err(), "redirected workspace accepted");
                    sqlx::query("CREATE TRIGGER fail_review BEFORE UPDATE OF completed_at ON chat_turn_state
                        BEGIN SELECT RAISE(ABORT, 'fixture'); END").execute(&p.db).await.unwrap();
                    assert!(apply(&work).await.is_err());
                    assert_eq!(inbox.pending().await.unwrap().len(), 1);
                    sqlx::query("DROP TRIGGER fail_review").execute(&p.db).await.unwrap();
                }
                let result = apply(&work).await.unwrap();
                let document = matches!(*step, "document" | "combined" | "rollback");
                if document && managed && capability == ReviewOnly {
                    let SteerResult::Rejected { message_id, client_message_id, root_turn_id, error } = result
                        else { panic!("read-only upload forwarded to the model: {steps:?}, thin={thin}") };
                    assert_eq!(client_message_id.as_deref(), Some(id.as_str()));
                    assert_eq!(root_turn_id, "turn");
                    assert_eq!(error.message, UNVERIFIED);
                    assert!(sqlx::query_scalar::<_,bool>(
                        "SELECT t.completed_at IS NOT NULL AND t.terminal_reason=?
                         AND EXISTS(SELECT 1 FROM gate_events e JOIN messages m ON m.id=e.message_id
                           WHERE e.kind='applied_steer_review' AND e.content='r' AND m.id=? AND m.content=?)
                         FROM chat_turn_state t WHERE t.session_id='s' AND t.root_turn_id='turn' AND t.objective_id=?")
                        .bind(UNVERIFIED).bind(message_id).bind(&text).bind(&objective).fetch_one(&p.db).await.unwrap());
                    if thin {
                        assert!(sqlx::query_scalar::<_,bool>("SELECT state='ended' AND reason=?
                            FROM thin_session_state WHERE session_id='s'").bind(UNVERIFIED).fetch_one(&p.db).await.unwrap());
                    } else {
                        assert!(crate::commands::chat::check_legacy_stop_fixture(&p.db, &objective).await);
                    }
                    assert_eq!(i+1, steps.len());
                    rejected = true;
                } else {
                    let SteerResult::Continue { message_id: Some(_), model_text } = result
                        else { panic!("valid instruction not committed") };
                    if document && managed {
                        let model = model_text.unwrap();
                        assert!(!model.contains("file://"));
                        assert_eq!(std::fs::read(work.join(model.split_once(" — 本地路径: ").unwrap().1)).unwrap(), b"first");
                        copies += 1;
                        std::fs::write(&input, "later").unwrap();
                    } else {
                        assert!(model_text.is_none());
                    }
                }
                assert!(inbox.pending().await.unwrap().is_empty());
                assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM gate_events WHERE kind='chat_documents'")
                    .fetch_one(&p.db).await.unwrap(), copies);
                if copies == 0 { assert!(!cache.exists()); }
                else { assert_eq!(std::fs::read_dir(&cache).unwrap().count(), copies as usize); }
            }
            assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM messages WHERE role='user'")
                .fetch_one(&p.db).await.unwrap(), 1 + steps.len() as i64);
            if !rejected && managed && steps==["review","text"] {
                sqlx::raw_sql(
                    "UPDATE chat_run_controls SET status='completed',settled_at=3 WHERE run_instance_id='r';
                     INSERT INTO chat_run_controls(run_instance_id,session_id,status,created_process_instance,
                         created_at,updated_at,root_turn_id,objective_id,objective_revision)
                     SELECT 'next',session_id,'active',created_process_instance,4,4,root_turn_id,objective_id,objective_revision
                     FROM chat_run_controls WHERE run_instance_id='r';"
                ).execute(&p.db).await.unwrap();
                crate::commands::chat::check_mixed_resume_fixture(&p.db,&objective,&src,&work,thin,true).await.unwrap();
            }
        }).await;
    }

    #[tokio::test]
    async fn dot010r_review_inline_thin() {
        review_steer_sequence(true,true,crate::agent::TurnCapability::Implement,&["combined"]).await;
    }

    #[tokio::test]
    async fn dot010r_review_inline_legacy() {
        review_steer_sequence(false,true,crate::agent::TurnCapability::Implement,&["combined"]).await;
    }

    #[tokio::test]
    async fn dot010r_review_after_text_and_verified_document() {
        use crate::agent::TurnCapability::{Deliver, Implement, ReviewOnly};
        for thin in [false,true] {
            review_steer_sequence(thin,true,Implement,&["document","review","text","document"]).await;
            review_steer_sequence(thin,true,Deliver,&["review","text","document"]).await;
            review_steer_sequence(thin,true,ReviewOnly,&["text","revoke","document"]).await;
            review_steer_sequence(thin,true,ReviewOnly,&["rollback"]).await;
        }
    }

    #[tokio::test]
    async fn dot010r_review_plain_only_remains_restricted() {
        for thin in [false,true] {
            review_steer_sequence(thin,true,crate::agent::TurnCapability::Implement,&["review","text"]).await;
        }
    }

    #[tokio::test]
    async fn dot010r_review_normal_and_unisolated_controls() {
        use crate::agent::TurnCapability::{Deliver, Implement, ReviewOnly};
        for thin in [false,true] {
            review_steer_sequence(thin,false,ReviewOnly,&["text","document","combined"]).await;
            review_steer_sequence(thin,false,Implement,&["text","document"]).await;
            review_steer_sequence(thin,true,Implement,&["text","document","text"]).await;
            review_steer_sequence(thin,true,Deliver,&["text","document","text"]).await;
        }
    }

    #[tokio::test]
    async fn dot010r_legacy_git_steer_resumes_the_same_copy() {
        use crate::agent::TurnCapability::Implement;
        let tmp = tempfile::tempdir().unwrap();
        let (p, owner, objective, work, text) = legacy_git_steer(tmp.path()).await;
        let src = tmp.path().join("src");
        let input = src.join(".codefactory/attachments/extra file.txt");
        std::fs::write(&input, "first").unwrap();
        OWNER.scope(owner, async {
            let apply = |cwd| p.persist_steer_for_model(Some("turn"), Implement, &text, Some("one"), Some(cwd));
            assert!(apply(&src).await.is_err(), "redirected workspace consumed the instruction");
            sqlx::query("CREATE TRIGGER fail_documents BEFORE INSERT ON gate_events WHEN NEW.kind='chat_documents'
                         BEGIN SELECT RAISE(ABORT, 'fixture'); END").execute(&p.db).await.unwrap();
            assert!(apply(&work).await.is_err());
            sqlx::query("DROP TRIGGER fail_documents").execute(&p.db).await.unwrap();
            let SteerResult::Continue { message_id: Some(id), model_text: Some(model) } = apply(&work).await.unwrap()
                else { panic!("missing verified legacy document") };
            assert!(matches!(apply(&work).await.unwrap(),
                SteerResult::Continue { message_id: None, model_text: None }));
            assert!(!model.contains("file://"));
            assert_eq!(sqlx::query_scalar::<_, String>("SELECT content FROM messages WHERE id=?")
                .bind(&id).fetch_one(&p.db).await.unwrap(), text);
            std::fs::write(&input, "later").unwrap();
            let target = work.join(model.split_once(" — 本地路径: ").unwrap().1);
            assert_eq!(std::fs::read(&target).unwrap(), b"first");
            sqlx::raw_sql(
                "UPDATE chat_run_controls SET status='completed',settled_at=3 WHERE run_instance_id='r';
                 UPDATE objectives SET status='waiting_system' WHERE session_id='s';
                 INSERT INTO chat_run_controls(run_instance_id,session_id,status,created_process_instance,
                     created_at,updated_at,root_turn_id,objective_id,objective_revision)
                 SELECT 'next',session_id,'active',created_process_instance,4,4,root_turn_id,objective_id,objective_revision
                 FROM chat_run_controls WHERE run_instance_id='r';"
            ).execute(&p.db).await.unwrap();
            let resume = || crate::commands::chat::check_legacy_resume_fixture(&p.db, &objective, &src, &work);
            assert_eq!(resume().await.unwrap(), model);
            sqlx::query("DELETE FROM gate_events WHERE kind='applied_steer_local'").execute(&p.db).await.unwrap();
            assert!(resume().await.is_err());
        }).await;
    }

    async fn mixed_document_steers(thin: bool, review: bool) {
        use crate::agent::TurnCapability::{Implement, ReviewOnly};
        use crate::commands::interjections::{persist_steer, SessionSteerInbox};
        use codefactory_agent_loop::services::SteerInbox;
        let tmp = tempfile::tempdir().unwrap();
        let (p, owner, objective, work, _) = legacy_git_steer(tmp.path()).await;
        if thin {
            sqlx::query("UPDATE sessions SET delivery_mode='thin' WHERE id='s'").execute(&p.db).await.unwrap();
            crate::agent::thin_state::ensure(&p.db).await.unwrap();
            crate::agent::usage_windows::model_wait::ensure(&p.db).await.unwrap();
        }
        let src = tmp.path().join("src");
        let input = src.join(".codefactory/attachments/extra file.txt");
        std::fs::write(&input, "first").unwrap();
        let inbox = SessionSteerInbox {
            session_id: "s".into(), queue: Default::default(),
            delivery_authorized: false, db: Some(p.db.clone()),
        };
        let text = if review { "只分析，不要修改任何文件。" } else { "继续" };
        persist_steer(&p.db, "s", "two", text, Some("client-two")).await.unwrap();
        OWNER.scope(owner, async {
            let mut submitted = Vec::new();
            for item in inbox.pending().await.unwrap() {
                let cap = inbox.capability_override(&item.content).unwrap_or(Implement);
                let result = p.persist_steer_for_model(Some("turn"), cap, &item.content,
                    item.queue_id.as_deref(), Some(&work)).await.unwrap();
                let SteerResult::Continue { message_id: Some(_), model_text } = result
                    else { panic!("not committed") };
                submitted.push((cap, model_text));
            }
            assert_eq!(submitted.len(), 2);
            assert_eq!(submitted[0].0, Implement);
            assert_eq!(submitted[1].0, if review { ReviewOnly } else { Implement });
            let model = submitted[0].1.as_ref().unwrap();
            let target = work.join(model.split_once(" — 本地路径: ").unwrap().1);
            assert_eq!(std::fs::read(&target).unwrap(), b"first");
            std::fs::write(&input, "later").unwrap();
            sqlx::raw_sql(
                "UPDATE chat_run_controls SET status='completed',settled_at=3 WHERE run_instance_id='r';
                 INSERT INTO chat_run_controls(run_instance_id,session_id,status,created_process_instance,
                     created_at,updated_at,root_turn_id,objective_id,objective_revision)
                 SELECT 'next',session_id,'active',created_process_instance,4,4,root_turn_id,objective_id,objective_revision
                 FROM chat_run_controls WHERE run_instance_id='r';"
            ).execute(&p.db).await.unwrap();
            if !thin {
                sqlx::query("UPDATE objectives SET status='waiting_system' WHERE id=?")
                    .bind(&objective).execute(&p.db).await.unwrap();
            }
            let resume = || crate::commands::chat::check_mixed_resume_fixture(
                &p.db,&objective,&src,&work,thin,review);
            assert_eq!(resume().await.unwrap(), *model, "resumed model saw the unverified source path");
            assert!(!model.contains("file://"));
            if !thin {
                sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at)
                    VALUES ('unbound','s','user','继续',5)").execute(&p.db).await.unwrap();
                assert!(resume().await.is_err(), "unproven user message accepted as a steer");
                sqlx::query("DELETE FROM messages WHERE id='unbound'").execute(&p.db).await.unwrap();
            }
            std::fs::write(&target, "other").unwrap();
            assert!(resume().await.is_err(), "replaced copy accepted");
            std::fs::write(&target, "first").unwrap();
            sqlx::query("DELETE FROM gate_events WHERE kind='chat_documents'").execute(&p.db).await.unwrap();
            assert!(resume().await.is_err(), "missing receipt accepted");
            assert_eq!(std::fs::read_dir(work.join(".codefactory-cache")).unwrap().count(), 1);
            assert_eq!(std::fs::read(&input).unwrap(), b"later");
        }).await;
    }

    #[tokio::test]
    async fn dot010r_mixed_thin_review_reuses_only_the_verified_copy() {
        mixed_document_steers(true, true).await;
    }

    #[tokio::test]
    async fn dot010r_mixed_legacy_continue_preserves_the_root() {
        mixed_document_steers(false, false).await;
    }

    #[tokio::test]
    async fn dot010r_mixed_legacy_review_preserves_the_ceiling() {
        mixed_document_steers(false, true).await;
    }

    #[tokio::test]
    async fn dot010r_legacy_rejection_settles_only_the_bound_turn_atomically() {
        use crate::agent::TurnCapability::Implement;
        use crate::commands::interjections::{persist_steer, unrecovered_steers};
        use crate::commands::chat::attachment_staging::UNVERIFIED;
        let tmp = tempfile::tempdir().unwrap();
        let (p, owner, objective, work, text) = legacy_git_steer(tmp.path()).await;
        persist_steer(&p.db, "s", "two", &text, Some("other")).await.unwrap();
        OWNER.scope(owner, async {
            let reject = || p.persist_steer_for_model(Some("turn"), Implement, &text, Some("one"), Some(&work));
            sqlx::query("INSERT INTO objective_remediations(id,objective_id,domain,status,failure_code,
                failure_signature,strategy,next_observation_at,lease_owner,lease_expires_at,created_at,updated_at)
                VALUES ('retry',?,'chat','claimed','retry','test','resume',1,'worker',9999999999999,1,1)")
                .bind(&objective).execute(&p.db).await.unwrap();
            sqlx::query("UPDATE objectives SET status='waiting_system',remediation_id='retry',next_observation_at=1,
                lease_owner='worker',lease_expires_at=9999999999999 WHERE session_id='s'").execute(&p.db).await.unwrap();
            sqlx::query("UPDATE chat_run_controls SET cancel_requested_at=3 WHERE run_instance_id='r'").execute(&p.db).await.unwrap();
            assert!(reject().await.is_err());
            sqlx::query("UPDATE chat_run_controls SET cancel_requested_at=NULL WHERE run_instance_id='r'").execute(&p.db).await.unwrap();
            sqlx::query("CREATE TRIGGER fail_stop BEFORE UPDATE OF completed_at ON chat_turn_state
                         BEGIN SELECT RAISE(ABORT, 'fixture'); END").execute(&p.db).await.unwrap();
            assert!(reject().await.is_err(), "unverified legacy input was accepted");
            assert_eq!(unrecovered_steers(&p.db, "s").await.unwrap().len(), 2);
            assert_eq!(sqlx::query_scalar::<_, String>("SELECT status FROM objectives WHERE id=?")
                .bind(&objective).fetch_one(&p.db).await.unwrap(), "waiting_system");
            assert!(!crate::commands::chat::check_legacy_stop_fixture(&p.db, &objective).await);
            assert!(sqlx::query_scalar::<_, bool>("SELECT status='claimed' AND lease_owner='worker'
                FROM objective_remediations WHERE id='retry'").fetch_one(&p.db).await.unwrap());
            sqlx::query("DROP TRIGGER fail_stop").execute(&p.db).await.unwrap();
            let SteerResult::Rejected { message_id, client_message_id, root_turn_id, error } = reject().await.unwrap()
                else { panic!("missing committed rejection") };
            assert_eq!(client_message_id.as_deref(), Some("client"));
            assert_eq!(root_turn_id, "turn");
            assert_eq!(error.message, UNVERIFIED);
            assert!(crate::commands::chat::check_legacy_stop_fixture(&p.db, &objective).await);
            assert!(sqlx::query_scalar::<_, bool>("SELECT status='superseded' AND lease_owner IS NULL
                AND lease_expires_at IS NULL FROM objective_remediations WHERE id='retry'")
                .fetch_one(&p.db).await.unwrap(), "stopped turn retained its active recovery claim");
            let pending = unrecovered_steers(&p.db, "s").await.unwrap();
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].id, "two");
            assert!(sqlx::query_scalar::<_, bool>(
                "SELECT t.completed_at IS NOT NULL AND t.terminal_reason=? AND o.status='failed'
                    AND o.completed_at IS NOT NULL AND o.next_observation_at IS NULL
                    AND o.remediation_id IS NULL AND o.lease_owner IS NULL AND o.lease_expires_at IS NULL
                    AND t.terminal_revision=o.revision AND t.objective_revision=o.revision
                    AND (SELECT count(*) FROM objective_events WHERE objective_id=o.id AND status='failed')=1
                    AND (SELECT count(*) FROM messages WHERE role='user')=2
                    AND EXISTS (SELECT 1 FROM messages WHERE id=? AND content=?)
                    AND NOT EXISTS (SELECT 1 FROM gate_events WHERE kind='chat_documents')
                 FROM chat_turn_state t JOIN objectives o ON o.id=t.objective_id
                 WHERE t.root_turn_id='turn' AND o.id=?")
                .bind(UNVERIFIED).bind(message_id).bind(&text).bind(&objective).fetch_one(&p.db).await.unwrap());
        }).await;
    }

    #[tokio::test]
    async fn dot010r_document_steer_receipt_and_queue_claim_are_atomic() {
        use crate::agent::TurnCapability::Implement;
        use crate::commands::chat::turn_directory::identity;
        use crate::commands::interjections::{persist_steer, unrecovered_steers};
        let (p, owner, objective) = steer_fixture().await;
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let work = tmp.path().join("work");
        let uploads = src.join(".codefactory/attachments");
        std::fs::create_dir_all(&uploads).unwrap();
        std::fs::create_dir(&work).unwrap();
        let binding = serde_json::json!({
            "source": identity(&src).unwrap(), "execution": identity(&work).unwrap(), "objective": objective
        });
        sqlx::query("UPDATE sessions SET cwd=? WHERE id='s'").bind(src.to_str().unwrap())
            .execute(&p.db).await.unwrap();
        sqlx::query("INSERT INTO gate_events(id,session_id,kind,content,created_at)
                     VALUES ('turn-directory:turn','s','turn_directory',?,1)")
            .bind(binding.to_string()).execute(&p.db).await.unwrap();
        let input = uploads.join("extra file.txt");
        std::fs::write(&input, "first").unwrap();
        let path = input.to_str().unwrap();
        let text = format!("- [extra](<file://{path}>) (0.1 KB) — 本地路径: {path}");
        persist_steer(&p.db, "s", "one", &text, None).await.unwrap();
        super::super::thin_state::ensure(&p.db).await.unwrap();
        OWNER.scope(owner, async {
            let apply = |cwd| p.persist_steer_for_model(Some("turn"), Implement, &text, Some("one"), Some(cwd));
            assert!(apply(&src).await.is_err(), "redirected workspace");
            sqlx::query("CREATE TRIGGER fail_documents BEFORE INSERT ON gate_events WHEN NEW.kind='chat_documents'
                         BEGIN SELECT RAISE(ABORT, 'fixture'); END").execute(&p.db).await.unwrap();
            assert!(apply(&work).await.is_err());
            assert_eq!(unrecovered_steers(&p.db, "s").await.unwrap().len(), 1);
            assert_eq!(std::fs::read_dir(work.join(".codefactory-cache")).unwrap().count(), 0);
            sqlx::query("DROP TRIGGER fail_documents").execute(&p.db).await.unwrap();
            let SteerResult::Continue { message_id: id, model_text: Some(model) } = apply(&work).await.unwrap()
                else { panic!("verified steer was not admitted") };
            assert!(!model.contains(path) && !model.contains("file://"));
            let target = work.join(model.split_once(" — 本地路径: ").unwrap().1);
            std::fs::write(&input, "later").unwrap();
            assert_eq!(std::fs::read(&target).unwrap(), b"first");
            assert!(matches!(apply(&work).await.unwrap(),
                SteerResult::Continue { message_id: None, model_text: None }));
            assert_eq!(std::fs::read_dir(work.join(".codefactory-cache")).unwrap().count(), 1);
            assert!(unrecovered_steers(&p.db, "s").await.unwrap().is_empty());
            let saved: Vec<(String, String)> = sqlx::query_as(
                "SELECT m.content,e.kind FROM messages m JOIN gate_events e ON e.message_id=m.id
                 WHERE m.role='user' AND m.id=? ORDER BY e.kind")
                .bind(id.unwrap()).fetch_all(&p.db).await.unwrap();
            assert_eq!(saved, vec![(text.clone(), "applied_steer_local".to_owned()),
                                   (text.clone(), "chat_documents".to_owned())]);
            assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM messages WHERE role='user'")
                .fetch_one(&p.db).await.unwrap(), 2);

            std::fs::remove_file(&input).unwrap();
            persist_steer(&p.db, "s", "two", &text, Some("client-two")).await.unwrap();
            persist_steer(&p.db, "s", "three", &text, Some("client-three")).await.unwrap();
            let reject = || p.persist_steer_for_model(Some("turn"), Implement, &text, Some("two"), Some(&work));
            sqlx::query("CREATE TRIGGER fail_stop BEFORE UPDATE OF completed_at ON chat_turn_state
                         BEGIN SELECT RAISE(ABORT, 'fixture'); END").execute(&p.db).await.unwrap();
            assert!(reject().await.is_err());
            assert_eq!(unrecovered_steers(&p.db, "s").await.unwrap().len(), 2);
            sqlx::query("DROP TRIGGER fail_stop").execute(&p.db).await.unwrap();
            let SteerResult::Rejected { message_id, client_message_id, root_turn_id, error } = reject().await.unwrap()
                else { panic!("missing committed rejection") };
            assert_eq!(client_message_id.as_deref(), Some("client-two"));
            assert_eq!(root_turn_id, "turn");
            assert_eq!(error.message, crate::commands::chat::attachment_staging::UNVERIFIED);
            let last: String = sqlx::query_scalar("SELECT id FROM messages WHERE role='user' ORDER BY seq DESC LIMIT 1")
                .fetch_one(&p.db).await.unwrap();
            assert_eq!(message_id, last);
            let pending = unrecovered_steers(&p.db, "s").await.unwrap();
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].id, "three");
            let stopped: bool = sqlx::query_scalar(
                "SELECT completed_at IS NOT NULL AND terminal_reason=?
                   AND (SELECT count(*) FROM messages WHERE role='user')=3
                   AND (SELECT count(*) FROM gate_events WHERE kind='chat_documents')=1
                 FROM chat_turn_state WHERE root_turn_id='turn'")
                .bind(crate::commands::chat::attachment_staging::UNVERIFIED).fetch_one(&p.db).await.unwrap();
            assert!(stopped);
        }).await;
    }

    #[tokio::test]
    async fn applied_steer_requires_the_live_turn_and_records_its_authority() {
        let (p, owner, _) = steer_fixture().await;
        OWNER
            .scope(owner, async {
                use crate::commands::interjections::{persist_steer, unrecovered_steers};
                persist_steer(&p.db, "s", "one", "先别修改，继续分析", None)
                    .await
                    .unwrap();
                sqlx::query(
                    "CREATE TRIGGER fail_marker BEFORE INSERT ON gate_events
                             BEGIN SELECT RAISE(ABORT, 'fixture'); END",
                )
                .execute(&p.db)
                .await
                .unwrap();
                assert!(p
                    .persist_steer(
                        Some("turn"),
                        crate::agent::TurnCapability::ReviewOnly,
                        "先别修改，继续分析",
                        Some("one"),
                    )
                    .await
                    .is_err());
                assert_eq!(unrecovered_steers(&p.db, "s").await.unwrap().len(), 1);
                sqlx::query("DROP TRIGGER fail_marker")
                    .execute(&p.db)
                    .await
                    .unwrap();
                let id = p
                    .persist_steer(
                        Some("turn"),
                        crate::agent::TurnCapability::ReviewOnly,
                        "先别修改，继续分析",
                        Some("one"),
                    )
                    .await
                    .unwrap()
                    .unwrap();
                let marker: (String, String) = sqlx::query_as(
                    "SELECT kind,content FROM gate_events WHERE session_id='s' AND message_id=?",
                )
                .bind(id)
                .fetch_one(&p.db)
                .await
                .unwrap();
                sqlx::query("UPDATE chat_run_controls SET status='completed',settled_at=5")
                    .execute(&p.db)
                    .await
                    .unwrap();
                assert!(unrecovered_steers(&p.db, "s").await.unwrap().is_empty());
                persist_steer(&p.db, "s", "two", "new instruction", None)
                    .await
                    .unwrap();
                let stale = p
                    .persist_steer(
                        Some("turn"),
                        crate::agent::TurnCapability::Implement,
                        "new instruction",
                        Some("two"),
                    )
                    .await;
                let users: i64 = sqlx::query_scalar("SELECT count(*) FROM messages WHERE role='user'")
                    .fetch_one(&p.db)
                    .await
                    .unwrap();
                assert_eq!((stale.is_err(), users), (true, 2));
                assert_eq!(unrecovered_steers(&p.db, "s").await.unwrap()[0].id, "two");
                assert_eq!(marker, ("applied_steer_review".into(), "r".into()));
            })
            .await;
    }

    #[tokio::test]
    async fn owned_receipt_rejects_old_executor_after_takeover() {
        let (p, mut call, owner) = receipt_fixture().await;
        OWNER.scope(owner, async {
            p.record_tool_call_started("m", &call).await.unwrap();
            p.tool_execution_started_at_ms(&call, 42).await.unwrap();
            sqlx::raw_sql("
                UPDATE chat_run_controls SET status='completed',settled_at=2;
                INSERT INTO chat_run_controls(run_instance_id,session_id,status,created_process_instance,created_at,updated_at)
                  VALUES ('next','s','active','other',3,3);
                UPDATE tool_calls SET status='error', error='unknown';
            ").execute(&p.db).await.unwrap();
            let late = p.record_tool_call_outcome(&call, "done", Some("late"), None, 1).await;
            let meta = p.record_tool_call_metadata(&call, &serde_json::json!({"late": true})).await;
            let launch = p.tool_execution_started_at_ms(&call, 43).await;
            call.id = "two".into();
            let new_call = p.record_tool_call_started("m", &call).await;
            let row: (String, Option<String>, Option<String>, i64, i64, i64) = sqlx::query_as(
                "SELECT status,result,error,json_type(metadata,'$.late') IS NULL,
                    (SELECT count(*) FROM messages WHERE role='tool'),(SELECT count(*) FROM tool_calls)
                 FROM tool_calls WHERE id='s:one'").fetch_one(&p.db).await.unwrap();
            assert_eq!(row, ("error".into(), None, Some("unknown".into()), 1, 0, 1));
            assert!(late.is_err() && meta.is_err() && launch.is_err() && new_call.is_err());
        }).await;
    }

    #[tokio::test]
    async fn owned_receipt_rejects_replaced_attempt_even_in_same_run() {
        let (p, call, owner) = receipt_fixture().await;
        OWNER.scope(owner, async {
            p.record_tool_call_started("m", &call).await.unwrap();
            p.tool_execution_started_at_ms(&call, 42).await.unwrap();
            sqlx::query("UPDATE tool_calls SET metadata=json_set(metadata,'$.write_owner.attempt','replacement')")
                .execute(&p.db).await.unwrap();
            assert!(p.record_tool_call_outcome(&call, "done", Some("late"), None, 1).await.is_err());
            assert!(p.record_tool_call_metadata(&call, &serde_json::json!({"late": true})).await.is_err());
            assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM messages WHERE role='tool'")
                .fetch_one(&p.db).await.unwrap(), 0);
        }).await;
    }

    #[tokio::test]
    async fn owned_receipt_cancel_keeps_existing_attempt_and_blocks_new_execution() {
        let (p, call, owner) = receipt_fixture().await;
        OWNER.scope(owner, async {
            p.record_tool_call_started("m", &call).await.unwrap();
            sqlx::query("UPDATE chat_run_controls SET status='cancel_requested',cancel_requested_at=2")
                .execute(&p.db).await.unwrap();
            assert!(p.tool_execution_started_at_ms(&call, 42).await.is_err());
            p.record_tool_call_outcome(&call, "cancelled", None, Some("stopped"), 0).await.unwrap();
            p.record_tool_call_metadata(&call, &serde_json::json!({"write_owner":{"run":"fake"},"code":"stop"}))
                .await.unwrap();
            let row: (String,String,i64) = sqlx::query_as(
                "SELECT status,json_extract(metadata,'$.write_owner.run'),(SELECT count(*) FROM messages WHERE role='tool')
                 FROM tool_calls WHERE id='s:one'").fetch_one(&p.db).await.unwrap();
            assert_eq!(row, ("cancelled".into(),"r".into(),1));
        }).await;
    }


    #[tokio::test]
    async fn owned_receipt_batch_cannot_leave_new_calls_pending_on_id_collision() {
        for prior in [false, true] {
            let (p, call, owner) = receipt_fixture().await;
            if prior {
                crate::trajectory::record_tool_call_started(&p.db, "s", "m", "one", "fixture", &serde_json::json!({})).await.unwrap();
            }
            OWNER.scope(owner, async {
                let mut first = call.clone();
                if prior { first.id = "new".into(); }
                let batch = [first, call];
                let outcome: PersistResult<()> = async {
                    let msg = p.persist_message("assistant", "", None, None, Some(&batch), None, None, None, None)
                        .await?.unwrap();
                    for tc in &batch { p.record_tool_call_started(&msg, tc).await?; }
                    Ok(())
                }.await;
                assert!(outcome.is_err());
                let counts: (i64, i64) = sqlx::query_as(
                    "SELECT (SELECT count(*) FROM messages WHERE id<>'m'),
                            (SELECT count(*) FROM tool_calls WHERE message_id<>'m')")
                    .fetch_one(&p.db).await.unwrap();
                assert_eq!(counts, (0, 0), "prior={prior}");
            }).await;
        }
    }

    #[tokio::test]
    async fn owned_receipt_cannot_publish_done_without_the_file_proof() {
        let (p, mut call, owner) = receipt_fixture().await;
        call.function.name = "edit_file".into();
        OWNER.scope(owner, async {
            p.record_tool_call_started("m", &call).await.unwrap();
            p.tool_execution_started_at_ms(&call, 42).await.unwrap();
            let before = || sqlx::query_as::<_, (String, Option<String>, String, i64)>(
                "SELECT status,result,metadata,(SELECT count(*) FROM messages WHERE role='tool')
                 FROM tool_calls WHERE id='s:one'").fetch_one(&p.db);
            let initial = before().await.unwrap();
            let meta = serde_json::json!({
                "native_file": {"expected": "a".repeat(64), "target": "b".repeat(64)},
                "write_owner": {"run":"fake"}, "execution_started_at_ms":1
            });
            // Abort at the last write, after both the result and file proof
            // have been prepared. A restart must see the original attempt.
            sqlx::query("CREATE TRIGGER reject_replay BEFORE UPDATE OF content ON messages
                         WHEN NEW.id='s:one:result' AND json_type(NEW.content,'$.metadata')='object'
                         BEGIN SELECT RAISE(ABORT,'receipt interrupted'); END")
                .execute(&p.db).await.unwrap();
            let failed = p.record_tool_call_receipt(&call, "done", Some("edited"), None, 7, Some(&meta)).await;
            assert!(failed.is_err());
            assert_eq!(before().await.unwrap(), initial, "partial file receipt survived");
        }).await;
    }

    #[tokio::test]
    async fn owned_receipt_binds_recovery_metadata_to_the_original_attempt() {
        for replay in [false, true] {
            let (p, mut call, owner) = receipt_fixture().await;
            call.function.name = "edit_file".into();
            OWNER.scope(owner, async {
                p.record_tool_call_started("m", &call).await.unwrap();
                p.tool_execution_started_at_ms(&call, 42).await.unwrap();
                let mut meta = if replay {
                    serde_json::json!({"receipt_replayed":true})
                } else {
                    serde_json::json!({"native_file":{"target":"t","expected":"e"}})
                };
                let expected = meta.clone();
                meta["write_owner"] = serde_json::json!({"run":"fake"});
                meta["execution_started_at_ms"] = serde_json::json!(0);
                p.record_tool_call_receipt(&call, "done", Some("edited"), None, 7, Some(&meta))
                    .await.unwrap();
                let (stored, content): (String, String) = sqlx::query_as(
                    "SELECT t.metadata,m.content FROM tool_calls t JOIN messages m ON m.id=t.id||':result'
                     WHERE t.id='s:one' AND t.status='done' AND t.duration_ms=7")
                    .fetch_one(&p.db).await.unwrap();
                let stored: serde_json::Value = serde_json::from_str(&stored).unwrap();
                let envelope: serde_json::Value = serde_json::from_str(&content).unwrap();
                assert_eq!(stored["write_owner"]["run"], "r");
                assert_eq!(stored["write_owner"]["replay_sha256"].as_str().unwrap().len(), 64);
                assert_eq!(stored["execution_started_at_ms"], 42);
                assert_eq!(stored["native_file"], expected["native_file"]);
                assert_eq!(stored["receipt_replayed"], expected["receipt_replayed"]);
                assert_eq!(envelope["metadata"], expected);
                assert_eq!(envelope["content"], "edited");
            }).await;
        }
    }

    #[tokio::test]
    async fn owned_receipt_preserves_confirmed_replay_when_late_metadata_arrives() {
        let (p, call, owner) = receipt_fixture().await;
        OWNER.scope(owner, async {
            p.record_tool_call_started("m", &call).await.unwrap();
            p.tool_execution_started_at_ms(&call, 42).await.unwrap();
            p.record_tool_call_outcome(&call, "done", Some("confirmed"), None, 1).await.unwrap();
            p.record_tool_call_metadata(&call, &serde_json::json!({"code":"ok","write_owner":"fake","execution_started_at_ms":0})).await.unwrap();
            sqlx::query("UPDATE tool_calls SET metadata=json_set(metadata,'$.write_owner.attempt','other')")
                .execute(&p.db).await.unwrap();
            let snapshot = || sqlx::query_as::<_,(String,String)>(
                "SELECT t.metadata,m.content FROM tool_calls t JOIN messages m ON m.id=t.id||':result' WHERE t.id='s:one'")
                .fetch_one(&p.db);
            let saved = snapshot().await.unwrap();
            let content: serde_json::Value = serde_json::from_str(&saved.1).unwrap();
            assert_eq!(content["content"], "confirmed");
            assert_eq!(content["metadata"], serde_json::json!({"code":"ok"}));
            assert!(p.record_tool_call_metadata(&call, &serde_json::json!({"code":"late"})).await.is_err());
            assert_eq!(snapshot().await.unwrap(), saved);
        }).await;
    }

    #[tokio::test]
    async fn owned_receipt_records_a_batch_then_cancels_only_remaining_tools() {
        let (p, call, owner) = receipt_fixture().await;
        OWNER.scope(owner, async {
            let mut second = call.clone();
            second.id = "two".into();
            let batch = [call, second];
            let message = p.persist_message("assistant", "", None, None, Some(&batch), None, None, None, None)
                .await.unwrap().unwrap();
            for tc in &batch { p.record_tool_call_started(&message, tc).await.unwrap(); }
            p.tool_execution_started_at_ms(&batch[0], 17).await.unwrap();
            sqlx::query("UPDATE chat_run_controls SET status='cancel_requested',cancel_requested_at=2")
                .execute(&p.db).await.unwrap();
            p.record_tool_call_outcome(&batch[0], "done", Some("saved"), None, 2).await.unwrap();
            p.persist_cancelled_tool_batch(&batch[1..]).await.unwrap();
            let statuses: Vec<String> = sqlx::query_scalar("SELECT status FROM tool_calls ORDER BY id")
                .fetch_all(&p.db).await.unwrap();
            assert_eq!(statuses, ["done", "cancelled"]);
            assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM messages WHERE role='tool'")
                .fetch_one(&p.db).await.unwrap(), 2);
        }).await;
    }

    async fn ticket(db: &SqlitePool, run: &str, action: codefactory_agent_loop::journal::ProjectTestChange<'_>) -> PersistResult<bool> {
        let p = SqlitePersistence { db: db.clone(), session_id: "s".into(), anonymous: false };
        let owner = Owner {
            session: "s".into(), run: run.into(), failed: Default::default(), fresh: Default::default(),
        };
        OWNER.scope(owner, p.pending_project_tests(Some("turn"), None, action)).await
    }

    #[tokio::test]
    async fn observation_restart_prompt_preserves_original_check_owner() {
        use codefactory_agent_loop::journal::ProjectTestChange::*;
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("resume.db").display());
        let db = crate::storage::db::connect(&url).await.unwrap();
        sqlx::raw_sql("
          INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at) VALUES ('s','test','/fixture','fixture',1,1);
          INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('turn','s','user','run tests then merge',1);
          INSERT INTO objectives(id,kind,session_id,status,decision_type,domain,requested_acceptance,created_at,updated_at)
            VALUES ('a','local_mutation','s','active','continue','chat','done',1,1);
          INSERT INTO chat_turn_state(root_turn_id,session_id,objective_id,phase,status,started_at,updated_at)
            VALUES ('turn','s','a','working','active',1,1);
        ").execute(&db).await.unwrap();
        let control = crate::ChatRunControl::pending();
        assert!(crate::commands::chat::bind_thin_restart(&db, &control, "s", "turn", "a", 1)
            .await.unwrap().is_none());
        let mut history = crate::storage::load_agent_history(&db, "s").await.unwrap();
        crate::commands::chat::push_thin_resume_prompt(&db, "s", "tool:42", 2, &mut history)
            .await.unwrap();
        let prompt = history.last().unwrap().content.clone();
        let root = super::super::user_turn_root(&history);
        assert_eq!(super::super::latest_user_instruction(&history), "run tests then merge");
        let actual = super::super::effective_fact_check_instruction(&history);
        let wire = super::super::memory_manifest::assemble_for_request(&db, "s", history, "system").await;
        assert_eq!(wire.last().unwrap().role, "user");
        assert!(matches!(&wire.last().unwrap().content, codefactory_agent_loop::types::MessageContent::Text(s) if s == &prompt));
        let key = "a".repeat(64);
        let p = SqlitePersistence { db: db.clone(), session_id: "s".into(), anonymous: false };
        let owner = Owner {
            session: "s".into(), run: control.run_instance_id.clone(), failed: Default::default(), fresh: Default::default(),
        };
        OWNER.scope(owner, async {
            for (action, pending) in [(Inspect, false), (Start(&key), true), (Inspect, true),
                                      (Passed(std::slice::from_ref(&key)), false)] {
                assert_eq!(p.pending_project_tests(root.as_deref(), None, action).await.unwrap(), pending);
            }
        }).await;
        assert_eq!(root.as_deref(), Some("turn"));
        assert_eq!(actual, "run tests then merge");
    }

    #[tokio::test]
    async fn dot030_2r_project_checks_survive_reopen_and_fence_late_proofs() {
        use codefactory_agent_loop::journal::ProjectTestChange::*;
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("checks.db").display());
        let db = crate::storage::db::connect(&url).await.unwrap();
        sqlx::raw_sql("
          INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at) VALUES ('s','test','/fixture','fixture',1,1);
          INSERT INTO objectives(id,kind,session_id,status,decision_type,domain,requested_acceptance,created_at,updated_at)
            VALUES ('a','local_mutation','s','active','continue','chat','done',1,1),
                   ('b','local_mutation','s','active','continue','chat','done',1,1);
          INSERT INTO chat_turn_state(root_turn_id,session_id,objective_id,phase,status,started_at,updated_at)
            VALUES ('turn','s','a','working','active',1,1);
          INSERT INTO chat_run_controls(run_instance_id,session_id,root_turn_id,objective_id,objective_revision,status,created_process_instance,created_at,updated_at)
            VALUES ('first','s','turn','a',1,'active','fixture',1,1);
        ").execute(&db).await.unwrap();
        let key = codefactory_agent_core::CompletionGate::project_test_key(
            "cargo test --manifest-path private/Cargo.toml", std::path::Path::new("/fixture"),
        ).unwrap();
        assert!(!ticket(&db, "first", Inspect).await.unwrap());
        assert!(ticket(&db, "first", Start(&key)).await.unwrap());
        db.close().await;
        let db = crate::storage::db::connect(&url).await.unwrap();
        sqlx::raw_sql("
            UPDATE chat_run_controls SET status='completed', settled_at=2;
            INSERT INTO chat_run_controls(run_instance_id,session_id,root_turn_id,objective_id,objective_revision,status,created_process_instance,created_at,updated_at)
            VALUES ('second','s','turn','a',1,'active','fixture-2',2,2);
        ").execute(&db).await.unwrap();
        let passed = Passed(std::slice::from_ref(&key));
        assert!(ticket(&db, "first", passed).await.is_err());
        assert!(ticket(&db, "second", Inspect).await.unwrap());
        sqlx::query("UPDATE chat_run_controls SET status='cancel_requested',cancel_requested_at=4 WHERE run_instance_id='second'")
            .execute(&db).await.unwrap();
        assert!(ticket(&db, "second", Passed(std::slice::from_ref(&key))).await.is_err());
        sqlx::query("UPDATE chat_run_controls SET status='active',cancel_requested_at=NULL WHERE run_instance_id='second'")
            .execute(&db).await.unwrap();
        assert!(ticket(&db, "second", Passed(&["b".repeat(64)])).await.unwrap());
        for (id, rev, blocked) in [("b",1,false), ("a",2,false), ("a",1,true)] {
            sqlx::query("UPDATE objectives SET revision=? WHERE id=?").bind(rev).bind(id).execute(&db).await.unwrap();
            sqlx::query("UPDATE chat_turn_state SET objective_id=?").bind(id).execute(&db).await.unwrap();
            sqlx::query("UPDATE chat_run_controls SET objective_id=?,objective_revision=? WHERE run_instance_id='second'")
                .bind(id).bind(rev).execute(&db).await.unwrap();
            assert_eq!(ticket(&db, "second", Inspect).await.unwrap(), blocked);
        }
        let payload: String = sqlx::query_scalar("SELECT detail_json FROM objective_events WHERE event_type='project_tests_v1' LIMIT 1")
            .fetch_one(&db).await.unwrap();
        assert_eq!(payload, serde_json::json!([&key]).to_string());
        sqlx::raw_sql("CREATE TRIGGER fail_write BEFORE INSERT ON objective_events BEGIN SELECT RAISE(ABORT,'fixture'); END;")
            .execute(&db).await.unwrap();
        assert!(ticket(&db, "second", Passed(std::slice::from_ref(&key))).await.is_err());
        assert!(ticket(&db, "second", Inspect).await.unwrap());
        sqlx::query("DROP TRIGGER fail_write").execute(&db).await.unwrap();
        assert!(!ticket(&db, "second", Passed(std::slice::from_ref(&key))).await.unwrap());
        db.close().await;
        assert!(ticket(&db, "second", Inspect).await.is_err());
        let db = crate::storage::db::connect(&url).await.unwrap();
        assert!(!ticket(&db, "second", Inspect).await.unwrap());

        // After process loss a headless worker holds a recovery lease instead
        // of the original chat control. Superseded claims must not clear it.
        assert!(ticket(&db, "second", Start(&key)).await.unwrap());
        sqlx::raw_sql("
          UPDATE chat_run_controls SET status='completed',settled_at=5;
          INSERT INTO objective_remediations
            (id,objective_id,domain,status,failure_code,failure_signature,strategy,
             approach_index,attempt_index,next_observation_at,lease_owner,lease_expires_at,created_at,updated_at)
            VALUES ('rem','a','tool','claimed','lost','fixture','observe_then_resume',
                    0,2,1,'worker',9999999999999,1,1);
          UPDATE objectives SET status='waiting_system',remediation_id='rem',
            lease_owner='worker',lease_expires_at=9999999999999 WHERE id='a';
        ").execute(&db).await.unwrap();
        let p = SqlitePersistence { db: db.clone(), session_id: "s".into(), anonymous: false };
        let mut permit = codefactory_agent_loop::tool::MutationPermit {
            objective_id: "a".into(), remediation_id: "rem".into(), owner: "worker".into(),
            claim_epoch: 1, binding_id: None, resource_generation: None,
        };
        let pass = || Passed(std::slice::from_ref(&key));
        assert!(p.pending_project_tests(Some("turn"), Some(&permit), pass()).await.is_err());
        permit.claim_epoch = 2;
        assert!(p.pending_project_tests(Some("turn"), Some(&permit), Inspect).await.unwrap());
        assert!(!p.pending_project_tests(Some("turn"), Some(&permit), pass()).await.unwrap());
        sqlx::query("UPDATE objective_remediations SET lease_expires_at=1").execute(&db).await.unwrap();
        assert!(p.pending_project_tests(Some("turn"), Some(&permit), Start(&key)).await.is_err());
    }

    #[tokio::test]
    async fn dot024d_external_failure_origin() {
        let db = pool().await;
        let p = SqlitePersistence { db: db.clone(), session_id: "synthetic".into(), anonymous: false };
        for (i, text) in ["ordinary child exit".to_string(),
            format!("{}: {} {} {}", uuid::Uuid::new_v4(), "database", "is", "locked"),
            crate::storage::db::LOCAL_STORE_CONTENDED.to_string(),
            format!("child: {} (fixture)", crate::storage::db::LOCAL_STORE_CONTENDED),
        ].into_iter().enumerate() {
            let tc: ToolCall = serde_json::from_value(serde_json::json!({"id":format!("child-{i}"),"type":"function","function":{"name":"bash","arguments":"{}"}})).unwrap();
            p.record_tool_call_started("synthetic-message", &tc).await.unwrap();
            p.tool_execution_started_at_ms(&tc, 1000).await.unwrap();
            p.record_tool_call_outcome(&tc,"error",None,Some(&text),1).await.unwrap();
            let trace = crate::trajectory::trace_record_id("synthetic", &tc.id);
            let row: (String,Option<String>,Option<String>) = sqlx::query_as("SELECT status,result,error FROM tool_calls WHERE id=?").bind(&trace).fetch_one(&db).await.unwrap();
            assert_eq!(row, ("error".into(), None, Some(text.clone())));
            let replay:String = sqlx::query_scalar("SELECT json_extract(content,'$.content') FROM messages WHERE id=? AND role='tool'").bind(format!("{trace}:result")).fetch_one(&db).await.unwrap();
            assert_eq!(replay,text);
        }
    }

    #[tokio::test]
    async fn dot024d_post_execution_writeback() {
        use std::time::Duration;
        for exhaust in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let url = format!("sqlite://{}?mode=rwc", dir.path().join("writeback.db").display());
            let db = crate::storage::db::connect(&url).await.unwrap();
            sqlx::raw_sql("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('s','test','/synthetic','fixture',1,1,'thin'); INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('msg','s','assistant','',2);").execute(&db).await.unwrap();
            let writer = SqlitePoolOptions::new().max_connections(1).connect_with(
                url.parse::<sqlx::sqlite::SqliteConnectOptions>().unwrap().busy_timeout(Duration::ZERO)
            ).await.unwrap();
            let p = SqlitePersistence { db: writer, session_id: "s".into(), anonymous: false };
            let tc: ToolCall = serde_json::from_value(serde_json::json!({
                "id":"one", "type":"function", "function":{"name":"fixture","arguments":"{}"}
            })).unwrap();
            p.record_tool_call_started("msg", &tc).await.unwrap();
            p.tool_execution_started_at_ms(&tc, 1000).await.unwrap();
            let calls = std::cell::Cell::new(0);
            let fake = || { calls.set(calls.get()+1); uuid::Uuid::new_v4().to_string() };
            let output = fake();
            let holder = db.begin_with("BEGIN IMMEDIATE").await.unwrap();
            let write = p.record_tool_call_outcome(&tc, "done", Some(&output), None, 1);
            tokio::pin!(write);
            assert!(tokio::time::timeout(Duration::from_millis(25), &mut write).await.is_err());
            if exhaust {
                let failure = write.await.unwrap_err();
                assert!(crate::storage::db::is_lock_contention_message(&failure.message));
                holder.rollback().await.unwrap();
            } else {
                holder.rollback().await.unwrap();
                write.await.unwrap();
            }
            let row: (String,Option<String>,Option<String>,i64) = sqlx::query_as("SELECT status,result,error,json_extract(metadata,'$.execution_started_at_ms') FROM tool_calls WHERE message_id='msg'").fetch_one(&db).await.unwrap();
            let replay: Vec<String> = sqlx::query_scalar("SELECT json_extract(content,'$.content') FROM messages WHERE role='tool'").fetch_all(&db).await.unwrap();
            assert_eq!(calls.get(), 1);
            if exhaust {
                assert_eq!(row, ("pending".into(), None, None, 1000));
                assert!(replay.is_empty());
            } else {
                assert_eq!(row, ("done".into(), Some(output.clone()), None, 1000));
                assert_eq!(replay, vec![output.clone()]);
            }
        }
    }

    #[tokio::test]
    async fn m231_internal_contention_never_enters_model_tool_history() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("internal.db").display());
        let db = crate::storage::db::connect(&url).await.unwrap();
        let writer = SqlitePoolOptions::new().max_connections(1).connect_with(
            url.parse::<sqlx::sqlite::SqliteConnectOptions>().unwrap().busy_timeout(std::time::Duration::ZERO)
        ).await.unwrap();
        let tool: ToolCall = serde_json::from_value(serde_json::json!({
            "id":"m231", "type":"function", "function":{"name":"bash","arguments":"{}"}
        })).unwrap();
        let p = SqlitePersistence { db: writer, session_id: "synthetic".into(), anonymous: false };
        let holder = db.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let error = p.record_tool_call_started("synthetic-message", &tool).await.unwrap_err();
        holder.rollback().await.unwrap();
        assert!(crate::storage::db::is_lock_contention_message(&error.message));
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM messages WHERE role='tool'").fetch_one(&db).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn m90_execution_origin_survives_persistence_recreation() {
        let db = pool().await;
        let tool: ToolCall = serde_json::from_value(serde_json::json!({
            "id": "synthetic-m90", "type": "function",
            "function": {"name": "bash", "arguments": "{\"command\":\"cargo test\"}"}
        })).unwrap();
        let p = SqlitePersistence { db: db.clone(), session_id: "synthetic".into(), anonymous: false };
        p.record_tool_call_started("synthetic-message", &tool).await.unwrap();
        assert_eq!(p.tool_execution_started_at_ms(&tool, 1000).await.unwrap(), 1000);
        drop(p);
        let restored = SqlitePersistence { db, session_id: "synthetic".into(), anonymous: false };
        assert_eq!(restored.tool_execution_started_at_ms(&tool, 1_561_000).await.unwrap(), 1000);
        let timer = codefactory_agent_loop::command_activity::CommandActivityTimer::new(
            restored.tool_execution_started_at_ms(&tool, 1_561_000).await.unwrap());
        assert_eq!(timer.label(1_561_000, "命令", Some("cargo test")), "cargo test 已运行约 26 分钟");
    }

    async fn pool() -> SqlitePool {
        let db = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE messages (id TEXT PRIMARY KEY, session_id TEXT, role TEXT, \
             content TEXT, endpoint_id TEXT, model_id TEXT, input_tokens INTEGER,
             output_tokens INTEGER, tool_calls TEXT, \
             reasoning_content TEXT, usage_request_id TEXT, completion_state TEXT, created_at INTEGER)",
        )
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, created_at INTEGER, updated_at INTEGER)",
        )
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE gate_events (id TEXT PRIMARY KEY, session_id TEXT, kind TEXT, \
             content TEXT, message_id TEXT, created_at INTEGER)",
        )
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE tool_calls (id TEXT PRIMARY KEY, message_id TEXT NOT NULL, \
             tool_name TEXT NOT NULL, arguments TEXT NOT NULL DEFAULT '{}', result TEXT, \
             metadata TEXT, status TEXT NOT NULL DEFAULT 'pending', error TEXT, \
             duration_ms INTEGER, created_at INTEGER NOT NULL)",
        )
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE model_route_attempts (
                id TEXT PRIMARY KEY, root_turn_id TEXT, session_id TEXT,
                endpoint TEXT, model TEXT, policy TEXT, status TEXT,
                failure_code TEXT, output_started INTEGER,
                side_effect_started INTEGER, created_at TEXT, completed_at TEXT,
                provider_status INTEGER, failure_summary TEXT
            )",
        )
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE chat_task_segments (
                id TEXT PRIMARY KEY, previous_segment_id TEXT,
                status TEXT NOT NULL, updated_at INTEGER NOT NULL
            )",
        )
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE chat_turn_state (
                root_turn_id TEXT PRIMARY KEY, task_segment_id TEXT, revision INTEGER NOT NULL,
                objective_id TEXT,
                recovery_attempt INTEGER NOT NULL DEFAULT 0,
                phase TEXT NOT NULL, status TEXT NOT NULL, recent_activity_kind TEXT,
                recent_activity_label TEXT, waiting_reason TEXT, updated_at INTEGER NOT NULL,
                completed_at INTEGER, terminal_reason TEXT
            )",
        )
        .execute(&db)
        .await
        .unwrap();
        crate::agent::objective::ensure_schema(&db).await.unwrap();
        sqlx::query(
            "CREATE TABLE objective_recovery_attempts (
                id TEXT PRIMARY KEY, objective_id TEXT, root_turn_id TEXT,
                delivery_run_id TEXT, domain TEXT NOT NULL, attempt_index INTEGER NOT NULL,
                failure_code TEXT NOT NULL, failure_class TEXT NOT NULL,
                output_started INTEGER NOT NULL, side_effect_started INTEGER NOT NULL,
                queue_wait_ms INTEGER, runtime_ms INTEGER, process_instance TEXT NOT NULL,
                resume_owner TEXT NOT NULL, terminal_decision TEXT NOT NULL,
                created_at INTEGER NOT NULL
            )",
        )
        .execute(&db)
        .await
        .unwrap();
        db
    }

    #[tokio::test]
    async fn rejecting_a_draft_annotates_it_without_rewriting_the_assistant_row() {
        let db = pool().await;
        sqlx::query(
            "INSERT INTO messages (id, session_id, role, content, created_at) \
             VALUES ('a1','s1','assistant','premature done claim',1)",
        )
        .execute(&db)
        .await
        .unwrap();
        let p = SqlitePersistence {
            db: db.clone(),
            session_id: "s1".into(),
            anonymous: false,
        };

        p.mark_rejected_candidate(Some("a1")).await.unwrap();

        // The conversation row is untouched — content AND completion_state.
        let (content, state): (String, Option<String>) =
            sqlx::query_as("SELECT content, completion_state FROM messages WHERE id='a1'")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(content, "premature done claim");
        assert_eq!(state, None, "the gate must not rewrite history in place");

        let (kind, message_id): (String, String) =
            sqlx::query_as("SELECT kind, message_id FROM gate_events WHERE session_id='s1'")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(kind, "rejected_candidate");
        assert_eq!(message_id, "a1");
    }

    #[tokio::test]
    async fn anonymous_rejection_writes_nothing() {
        let db = pool().await;
        let p = SqlitePersistence {
            db: db.clone(),
            session_id: "s1".into(),
            anonymous: true,
        };
        p.mark_rejected_candidate(Some("a1")).await.unwrap();
        let rows: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM gate_events")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(rows.0, 0);
    }

    #[tokio::test]
    async fn gate_control_prompts_go_to_the_side_table_not_the_conversation() {
        let db = pool().await;
        let p = SqlitePersistence {
            db: db.clone(),
            session_id: "s1".into(),
            anonymous: false,
        };
        for state in [
            "gate_recovery",
            "gate_ready",
            "gate_blocked",
            "command_recovery",
        ] {
            p.persist_gate_message("recover: verify then finish", state)
                .await
                .unwrap();
        }

        // The conversation store stays untouched — this is the whole point.
        let messages: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM messages")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(messages.0, 0);

        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT kind, content FROM gate_events WHERE session_id='s1' ORDER BY kind",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(
            rows.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            [
                "command_recovery",
                "gate_blocked",
                "gate_ready",
                "gate_recovery",
            ],
        );
        // RAW, not redacted — forensics is the only reason these rows exist.
        assert!(rows.iter().all(|(_, c)| c == "recover: verify then finish"));
    }

    #[tokio::test]
    async fn user_facing_gate_notices_stay_in_the_conversation() {
        let db = pool().await;
        let p = SqlitePersistence {
            db: db.clone(),
            session_id: "s1".into(),
            anonymous: false,
        };
        p.persist_gate_message("⚠ 以上回复未经完整验证", "gate_warning")
            .await
            .unwrap();
        let (role, state): (String, String) =
            sqlx::query_as("SELECT role, completion_state FROM messages WHERE session_id='s1'")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(role, "user");
        assert_eq!(state, "gate_warning");
        let side: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM gate_events")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(side.0, 0);
    }

    #[tokio::test]
    async fn persist_gate_message_once_dedups_against_the_table_it_writes() {
        let db = pool().await;
        let p = SqlitePersistence {
            db: db.clone(),
            session_id: "s1".into(),
            anonymous: false,
        };
        for _ in 0..2 {
            p.persist_gate_message_once("已在发送前", "已在发送前移除图片", "turn_notice")
                .await
                .unwrap();
            p.persist_gate_message_once("verify", "verify then finish", "gate_recovery")
                .await
                .unwrap();
        }
        let notices: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM messages")
            .fetch_one(&db)
            .await
            .unwrap();
        let control: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM gate_events WHERE kind != 'notice_marker'")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(notices.0, 1, "turn notices dedup within messages");
        assert_eq!(control.0, 1, "gate prompts dedup within gate_events");
    }

    #[tokio::test]
    async fn opaque_notice_marker_dedups_without_leaking_into_the_notice_body() {
        let db = pool().await;
        let p = SqlitePersistence {
            db: db.clone(),
            session_id: "s1".into(),
            anonymous: false,
        };
        for _ in 0..2 {
            p.persist_gate_message_once(
                "tool_amplification:root-1:40",
                "本回合工具调用较多",
                "turn_notice",
            )
            .await
            .unwrap();
        }

        let bodies: Vec<String> =
            sqlx::query_scalar("SELECT content FROM messages WHERE session_id='s1' ORDER BY rowid")
                .fetch_all(&db)
                .await
                .unwrap();
        assert_eq!(bodies, ["本回合工具调用较多"]);
        assert!(!bodies[0].contains("root-1"));
    }

    #[tokio::test]
    async fn root_turn_tool_count_crosses_steers_and_stops_at_the_next_registered_root() {
        let db = pool().await;
        for (id, role, state, created_at) in [
            ("root-1", "user", None, 1_i64),
            ("assistant-1", "assistant", None, 2),
            ("steer-1", "user", None, 3),
            ("assistant-2", "assistant", None, 4),
            ("notice", "system", Some("turn_notice"), 5),
            ("root-2", "user", None, 6),
            ("assistant-3", "assistant", None, 7),
        ] {
            sqlx::query(
                "INSERT INTO messages \
                 (id, session_id, role, content, completion_state, created_at) \
                 VALUES (?,'s1',?,'content',?,?)",
            )
            .bind(id)
            .bind(role)
            .bind(state)
            .bind(created_at)
            .execute(&db)
            .await
            .unwrap();
        }
        for (id, message_id, created_at) in [
            ("tool-1", "assistant-1", 2_i64),
            ("tool-2", "assistant-2", 4),
            ("tool-3", "assistant-3", 7),
        ] {
            sqlx::query(
                "INSERT INTO tool_calls \
                 (id, message_id, tool_name, arguments, status, created_at) \
                 VALUES (?,?,'bash','{}','done',?)",
            )
            .bind(id)
            .bind(message_id)
            .bind(created_at)
            .execute(&db)
            .await
            .unwrap();
        }
        for root_turn_id in ["root-1", "root-2"] {
            sqlx::query(
                "INSERT INTO chat_turn_state \
                 (root_turn_id, revision, phase, status, updated_at) \
                 VALUES (?,1,'working','active',1)",
            )
            .bind(root_turn_id)
            .execute(&db)
            .await
            .unwrap();
        }
        let p = SqlitePersistence {
            db,
            session_id: "s1".into(),
            anonymous: false,
        };

        assert_eq!(p.root_turn_tool_call_count("root-1").await.unwrap(), 2);
        assert_eq!(p.root_turn_tool_call_count("root-2").await.unwrap(), 1);
        assert_eq!(p.root_turn_tool_call_count("missing").await.unwrap(), 0);
    }

    #[tokio::test]
    async fn recoverable_tool_failure_reopens_a_stale_blocked_segment() {
        let db = pool().await;
        sqlx::query(
            "INSERT INTO chat_task_segments (id, status, updated_at) \
             VALUES ('segment-1','blocked',1)",
        )
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO chat_turn_state \
             (root_turn_id, task_segment_id, revision, phase, status, updated_at, completed_at, terminal_reason) \
             VALUES ('root-1','segment-1',1,'working','blocked',1,1,'tool_error')",
        )
        .execute(&db)
        .await
        .unwrap();
        let p = SqlitePersistence {
            db: db.clone(),
            session_id: "s1".into(),
            anonymous: false,
        };

        p.update_turn_activity(&TurnActivityUpdate {
            root_turn_id: "root-1".into(),
            phase: "working".into(),
            status: "active".into(),
            recent_activity_kind: "tool_failed".into(),
            recent_activity_label: "长时工具执行失败，正在尝试恢复".into(),
            waiting_reason: None,
            terminal_reason: None,
        })
        .await
        .unwrap();

        let turn: (String, Option<i64>, Option<String>) = sqlx::query_as(
            "SELECT status, completed_at, terminal_reason FROM chat_turn_state \
             WHERE root_turn_id='root-1'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        let segment: String =
            sqlx::query_scalar("SELECT status FROM chat_task_segments WHERE id='segment-1'")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(turn, ("active".into(), None, None));
        assert_eq!(segment, "active");
    }

    async fn assert_system_owned_failure_does_not_terminalize_objective(status: &str) {
        let db = pool().await;
        sqlx::query(
            "INSERT INTO chat_task_segments (id, status, updated_at) \
             VALUES ('segment-1', 'active', 1)",
        )
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO chat_turn_state \
             (root_turn_id, task_segment_id, revision, phase, status, updated_at) \
             VALUES ('root-1', 'segment-1', 1, 'working', 'active', 1)",
        )
        .execute(&db)
        .await
        .unwrap();
        let p = SqlitePersistence {
            db: db.clone(),
            session_id: "s1".into(),
            anonymous: false,
        };

        p.update_turn_activity(&TurnActivityUpdate {
            root_turn_id: "root-1".into(),
            phase: "finalizing".into(),
            status: status.into(),
            recent_activity_kind: status.into(),
            recent_activity_label: "系统恢复仍由 CodeFactory 持有".into(),
            waiting_reason: Some("等待持久恢复器接管".into()),
            terminal_reason: Some("technical_recovery_exhausted".into()),
        })
        .await
        .unwrap();

        let turn: (String, Option<i64>, Option<String>) = sqlx::query_as(
            "SELECT status, completed_at, terminal_reason FROM chat_turn_state \
             WHERE root_turn_id='root-1'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        let objective_status: String =
            sqlx::query_scalar("SELECT status FROM chat_task_segments WHERE id='segment-1'")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(turn.0, status, "the current transport turn may settle");
        assert!(turn.1.is_some(), "the settled turn keeps its own timestamp");
        assert_eq!(turn.2.as_deref(), Some("technical_recovery_exhausted"));
        assert_eq!(
            objective_status, "active",
            "{status} is system-owned recovery, not an objective terminal state"
        );
    }

    #[tokio::test]
    async fn failed_internal_does_not_terminalize_the_objective() {
        assert_system_owned_failure_does_not_terminalize_objective("failed_internal").await;
    }

    #[tokio::test]
    async fn platform_incident_does_not_terminalize_the_objective() {
        assert_system_owned_failure_does_not_terminalize_objective("platform_incident").await;
    }

    #[tokio::test]
    async fn completed_transport_turn_does_not_complete_the_objective_without_arbitration() {
        let db = pool().await;
        sqlx::query(
            "INSERT INTO chat_task_segments (id, status, updated_at) \
             VALUES ('segment-1', 'active', 1)",
        )
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO chat_turn_state \
             (root_turn_id, task_segment_id, revision, phase, status, updated_at) \
             VALUES ('root-1', 'segment-1', 1, 'working', 'active', 1)",
        )
        .execute(&db)
        .await
        .unwrap();
        let p = SqlitePersistence {
            db: db.clone(),
            session_id: "s1".into(),
            anonymous: false,
        };

        p.update_turn_activity(&TurnActivityUpdate {
            root_turn_id: "root-1".into(),
            phase: "finalizing".into(),
            status: "completed".into(),
            recent_activity_kind: "completed".into(),
            recent_activity_label: "transport Done".into(),
            waiting_reason: None,
            terminal_reason: None,
        })
        .await
        .unwrap();

        let turn: (String, Option<i64>) = sqlx::query_as(
            "SELECT status, completed_at FROM chat_turn_state WHERE root_turn_id='root-1'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        let objective_status: String =
            sqlx::query_scalar("SELECT status FROM chat_task_segments WHERE id='segment-1'")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(turn.0, "completed");
        assert!(turn.1.is_some(), "the transport turn itself is settled");
        assert_eq!(
            objective_status, "active",
            "Done/RunOutcome must not bypass the objective completion arbiter"
        );
    }

    #[tokio::test]
    async fn late_transport_activity_cannot_reopen_completed_objective_projection() {
        let db = pool().await;
        sqlx::query(
            "INSERT INTO objectives \
             (id, revision, kind, status, decision_type, domain, autonomous_completion, \
              requested_acceptance, reached_acceptance, requires_user_action, evidence_ref, \
              created_surface, last_progress_at, created_at, updated_at, completed_at) \
             VALUES ('objective-1', 1, 'informational', 'completed', 'complete', 'chat', 1, \
                     'answered', 'answered', 0, 'test:evidence', 'test', 1, 1, 1, 1)",
        )
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO chat_turn_state \
             (root_turn_id, revision, objective_id, phase, status, updated_at, completed_at, terminal_reason) \
             VALUES ('root-terminal', 7, 'objective-1', 'completed', 'completed', 7, 7, 'complete')",
        )
        .execute(&db)
        .await
        .unwrap();
        let p = SqlitePersistence {
            db: db.clone(),
            session_id: "s1".into(),
            anonymous: false,
        };

        p.update_turn_activity(&TurnActivityUpdate {
            root_turn_id: "root-terminal".into(),
            phase: "working".into(),
            status: "active".into(),
            recent_activity_kind: "tool_running".into(),
            recent_activity_label: "late heartbeat".into(),
            waiting_reason: None,
            terminal_reason: None,
        })
        .await
        .unwrap();

        let row: (i64, String, String, Option<i64>, Option<String>) = sqlx::query_as(
            "SELECT revision, phase, status, completed_at, terminal_reason \
             FROM chat_turn_state WHERE root_turn_id='root-terminal'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(
            row,
            (
                7,
                "completed".into(),
                "completed".into(),
                Some(7),
                Some("complete".into())
            )
        );
    }

    #[tokio::test]
    async fn turn_notice_is_persisted_as_internal_system_provenance() {
        let db = pool().await;
        let p = SqlitePersistence {
            db: db.clone(),
            session_id: "s1".into(),
            anonymous: false,
        };
        p.persist_gate_message("runtime correction", "turn_notice")
            .await
            .unwrap();
        let (role, state): (String, String) =
            sqlx::query_as("SELECT role, completion_state FROM messages WHERE session_id='s1'")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(role, "system");
        assert_eq!(state, "turn_notice");
    }

    #[tokio::test]
    async fn anonymous_writes_nothing_and_persist_message_returns_none() {
        let db = pool().await;
        let p = SqlitePersistence {
            db: db.clone(),
            session_id: "s1".into(),
            anonymous: true,
        };
        assert_eq!(
            p.persist_message(
                "assistant",
                "secret",
                Some(1),
                Some(2),
                None,
                None,
                Some("chatgpt"),
                Some("gpt-5.5"),
                Some("r"),
            )
            .await
            .unwrap(),
            None
        );
        p.persist_gate_message("x", "gate_ready").await.unwrap();
        p.mark_rejected_candidate(Some("m1")).await.unwrap();
        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM messages")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(count.0, 0, "anonymous run left DB rows");
    }

    #[tokio::test]
    async fn assistant_message_persists_the_effective_endpoint_and_model() {
        let db = pool().await;
        let p = SqlitePersistence {
            db: db.clone(),
            session_id: "s1".into(),
            anonymous: false,
        };
        p.persist_message(
            "assistant",
            "ok",
            Some(11),
            Some(7),
            None,
            None,
            Some("deepseek"),
            Some("deepseek-v4-pro"),
            Some("request-1"),
        )
        .await
        .unwrap();

        let actual: (String, String) =
            sqlx::query_as("SELECT endpoint_id, model_id FROM messages LIMIT 1")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(actual, ("deepseek".into(), "deepseek-v4-pro".into()));
    }

    // CF-WINDOW-R8: a model skipped for being outside its usage window is
    // recorded in model_route_attempts with the machine-readable reason and the
    // rule that produced it, next to the route that actually served the turn.
    #[tokio::test]
    async fn route_attempt_journal_records_outside_usage_window_with_its_rule() {
        let db = pool().await;
        let attempts = vec![
            super::super::failover::RouteAttemptSnapshot {
                endpoint: "deepseek".into(),
                model: "deepseek-v4-pro".into(),
                status: "skipped".into(),
                failure_code: Some(
                    r#"outside_usage_window:{"rule":{"mode":"official_off_peak","timezone":"Asia/Shanghai","next_available_ms":1800000000000}"#
                        .into(),
                ),
                ..Default::default()
            },
            super::super::failover::RouteAttemptSnapshot {
                endpoint: "deepseek".into(),
                model: "deepseek-flash".into(),
                status: "succeeded".into(),
                failure_code: None,
                ..Default::default()
            },
        ];
        persist_model_route_attempts(&db, "s1", "user-1", "prefer", &attempts, true, false)
            .await
            .unwrap();

        let rows: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
            "SELECT endpoint, model, status, failure_code
             FROM model_route_attempts ORDER BY rowid",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].1, "deepseek-v4-pro");
        assert_eq!(rows[0].2, "skipped");
        let recorded = rows[0].3.as_deref().unwrap();
        assert!(recorded.starts_with("outside_usage_window:"), "{recorded}");
        // The rule that produced the skip and the next allowed instant both travel
        // with the row, so the wait is explainable after the fact.
        assert!(recorded.contains("official_off_peak"), "{recorded}");
        assert!(recorded.contains("Asia/Shanghai"), "{recorded}");
        assert!(recorded.contains("1800000000000"), "{recorded}");
        assert_eq!(rows[1].2, "succeeded");
    }

    #[tokio::test]
    async fn route_attempt_journal_contains_provenance_but_no_credentials() {
        let db = pool().await;
        let attempts = vec![
            super::super::failover::RouteAttemptSnapshot {
                endpoint: "chatgpt".into(),
                model: "gpt-5.5".into(),
                status: "failed".into(),
                failure_code: Some("AUTH_EXPIRED".into()),
                ..Default::default()
            },
            super::super::failover::RouteAttemptSnapshot {
                endpoint: "deepseek".into(),
                model: "deepseek-v4-pro".into(),
                status: "succeeded".into(),
                failure_code: None,
                ..Default::default()
            },
        ];
        persist_model_route_attempts(&db, "s1", "user-1", "prefer", &attempts, true, false)
            .await
            .unwrap();

        let rows: Vec<(String, String, String, Option<String>, i64, i64)> = sqlx::query_as(
            "SELECT endpoint, model, status, failure_code,
                    output_started, side_effect_started
             FROM model_route_attempts ORDER BY rowid",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].3.as_deref(), Some("AUTH_EXPIRED"));
        assert_eq!(rows[1].0, "deepseek");
        assert_eq!(rows[1].4, 1);
        assert_eq!(rows[1].5, 0);
        let serialized = serde_json::to_string(&rows).unwrap();
        assert!(!serialized.contains("secret"));
        assert!(!serialized.contains("api_key"));
    }

    /// The session list answers "where was I working", so its timestamp and its
    /// order must follow the last real message.
    ///
    /// Display and sorting already read `updated_at`
    /// (`SessionSidebar.tsx`, `ORDER BY updated_at DESC`,
    /// `groupSessionsByProject`), but nothing advanced it when messages
    /// arrived — only changing the model or setting the title did, and the
    /// title is generated once at the start. So it froze at roughly creation
    /// time and a two-hour conversation still showed its opening minute while
    /// sinking below idle sessions.
    #[tokio::test]
    async fn persisting_a_message_advances_the_session_activity_time() {
        let db = pool().await;
        sqlx::query("INSERT INTO sessions (id, created_at, updated_at) VALUES ('s1', 100, 100)")
            .execute(&db)
            .await
            .unwrap();
        let p = SqlitePersistence {
            db: db.clone(),
            session_id: "s1".into(),
            anonymous: false,
        };

        p.persist_message("user", "hello", None, None, None, None, None, None, None)
            .await
            .unwrap();

        let updated: i64 = sqlx::query_scalar("SELECT updated_at FROM sessions WHERE id='s1'")
            .fetch_one(&db)
            .await
            .unwrap();
        assert!(
            updated > 100,
            "a real message must move the session to the top of the list, got {updated}"
        );
    }

    #[tokio::test]
    async fn an_anonymous_session_still_leaves_no_trace() {
        let db = pool().await;
        sqlx::query("INSERT INTO sessions (id, created_at, updated_at) VALUES ('s1', 100, 100)")
            .execute(&db)
            .await
            .unwrap();
        let p = SqlitePersistence {
            db: db.clone(),
            session_id: "s1".into(),
            anonymous: true,
        };

        p.persist_message("user", "hello", None, None, None, None, None, None, None)
            .await
            .unwrap();

        let updated: i64 = sqlx::query_scalar("SELECT updated_at FROM sessions WHERE id='s1'")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(
            updated, 100,
            "anonymous sessions leave no trace by definition"
        );
    }

    #[tokio::test]
    async fn provider_recovery_attempt_persists_stable_code_and_objective_owner() {
        let db = pool().await;
        sqlx::query(
            "INSERT INTO chat_task_segments(id, previous_segment_id, status, updated_at)
             VALUES ('objective', NULL, 'active', 1)",
        )
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO chat_turn_state
             (root_turn_id, task_segment_id, objective_id, revision, recovery_attempt, phase, status, updated_at)
             VALUES ('turn', 'objective', 'objective-opaque-uuid', 1, 0, 'executing', 'active', 1)",
        )
        .execute(&db)
        .await
        .unwrap();
        let persistence = SqlitePersistence {
            db: db.clone(),
            session_id: "session".into(),
            anonymous: false,
        };
        persistence
            .record_recovery_attempt(&RecoveryAttemptRow {
                root_turn_id: "turn".into(),
                domain: "provider".into(),
                attempt_index: 1,
                failure_code: "PROVIDER_OVERLOADED".into(),
                failure_class: "transient_provider".into(),
                output_started: false,
                side_effect_started: false,
                terminal_decision: "continue".into(),
            })
            .await
            .unwrap();

        let row: (String, String, String, i64, i64, String) = sqlx::query_as(
            "SELECT objective_id, failure_code, failure_class,
                    output_started, side_effect_started, terminal_decision
             FROM objective_recovery_attempts",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(row.0, "objective-opaque-uuid");
        assert_eq!(row.1, "PROVIDER_OVERLOADED");
        assert_eq!(row.2, "transient_provider");
        assert_eq!((row.3, row.4), (0, 0));
        assert_eq!(row.5, "continue");
        let attempts: i64 = sqlx::query_scalar(
            "SELECT recovery_attempt FROM chat_turn_state WHERE root_turn_id='turn'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(attempts, 1);
    }

    #[tokio::test]
    async fn recovery_attempt_refuses_to_invent_an_objective_identity() {
        let db = pool().await;
        sqlx::query(
            "INSERT INTO chat_turn_state
             (root_turn_id, task_segment_id, objective_id, revision, recovery_attempt, phase, status, updated_at)
             VALUES ('legacy-turn', NULL, NULL, 1, 0, 'executing', 'active', 1)",
        )
        .execute(&db)
        .await
        .unwrap();
        let persistence = SqlitePersistence {
            db: db.clone(),
            session_id: "session".into(),
            anonymous: false,
        };
        let error = persistence
            .record_recovery_attempt(&RecoveryAttemptRow {
                root_turn_id: "legacy-turn".into(),
                domain: "provider".into(),
                attempt_index: 1,
                failure_code: "PROVIDER_OVERLOADED".into(),
                failure_class: "transient_provider".into(),
                output_started: false,
                side_effect_started: false,
                terminal_decision: "continue".into(),
            })
            .await
            .unwrap_err();
        assert!(error.to_string().contains("objective identity"));
        let attempts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM objective_recovery_attempts")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(attempts, 0);
    }

    #[tokio::test]
    async fn forced_reprompt_preserves_one_opaque_objective_across_four_projections() {
        use crate::agent::delivery_run::{
            self, DeliveryIdentityRevision, DeliveryObservation, NewDeliveryRun, ProcessIdentity,
        };
        use crate::agent::objective::{ObjectiveKind, ObjectiveStore};

        let db = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&db).await.unwrap();
        // Match the production startup order: sqlx versions the additive
        // migrations, then both recovery stores idempotently install their
        // compatibility projections for historical databases.
        crate::agent::objective::ensure_schema(&db).await.unwrap();
        delivery_run::ensure_schema(&db).await.unwrap();
        sqlx::query(
            "INSERT INTO sessions(id, title, cwd, model_id, created_at, updated_at)
             VALUES ('session-objective-chain', 'test', '/workspace', 'model', 1, 1)",
        )
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO chat_task_segments
             (id, session_id, ordinal, title, status, goal_root_turn_id,
              previous_segment_id, created_at, updated_at)
             VALUES
             ('segment-original', 'session-objective-chain', 1, 'original', 'active',
              'turn-original', NULL, 1, 1),
             ('segment-reprompt', 'session-objective-chain', 2, 'reprompt', 'active',
              'turn-reprompt', 'segment-original', 2, 2)",
        )
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO chat_turn_state
             (root_turn_id, session_id, task_segment_id, revision, phase, status,
              recovery_attempt, started_at, updated_at)
             VALUES
             ('turn-original', 'session-objective-chain', 'segment-original', 1,
              'executing', 'active', 0, 1, 1),
             ('turn-reprompt', 'session-objective-chain', 'segment-reprompt', 1,
              'executing', 'active', 0, 2, 2)",
        )
        .execute(&db)
        .await
        .unwrap();

        let store = ObjectiveStore::new(db.clone());
        let original = store
            .ensure_chat_objective(
                "session-objective-chain",
                "turn-original",
                ObjectiveKind::Delivery,
                "through_release",
            )
            .await
            .unwrap();
        assert!(!original.id.starts_with("chat:"));
        assert!(!original.id.starts_with("chat-turn:"));
        assert!(!original.id.starts_with("task:"));
        let continued = store
            .ensure_or_continue_chat_objective(
                "session-objective-chain",
                "turn-reprompt",
                Some("turn-original"),
                ObjectiveKind::Delivery,
                "through_release",
            )
            .await
            .unwrap();
        assert_eq!(continued.id, original.id);

        let persistence = SqlitePersistence {
            db: db.clone(),
            session_id: "session-objective-chain".into(),
            anonymous: false,
        };
        persistence
            .record_recovery_attempt(&RecoveryAttemptRow {
                root_turn_id: "turn-reprompt".into(),
                domain: "provider".into(),
                attempt_index: 1,
                failure_code: "PROVIDER_OVERLOADED".into(),
                failure_class: "transient_provider".into(),
                output_started: false,
                side_effect_started: false,
                terminal_decision: "continue".into(),
            })
            .await
            .unwrap();

        let process = ProcessIdentity::new("process-chain", "1.79.2", "17902");
        let run = NewDeliveryRun {
            id: "delivery-chain-run".into(),
            objective_id: original.id.clone(),
            run_kind: "deliver_changes".into(),
            session_id: Some("session-objective-chain".into()),
            root_turn_id: Some("turn-reprompt".into()),
            task_segment_id: Some("segment-reprompt".into()),
            task_id: None,
            workspace_path: "/workspace".into(),
            worktree_identity: "worktree:chain".into(),
            repo_identity: "repo:chain".into(),
            base_branch: "main".into(),
            head_branch: "feature/chain".into(),
            change_set_digest: "digest-before".into(),
            expected_head_sha: "aaa".into(),
            canonical_pr_number: None,
            canonical_pr_url: None,
            canonical_head_sha: None,
            requested_ceiling: "through_release".into(),
            reached_ceiling: "local".into(),
            stage: "delivery".into(),
            status: "waiting".into(),
            wait_class: Some("wait_retryable".into()),
            next_action: Some("continue".into()),
            next_action_authorized: true,
            autonomous_completion: true,
        };
        let now = Utc::now().timestamp_millis();
        let epoch = delivery_run::create_delivery_run(&db, &run, &process, now, 60_000)
            .await
            .unwrap();
        let mut revision = DeliveryIdentityRevision {
            receipt_id: String::new(),
            objective_id: original.id.clone(),
            repo_identity: run.repo_identity.clone(),
            worktree_identity: run.worktree_identity.clone(),
            previous_expected_head_sha: "aaa".into(),
            previous_change_set_digest: "digest-before".into(),
            next_expected_head_sha: "bbb".into(),
            next_change_set_digest: "digest-after".into(),
        };
        revision.receipt_id =
            delivery_run::delivery_identity_revision_receipt_id(&run.id, &revision);
        delivery_run::record_delivery_observation(
            &db,
            &run.id,
            &process,
            epoch,
            &DeliveryObservation {
                head_branch: run.head_branch.clone(),
                stage: "push".into(),
                status: "waiting".into(),
                wait_class: Some("wait_retryable".into()),
                next_action: Some("observe_ci".into()),
                reached_ceiling: "pushed".into(),
                expected_head_sha: "bbb".into(),
                canonical_pr_number: None,
                canonical_pr_url: None,
                canonical_head_sha: None,
                failure_signature: None,
                core_input: None,
                identity_revision: Some(revision),
            },
            now + 1,
            60_000,
        )
        .await
        .unwrap();

        let projection: (i64, i64, String, String) = sqlx::query_as(
            "WITH identity_projection(objective_id) AS (
               SELECT objective_id FROM chat_turn_state
                WHERE root_turn_id IN ('turn-original','turn-reprompt')
               UNION ALL
               SELECT objective_id FROM objective_recovery_attempts
                WHERE root_turn_id='turn-reprompt'
               UNION ALL
               SELECT objective_id FROM delivery_runs
                WHERE root_turn_id='turn-reprompt'
               UNION ALL
               SELECT objective_id FROM delivery_identity_revisions
                WHERE run_id='delivery-chain-run'
             )
             SELECT COUNT(*), COUNT(DISTINCT objective_id),
                    MIN(objective_id), MAX(objective_id)
             FROM identity_projection",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(projection.0, 5);
        assert_eq!(projection.1, 1);
        assert_eq!(projection.2, original.id);
        assert_eq!(projection.3, original.id);
        let objective_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM objectives")
            .fetch_one(&db)
            .await
            .unwrap();
        let run_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM delivery_runs WHERE objective_id=?")
                .bind(&continued.id)
                .fetch_one(&db)
                .await
                .unwrap();
        let receipt_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM delivery_identity_revisions")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!((objective_count, run_count, receipt_count), (1, 1, 1));
    }
}
