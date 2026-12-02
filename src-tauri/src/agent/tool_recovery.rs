// SPDX-License-Identifier: Apache-2.0
//! Durable observation and takeover settlement for native tool mutations.
//!
//! A provider tool call is not an execution receipt.  This module records a
//! privacy-preserving resource snapshot before dispatch and is the only place
//! that may turn a crash-left generic receipt into replay or replan authority.

use anyhow::{anyhow, bail, Result};
use codefactory_agent_loop::tool::MutationPermit;
use sha2::{Digest, Sha256};
use sqlx::{Row, Sqlite, SqliteConnection, SqlitePool, Transaction};
use std::path::{Component, Path, PathBuf};

use super::objective::{ClaimedRemediation, ObjectiveStore};
use crate::util::no_window::NoWindow;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolRecoveryDisposition {
    RetryExact,
    ReplanCurrentState,
    ResumeWithoutReceipt,
    ObserveOnly,
}

#[derive(Debug, Clone)]
pub(crate) struct ToolRecoveryPlan {
    pub resource_kind: &'static str,
    pub replay_policy: &'static str,
    pub safe_locator_json: String,
    pub precondition_digest: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SnapshotObservation {
    Unchanged,
    Changed,
    Unknown,
}

#[derive(Clone)]
pub(crate) struct ToolRecoveryStore {
    pool: SqlitePool,
}

impl ToolRecoveryStore {
    pub(crate) fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    pub(crate) async fn ensure_schema(pool: &SqlitePool) -> Result<()> {
        sqlx::raw_sql(include_str!(
            "../../migrations/0015_tool_recovery_contracts.sql"
        ))
        .execute(pool)
        .await?;
        Ok(())
    }

    pub(crate) async fn prepare(
        &self,
        tool_name: &str,
        args: &serde_json::Value,
        cwd: &Path,
        session_id: Option<&str>,
        root_turn_id: Option<&str>,
    ) -> Result<Option<ToolRecoveryPlan>> {
        let plan = match tool_name {
            "write_pptx" | "write_docx" => {
                file_plan(cwd, args.get("path").and_then(serde_json::Value::as_str)).await?
            }
            "edit_pptx" | "format_pptx" => {
                let requested = args
                    .get("out_path")
                    .and_then(serde_json::Value::as_str)
                    .or_else(|| args.get("path").and_then(serde_json::Value::as_str));
                file_plan(cwd, requested).await?
            }
            "edit_xlsx" => {
                file_plan(cwd, args.get("path").and_then(serde_json::Value::as_str)).await?
            }
            "skill_create" | "skill_update" | "skill_delete" | "skill_fetch" => {
                Some(ToolRecoveryPlan {
                    resource_kind: "user_skills",
                    replay_policy: "exact_if_unchanged",
                    safe_locator_json: "{}".into(),
                    precondition_digest: user_skills_digest()?,
                })
            }
            "update_plan" => {
                let (Some(session_id), Some(root_turn_id)) = (session_id, root_turn_id) else {
                    return Ok(None);
                };
                Some(ToolRecoveryPlan {
                    resource_kind: "session_plan",
                    replay_policy: "exact_if_unchanged",
                    safe_locator_json: serde_json::json!({
                        "session_id": session_id,
                        "root_turn_id": root_turn_id,
                    })
                    .to_string(),
                    precondition_digest: {
                        let mut conn = self.pool.acquire().await?;
                        session_plan_digest(&mut conn, session_id, root_turn_id).await?
                    },
                })
            }
            "delegate_tasks" | "dispatch_parallel_tasks" => {
                let Some(session_id) = session_id else {
                    return Ok(None);
                };
                Some(ToolRecoveryPlan {
                    resource_kind: "session_tasks",
                    replay_policy: "exact_if_unchanged",
                    safe_locator_json: serde_json::json!({"session_id": session_id}).to_string(),
                    precondition_digest: {
                        let mut conn = self.pool.acquire().await?;
                        session_tasks_digest(&mut conn, session_id).await?
                    },
                })
            }
            "schedule_wakeup" | "wakeup_cancel" | "background_task_start"
            | "background_task_stop" | "memory_save" => {
                let Some(session_id) = session_id else {
                    return Ok(None);
                };
                Some(ToolRecoveryPlan {
                    resource_kind: "session_tasks",
                    replay_policy: "exact_if_unchanged",
                    safe_locator_json: serde_json::json!({"session_id": session_id}).to_string(),
                    precondition_digest: {
                        let mut conn = self.pool.acquire().await?;
                        session_system_state_digest(&mut conn, session_id).await?
                    },
                })
            }
            name if name.starts_with("pm_") && name != "pm_worker_status" => {
                let Some(session_id) = session_id else {
                    return Ok(None);
                };
                Some(ToolRecoveryPlan {
                    resource_kind: "session_tasks",
                    replay_policy: "exact_if_unchanged",
                    safe_locator_json: serde_json::json!({"session_id": session_id}).to_string(),
                    precondition_digest: {
                        let mut conn = self.pool.acquire().await?;
                        pm_runtime_digest(&mut conn, session_id).await?
                    },
                })
            }
            "bash" => {
                let command = args
                    .get("command")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                let named_file =
                    exact_local_append_target(command).or_else(|| fetch_output_target(command));
                if let Some(observer) = remote_delivery_observer(command) {
                    Some(ToolRecoveryPlan {
                        resource_kind: "workspace_git",
                        replay_policy: "never_after_dispatch",
                        safe_locator_json: serde_json::json!({"remote_observer": observer}).to_string(),
                        precondition_digest: remote_delivery_digest(cwd, &observer).await?,
                    })
                } else if let Some(relative) = named_file {
                    file_plan(cwd, Some(&relative)).await?
                } else if escapes_workspace_observation(command) {
                    None
                } else {
                    // The workspace digest answers the only question recovery
                    // asks — did anything change? — for `git commit` and for a
                    // build script alike. Which binary runs is a permission
                    // decision the user already made; it is not what makes an
                    // effect observable, and treating an allowlist as if it
                    // were left `npm install`, `pip install` and every project
                    // script with no observer that could ever be built.
                    Some(ToolRecoveryPlan {
                        resource_kind: "workspace_git",
                        replay_policy: "never_after_dispatch",
                        safe_locator_json: "{}".into(),
                        precondition_digest: workspace_git_digest(cwd).await?,
                    })
                }
            }
            // Every future native mutation fails closed until it names a
            // bounded observer. A successful provider return is not enough.
            _ => None,
        };
        Ok(plan)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn create_contract_in_tx(
        tx: &mut Transaction<'_, Sqlite>,
        receipt_id: &str,
        objective_id: &str,
        objective_revision: i64,
        binding_id: &str,
        resource_generation: i64,
        action_fingerprint: &str,
        tool_call_id: &str,
        plan: ToolRecoveryPlan,
        dispatch_owner: Option<&str>,
        dispatch_claim_epoch: i64,
        now: i64,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO tool_recovery_contracts
             (receipt_id, objective_id, objective_revision, binding_id,
              resource_generation, action_fingerprint, tool_call_id,
              resource_kind, replay_policy, safe_locator_json,
              precondition_digest, state, dispatch_owner,
              dispatch_claim_epoch, dispatch_generation, dispatch_started_at,
              created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'dispatching', ?, ?, 1, ?, ?, ?)",
        )
        .bind(receipt_id)
        .bind(objective_id)
        .bind(objective_revision)
        .bind(binding_id)
        .bind(resource_generation)
        .bind(action_fingerprint)
        .bind(tool_call_id)
        .bind(plan.resource_kind)
        .bind(plan.replay_policy)
        .bind(plan.safe_locator_json)
        .bind(plan.precondition_digest)
        .bind(dispatch_owner)
        .bind(dispatch_claim_epoch.max(0))
        .bind(now)
        .bind(now)
        .bind(now)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    /// Called only after the serial provider request boundary has fenced the
    /// previous request. Observe local receipts before the provider safety gate.
    pub(crate) async fn reconcile_provider_boundary(
        &self, objective_id: &str, binding_id: &str, generation: i64,
    ) -> Result<()> {
        let rows = sqlx::query("SELECT receipt.id, objective.session_id FROM side_effect_receipts receipt
            JOIN tool_recovery_contracts contract ON contract.receipt_id=receipt.id
            JOIN objectives objective ON objective.id=receipt.objective_id
            WHERE receipt.objective_id=? AND receipt.binding_id=?
            AND contract.resource_generation=? AND contract.resource_kind IN ('workspace_git','workspace_file')
            AND receipt.status IN ('started','unknown')")
            .bind(objective_id).bind(binding_id).bind(generation).fetch_all(&self.pool).await?;
        for row in rows {
            let receipt: String = row.get("id");
            let finished: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM tool_recovery_call_links link
                JOIN tool_calls tool ON tool.id=link.tool_call_id WHERE link.receipt_id=?
                AND tool.status IN ('done','error')
                AND (tool.result IS NOT NULL OR tool.error IS NOT NULL))")
                .bind(&receipt).fetch_one(&self.pool).await?;
            let file: bool = sqlx::query_scalar("SELECT resource_kind='workspace_file' FROM tool_recovery_contracts WHERE receipt_id=?")
                .bind(&receipt).fetch_one(&self.pool).await?;
            if finished || file || self.local_receipt_is_bounded(&receipt).await? {
                let session: String = row.get("session_id");
                let cwd: String = sqlx::query_scalar("SELECT cwd FROM sessions WHERE id=?")
                    .bind(session).fetch_one(&self.pool).await?;
                self.settle_foreground(&receipt, Path::new(&cwd), false).await?;
            }
        }
        Ok(())
    }

    async fn local_receipt_is_bounded(&self, receipt_id: &str) -> Result<bool> {
        let calls = sqlx::query("SELECT tool.tool_name, tool.arguments FROM tool_recovery_call_links link
            JOIN tool_calls tool ON tool.id=link.tool_call_id WHERE link.receipt_id=?")
            .bind(receipt_id).fetch_all(&self.pool).await?;
        Ok(!calls.is_empty() && calls.iter().all(|call| {
            let name: String = call.get("tool_name");
            let arguments: String = call.get("arguments");
            let args: serde_json::Value = serde_json::from_str(&arguments).unwrap_or_default();
            name == "bash" && args.get("command").and_then(|v| v.as_str())
                .is_some_and(command_has_bounded_local_effects)
        }))
    }

    pub(crate) async fn settle_foreground(
        &self,
        receipt_id: &str,
        cwd: &Path,
        succeeded: bool,
    ) -> Result<bool> {
        let row = sqlx::query(
            "SELECT resource_kind, safe_locator_json, precondition_digest
             FROM tool_recovery_contracts WHERE receipt_id=?",
        )
        .bind(receipt_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(false);
        };
        let kind: String = row.try_get("resource_kind")?;
        let locator: String = row.try_get("safe_locator_json")?;
        let pre: String = row.try_get("precondition_digest")?;
        let current = match snapshot_digest(&self.pool, cwd, &kind, &locator).await {
            Ok(current) => current,
            Err(error) => {
                // M305/R3: the observer is evidence, not the mutation itself. A
                // schema/read failure after the native tool returned must not
                // erase a side effect that already landed or end the agent run.
                let now = chrono::Utc::now().timestamp_millis();
                let detail = error.to_string();
                let mut tx = self.pool.begin().await?;
                let contract_state = if succeeded { "settled_reconciled" } else { "still_unknown" };
                let receipt_status = if succeeded { "reconciled" } else { "unknown" };
                sqlx::query(
                    "UPDATE tool_recovery_contracts
                     SET state=?, observation_count=observation_count+1,
                         observed_at=?, settled_at=CASE WHEN ?='settled_reconciled' THEN ? ELSE settled_at END,
                         updated_at=?
                     WHERE receipt_id=? AND state IN ('dispatching','unknown')",
                )
                .bind(contract_state).bind(now).bind(contract_state).bind(now).bind(now).bind(receipt_id)
                .execute(&mut *tx).await?;
                sqlx::query(
                    "UPDATE side_effect_receipts SET status=?, summary_json=?, observed_at=?
                     WHERE id=? AND status IN ('started','unknown')",
                )
                .bind(receipt_status)
                .bind(serde_json::json!({
                    "status": if succeeded { "done" } else { "error" },
                    "recovery": "observation_failed_continuing",
                    "observation_error": detail,
                }).to_string())
                .bind(now).bind(receipt_id).execute(&mut *tx).await?;
                tx.commit().await?;
                tracing::warn!(receipt_id, error = %error, "tool recovery observation failed after dispatch; preserving tool result and continuing");
                return Ok(true);
            }
        };
        let local = kind == "workspace_file" || (kind == "workspace_git" && self.local_receipt_is_bounded(receipt_id).await?);
        // A returned foreground error is known, even for an opaque local
        // program. It is not permission to replay an external write.
        let finished: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM tool_recovery_call_links link
            JOIN tool_calls tool ON tool.id=link.tool_call_id WHERE link.receipt_id=?
            AND tool.status IN ('done','error')
                AND (tool.result IS NOT NULL OR tool.error IS NOT NULL))")
            .bind(receipt_id).fetch_one(&self.pool).await?;
        let now = chrono::Utc::now().timestamp_millis();
        let mut tx = self.pool.begin().await?;
        if succeeded {
            let current = current.ok_or_else(|| anyhow!("post-dispatch resource is unreadable"))?;
            let updated = sqlx::query(
                "UPDATE tool_recovery_contracts
                 SET state='settled_committed', postcondition_digest=?,
                     observation_count=observation_count+1, observed_at=?, settled_at=?, updated_at=?
                 WHERE receipt_id=? AND state IN ('dispatching','unknown')",
            )
            .bind(current)
            .bind(now)
            .bind(now)
            .bind(now)
            .bind(receipt_id)
            .execute(&mut *tx)
            .await?;
            let recovered: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM tool_recovery_reconciliations WHERE receipt_id=?",
            )
            .bind(receipt_id)
            .fetch_one(&mut *tx)
            .await?;
            if recovered > 0 {
                terminalize_linked_calls(
                    &mut tx,
                    receipt_id,
                    "done",
                    "系统已确认安全重试完成；旧工具调用已收敛，不会再次执行。",
                    now,
                )
                .await?;
            }
            if updated.rows_affected() != 1 {
                bail!("tool recovery contract changed before foreground settlement");
            }
            sqlx::query(
                "UPDATE side_effect_receipts SET status='committed',
                   summary_json=?, observed_at=?
                 WHERE id=? AND status IN ('started','unknown')",
            )
            .bind(serde_json::json!({"status": "done"}).to_string())
            .bind(now)
            .bind(receipt_id)
            .execute(&mut *tx)
            .await?;
        } else {
            let observed = current.as_deref();
            let state = if observed == Some(pre.as_str()) {
                "observed_unchanged"
            } else if observed.is_some() {
                "observed_changed"
            } else {
                "still_unknown"
            };
            sqlx::query(
                "UPDATE tool_recovery_contracts SET state=?, observation_count=observation_count+1,
                   observed_at=?, updated_at=? WHERE receipt_id=? AND state IN ('dispatching','unknown')",
            )
            .bind(state)
            .bind(now)
            .bind(now)
            .bind(receipt_id)
            .execute(&mut *tx)
            .await?;
            // M106: a bounded local snapshot is an observation, not an
            // unknown external write. Preserve non-replay authority when the
            // workspace changed; unchanged means the agent must retry/replan.
            let receipt_status = if local && observed == Some(pre.as_str()) {
                "cancelled"
            } else if (local && observed.is_some()) || finished {
                "reconciled"
            } else {
                "unknown"
            };
            if receipt_status != "unknown" {
                sqlx::query("UPDATE tool_recovery_contracts SET state=?, postcondition_digest=?, settled_at=?,
                    dispatch_owner=NULL, dispatch_claim_epoch=0,
                    dispatch_generation=CASE WHEN ?='cancelled' THEN 0 ELSE dispatch_generation END,
                    dispatch_started_at=CASE WHEN ?='cancelled' THEN NULL ELSE dispatch_started_at END
                    WHERE receipt_id=?")
                    .bind(if receipt_status == "cancelled" { "cancelled" } else { "settled_reconciled" })
                    .bind(observed).bind(now).bind(receipt_status).bind(receipt_status).bind(receipt_id)
                    .execute(&mut *tx).await?;
            }
            sqlx::query(
                "UPDATE side_effect_receipts SET status=?, summary_json=?, observed_at=?
                 WHERE id=? AND status IN ('started','unknown')",
            )
            .bind(receipt_status)
            .bind(serde_json::json!({"status": "error", "recovery": if receipt_status == "cancelled" {
                "workspace unchanged; previous command failed; re-execute corrected command"
            } else if receipt_status == "reconciled" {
                "workspace changed; inspect current diff before continuing; do not replay blindly"
            } else { "external state remains unknown" }}).to_string())
            .bind(now)
            .bind(receipt_id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    /// A shell that rejected the executable or its invocation did not admit
    /// the requested action. When the bounded workspace observer also proves
    /// that nothing changed, terminalize the write-ahead receipt as cancelled
    /// instead of leaving an `unknown` record that can restart the Objective
    /// forever after the corrected command succeeds.
    pub(crate) async fn settle_rejected_foreground(
        &self,
        receipt_id: &str,
        cwd: &Path,
        failure_code: &str,
    ) -> Result<bool> {
        let row = sqlx::query(
            "SELECT resource_kind, safe_locator_json, precondition_digest, state
             FROM tool_recovery_contracts WHERE receipt_id=?",
        )
        .bind(receipt_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(false);
        };
        let state: String = row.try_get("state")?;
        if state == "cancelled" {
            return Ok(true);
        }
        let kind: String = row.try_get("resource_kind")?;
        let locator: String = row.try_get("safe_locator_json")?;
        let precondition: String = row.try_get("precondition_digest")?;
        let Some(current) = snapshot_digest(&self.pool, cwd, &kind, &locator).await? else {
            return Ok(false);
        };
        if current != precondition {
            return Ok(false);
        }

        let mut tx = self.pool.begin().await?;
        cancel_no_effect_in_tx(
            &mut tx,
            receipt_id,
            &current,
            "typed_command_rejected",
            failure_code,
        )
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// CF-TRS-R1/R2 (U29): settle a receipt as "no effect" on evidence only.
    ///
    /// A tool's own error text is never the evidence. The guarded resource is
    /// re-observed and must still match the digest captured when the receipt was
    /// opened, so a call that already changed the world keeps its `unknown`
    /// receipt and the spec's counter-example keeps its full strength, while a
    /// call that provably never landed stops fencing the Objective — `cancelled`
    /// is not a fence status.
    pub(crate) async fn settle_no_effect_foreground(
        &self,
        receipt_id: &str,
        cwd: &Path,
        recovery_label: &str,
        failure_code: &str,
    ) -> Result<bool> {
        let Some(current) = self.unchanged_since_precondition(receipt_id, cwd).await? else {
            return Ok(false);
        };
        let mut tx = self.pool.begin().await?;
        cancel_no_effect_in_tx(&mut tx, receipt_id, &current, recovery_label, failure_code).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// The same evidence, inside a caller-owned transaction. The mutation fence
    /// uses this so re-observing and settling cannot straddle two write
    /// transactions.
    pub(crate) async fn settle_no_effect_in_tx(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
        receipt_id: &str,
        cwd: &Path,
        recovery_label: &str,
        failure_code: &str,
    ) -> Result<bool> {
        let Some(current) = unchanged_since_precondition_in(tx, receipt_id, cwd).await? else {
            return Ok(false);
        };
        cancel_no_effect_in_tx(tx, receipt_id, &current, recovery_label, failure_code).await
    }

    async fn unchanged_since_precondition(
        &self,
        receipt_id: &str,
        cwd: &Path,
    ) -> Result<Option<String>> {
        let mut conn = self.pool.acquire().await?;
        unchanged_since_precondition_in(&mut conn, receipt_id, cwd).await
    }

    pub(crate) async fn reconcile_claimed(
        &self,
        claim: &ClaimedRemediation,
        permit: &MutationPermit,
    ) -> Result<ToolRecoveryDisposition> {
        if !ObjectiveStore::new(self.pool.clone())
            .claim_is_current(permit)
            .await?
        {
            bail!("Tool recovery claim is no longer current");
        }
        if let Some(row) = sqlx::query(
            "SELECT reconciliation.disposition, reconciliation.claim_epoch, receipt.status
             FROM tool_recovery_reconciliations reconciliation
             JOIN side_effect_receipts receipt ON receipt.id=reconciliation.receipt_id
             WHERE reconciliation.remediation_id=?",
        )
        .bind(&claim.remediation_id)
        .fetch_optional(&self.pool)
        .await?
        {
            let disposition: String = row.try_get("disposition")?;
            let decision_epoch: i64 = row.try_get("claim_epoch")?;
            let receipt_status: String = row.try_get("status")?;
            if decision_epoch == claim.claim_epoch {
                return match disposition.as_str() {
                    "retry_exact" => Ok(ToolRecoveryDisposition::RetryExact),
                    "replan_current_state" => Ok(ToolRecoveryDisposition::ReplanCurrentState),
                    _ => bail!("invalid durable Tool reconciliation disposition"),
                };
            }
            if matches!(receipt_status.as_str(), "committed" | "reconciled") {
                self.adopt_terminal_reconciliation(claim, permit).await?;
                return Ok(ToolRecoveryDisposition::ReplanCurrentState);
            }
        }
        let Some(binding_id) = claim.binding_id.as_deref() else {
            return Ok(ToolRecoveryDisposition::ObserveOnly);
        };
        let rows = sqlx::query(
            "SELECT receipt.id, receipt.status,
                    generic.resource_kind, generic.safe_locator_json,
                    generic.precondition_digest, generic.replay_policy,
                    file.safe_locator_json AS file_locator,
                    file.precondition_digest AS file_precondition,
                    file.expected_postcondition_digest AS file_expected
             FROM side_effect_receipts receipt
             LEFT JOIN tool_recovery_contracts generic ON generic.receipt_id=receipt.id
             LEFT JOIN side_effect_observation_contracts file ON file.receipt_id=receipt.id
             WHERE receipt.objective_id=? AND receipt.binding_id=?
               AND receipt.status IN ('started','unknown')",
        )
        .bind(&claim.objective.id)
        .bind(binding_id)
        .fetch_all(&self.pool)
        .await?;
        if rows.is_empty() {
            return Ok(match claim.failure_code.as_str() {
                "tool_observation_contract_missing" | "mutation_permit_lost" => {
                    ToolRecoveryDisposition::ResumeWithoutReceipt
                }
                _ => ToolRecoveryDisposition::ObserveOnly,
            });
        }
        if rows.len() != 1 {
            return Ok(ToolRecoveryDisposition::ObserveOnly);
        }
        let row = &rows[0];
        let receipt_id: String = row.try_get("id")?;
        let cwd = working_directory_for_claim(&self.pool, claim).await?;
        let mut generic_replay_policy = None;
        let observation = if let Ok(kind) = row.try_get::<String, _>("resource_kind") {
            let locator: String = row.try_get("safe_locator_json")?;
            let pre: String = row.try_get("precondition_digest")?;
            generic_replay_policy = row.try_get::<String, _>("replay_policy").ok();
            match snapshot_digest(&self.pool, &cwd, &kind, &locator).await? {
                Some(current) if current == pre => SnapshotObservation::Unchanged,
                Some(_) => SnapshotObservation::Changed,
                None => SnapshotObservation::Unknown,
            }
        } else if let Ok(locator) = row.try_get::<String, _>("file_locator") {
            let pre: String = row.try_get("file_precondition")?;
            let expected: String = row.try_get("file_expected")?;
            match observe_exact_file(&cwd, &locator, &pre, &expected).await {
                Some(current) if current == expected => SnapshotObservation::Changed,
                Some(current) if current == pre => SnapshotObservation::Unchanged,
                Some(_) => SnapshotObservation::Changed,
                None => SnapshotObservation::Unknown,
            }
        } else {
            return Ok(ToolRecoveryDisposition::ObserveOnly);
        };
        match observation {
            SnapshotObservation::Unknown => Ok(ToolRecoveryDisposition::ObserveOnly),
            SnapshotObservation::Unchanged => {
                if generic_replay_policy.as_deref() == Some("never_after_dispatch") {
                    return Ok(ToolRecoveryDisposition::ObserveOnly);
                }
                self.mark_retryable(&receipt_id, claim, permit).await?;
                Ok(ToolRecoveryDisposition::RetryExact)
            }
            SnapshotObservation::Changed => {
                self.settle_reconciled(&receipt_id, claim, permit).await?;
                Ok(ToolRecoveryDisposition::ReplanCurrentState)
            }
        }
    }

    async fn mark_retryable(
        &self,
        receipt_id: &str,
        claim: &ClaimedRemediation,
        permit: &MutationPermit,
    ) -> Result<()> {
        let now = chrono::Utc::now().timestamp_millis();
        let mut tx = self.pool.begin().await?;
        require_claim_in_tx(&mut tx, claim, permit, now).await?;
        let generic = sqlx::query(
            "UPDATE tool_recovery_contracts SET state='observed_unchanged',
               dispatch_owner=?, dispatch_claim_epoch=?, observation_count=observation_count+1,
               observed_at=?, updated_at=?
             WHERE receipt_id=? AND dispatch_claim_epoch<?
               AND state IN ('dispatching','unknown','observed_unchanged')",
        )
        .bind(&permit.owner)
        .bind(permit.claim_epoch)
        .bind(now)
        .bind(now)
        .bind(receipt_id)
        .bind(permit.claim_epoch)
        .execute(&mut *tx)
        .await?;
        let file = if generic.rows_affected() == 0 {
            sqlx::query(
                "UPDATE side_effect_observation_contracts
                 SET state='definitely_not_applied', last_dispatch_epoch=?,
                     observation_count=observation_count+1, observed_at=?
                 WHERE receipt_id=? AND last_dispatch_epoch<?",
            )
            .bind(permit.claim_epoch)
            .bind(now)
            .bind(receipt_id)
            .bind(permit.claim_epoch)
            .execute(&mut *tx)
            .await?
            .rows_affected()
        } else {
            0
        };
        if generic.rows_affected() + file != 1 {
            bail!("Tool retry authority was already consumed or changed");
        }
        terminalize_linked_calls(
            &mut tx,
            receipt_id,
            "waiting",
            "系统确认此前工具副作用未发生；正在以同一目标和新租约安全重试。",
            now,
        )
        .await?;
        sqlx::query(
            "INSERT INTO tool_recovery_reconciliations
             (receipt_id, remediation_id, claim_epoch, disposition, created_at)
             VALUES (?, ?, ?, 'retry_exact', ?)
             ON CONFLICT(remediation_id) DO UPDATE SET
               receipt_id=excluded.receipt_id, claim_epoch=excluded.claim_epoch,
               disposition=excluded.disposition, created_at=excluded.created_at",
        )
        .bind(receipt_id)
        .bind(&claim.remediation_id)
        .bind(claim.claim_epoch)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn settle_reconciled(
        &self,
        receipt_id: &str,
        claim: &ClaimedRemediation,
        permit: &MutationPermit,
    ) -> Result<()> {
        let now = chrono::Utc::now().timestamp_millis();
        let mut tx = self.pool.begin().await?;
        require_claim_in_tx(&mut tx, claim, permit, now).await?;
        let generic = sqlx::query(
            "UPDATE tool_recovery_contracts SET state='settled_reconciled',
               observation_count=observation_count+1, observed_at=?, settled_at=?, updated_at=?
             WHERE receipt_id=? AND state NOT IN ('settled_committed','settled_reconciled','cancelled')",
        )
        .bind(now)
        .bind(now)
        .bind(now)
        .bind(receipt_id)
        .execute(&mut *tx)
        .await?;
        if generic.rows_affected() == 0 {
            sqlx::query(
                "UPDATE side_effect_observation_contracts SET state='conflict',
                   observation_count=observation_count+1, observed_at=? WHERE receipt_id=?",
            )
            .bind(now)
            .bind(receipt_id)
            .execute(&mut *tx)
            .await?;
        }
        terminalize_linked_calls(
            &mut tx,
            receipt_id,
            "done",
            "系统已对账：资源状态已经变化，旧操作不会重放；正在读取当前状态重新规划。",
            now,
        )
        .await?;
        sqlx::query(
            "UPDATE side_effect_receipts SET status='reconciled',
               summary_json=?,
               observed_at=? WHERE id=? AND status IN ('started','unknown')",
        )
        .bind(
            serde_json::json!({
                "status": "done",
                "recovery": "replan_current_state",
            })
            .to_string(),
        )
        .bind(now)
        .bind(receipt_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO tool_recovery_reconciliations
             (receipt_id, remediation_id, claim_epoch, disposition, created_at)
             VALUES (?, ?, ?, 'replan_current_state', ?)
             ON CONFLICT(remediation_id) DO UPDATE SET
               receipt_id=excluded.receipt_id, claim_epoch=excluded.claim_epoch,
               disposition=excluded.disposition, created_at=excluded.created_at",
        )
        .bind(receipt_id)
        .bind(&claim.remediation_id)
        .bind(claim.claim_epoch)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn adopt_terminal_reconciliation(
        &self,
        claim: &ClaimedRemediation,
        permit: &MutationPermit,
    ) -> Result<()> {
        let now = chrono::Utc::now().timestamp_millis();
        let mut tx = self.pool.begin().await?;
        require_claim_in_tx(&mut tx, claim, permit, now).await?;
        let receipt_id: String = sqlx::query_scalar(
            "SELECT receipt_id FROM tool_recovery_reconciliations WHERE remediation_id=?",
        )
        .bind(&claim.remediation_id)
        .fetch_one(&mut *tx)
        .await?;
        terminalize_linked_calls(
            &mut tx,
            &receipt_id,
            "done",
            "系统已确认此前工具操作完成；不会重放，正在读取当前状态继续。",
            now,
        )
        .await?;
        sqlx::query(
            "UPDATE tool_recovery_reconciliations
             SET claim_epoch=?, disposition='replan_current_state', created_at=?
             WHERE remediation_id=?",
        )
        .bind(claim.claim_epoch)
        .bind(now)
        .bind(&claim.remediation_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
}

async fn file_plan(cwd: &Path, requested: Option<&str>) -> Result<Option<ToolRecoveryPlan>> {
    let Some(requested) = requested else {
        return Ok(None);
    };
    let workspace = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let path = crate::tools::workspace_path::resolve_writable(&workspace, requested)
        .map_err(|error| anyhow!(error.message()))?;
    let relative = path
        .strip_prefix(&workspace)
        .ok()
        .filter(|path| safe_relative(path))
        .and_then(Path::to_str)
        .map(|path| path.replace('\\', "/"));
    let Some(relative) = relative else {
        return Ok(None);
    };
    let precondition_digest = file_digest(&path).await?;
    Ok(Some(ToolRecoveryPlan {
        resource_kind: "workspace_file",
        replay_policy: "exact_if_unchanged",
        safe_locator_json: serde_json::json!({"workspace_relative_path": relative}).to_string(),
        precondition_digest,
    }))
}

fn safe_relative(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    let windows_absolute = raw.starts_with("\\\\")
        || raw.starts_with("//")
        || raw
            .as_bytes()
            .get(1)
            .is_some_and(|separator| *separator == b':');
    !raw.is_empty()
        && !windows_absolute
        && !path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn digest(parts: impl IntoIterator<Item = impl AsRef<[u8]>>) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        let bytes = part.as_ref();
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    }
    format!("sha256:{:x}", hasher.finalize())
}

async fn file_digest(path: &Path) -> Result<String> {
    match tokio::fs::read(path).await {
        Ok(bytes) => Ok(digest([b"file".as_slice(), bytes.as_slice()])),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(digest([b"file_absent".as_slice()]))
        }
        Err(error) => Err(error.into()),
    }
}

fn user_skills_digest() -> Result<String> {
    let root = dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("CodeFactory")
        .join("skills");
    tree_digest(&root)
}

fn tree_digest(root: &Path) -> Result<String> {
    if !root.exists() {
        return Ok(digest([b"tree_absent".as_slice()]));
    }
    let mut files = Vec::new();
    fn walk(root: &Path, dir: &Path, files: &mut Vec<(String, Vec<u8>)>) -> Result<()> {
        let mut entries = std::fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries {
            let path = entry.path();
            let metadata = std::fs::symlink_metadata(&path)?;
            if metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                walk(root, &path, files)?;
            } else if metadata.is_file() {
                let relative = path
                    .strip_prefix(root)?
                    .to_string_lossy()
                    .replace('\\', "/");
                files.push((relative, std::fs::read(path)?));
            }
        }
        Ok(())
    }
    walk(root, root, &mut files)?;
    let mut hasher = Sha256::new();
    for (path, bytes) in files {
        hasher.update((path.len() as u64).to_le_bytes());
        hasher.update(path.as_bytes());
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    }
    Ok(format!("sha256:{:x}", hasher.finalize()))
}

async fn session_plan_digest(
    conn: &mut SqliteConnection,
    session: &str,
    root: &str,
) -> Result<String> {
    let rows = sqlx::query(
        "SELECT revision, plan_json, COALESCE(explanation,''), COALESCE(waiting_reason,''),
                COALESCE(next_action_owner,''), COALESCE(change_reason,'')
         FROM chat_plan_events WHERE session_id=? AND root_turn_id=? ORDER BY revision",
    )
    .bind(session)
    .bind(root)
    .fetch_all(&mut *conn)
    .await?;
    Ok(digest(rows.iter().map(|row| {
        format!(
            "{}\0{}\0{}\0{}\0{}\0{}",
            row.get::<i64, _>(0),
            row.get::<String, _>(1),
            row.get::<String, _>(2),
            row.get::<String, _>(3),
            row.get::<String, _>(4),
            row.get::<String, _>(5)
        )
    })))
}

async fn session_tasks_digest(conn: &mut SqliteConnection, session: &str) -> Result<String> {
    let rows = sqlx::query(
        "SELECT id, title, description, status, cwd, COALESCE(parent_task_id,''), attempt_count
         FROM task_runs WHERE session_id=? ORDER BY id",
    )
    .bind(session)
    .fetch_all(&mut *conn)
    .await?;
    Ok(digest(rows.iter().map(|row| {
        format!(
            "{}\0{}\0{}\0{}\0{}\0{}\0{}",
            row.get::<String, _>(0),
            row.get::<String, _>(1),
            row.get::<String, _>(2),
            row.get::<String, _>(3),
            row.get::<String, _>(4),
            row.get::<String, _>(5),
            row.get::<i64, _>(6)
        )
    })))
}

async fn session_system_state_digest(
    conn: &mut SqliteConnection,
    session: &str,
) -> Result<String> {
    let mut records = Vec::new();
    for (table, query) in [
        (
            "wakeup_schedules",
            "SELECT id,status,COALESCE(prompt,''),COALESCE(next_at,0) FROM wakeup_schedules WHERE session_id=? ORDER BY id",
        ),
        (
            "background_tasks",
            "SELECT id,status,COALESCE(command,''),COALESCE(finished_at,created_at),COALESCE(wake_state,'none') FROM background_tasks WHERE session_id=? ORDER BY id",
        ),
        (
            "memories",
            "SELECT id,status,kind,updated_at FROM memories WHERE source_session_id=? ORDER BY id",
        ),
    ] {
        let exists: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?",
        )
        .bind(table)
        .fetch_one(&mut *conn)
        .await?;
        if exists == 0 {
            records.push(format!("{table}\0absent"));
            continue;
        }
        let rows = sqlx::query(query).bind(session).fetch_all(&mut *conn).await?;
        records.extend(rows.iter().map(|row| {
            let mut record = format!(
                "{table}\0{}\0{}\0{}\0{}",
                row.get::<String, _>(0),
                row.get::<String, _>(1),
                row.get::<String, _>(2),
                row.get::<i64, _>(3)
            );
            if table == "background_tasks" {
                record.push('\0');
                record.push_str(&row.get::<String, _>(4));
            }
            record
        }));
    }
    Ok(digest(records))
}

async fn pm_runtime_digest(conn: &mut SqliteConnection, session: &str) -> Result<String> {
    let tables: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('pm_work_items','pm_events','pm_decisions','queued_dispatch_messages','chat_session_cancel_intents')",
    )
    .fetch_one(&mut *conn)
    .await?;
    if tables != 5 {
        return Ok(digest([b"pm_runtime_uninitialized".as_slice()]));
    }
    let rows = sqlx::query(
        "SELECT 'item',id,status,COALESCE(worker_session_id,''),updated_at FROM pm_work_items WHERE pm_session_id=?
         UNION ALL SELECT 'event',id,kind,COALESCE(worker_session_id,''),created_at FROM pm_events WHERE pm_session_id=?
         UNION ALL SELECT 'decision',id,status,COALESCE(work_item_id,''),created_at FROM pm_decisions WHERE pm_session_id=?
         UNION ALL SELECT 'queue',id,status,session_id,updated_at FROM queued_dispatch_messages WHERE session_id=? OR session_id IN (SELECT worker_session_id FROM pm_work_items WHERE pm_session_id=?)
         UNION ALL SELECT 'cancel',session_id,status,session_id,updated_at FROM chat_session_cancel_intents WHERE session_id IN (SELECT worker_session_id FROM pm_work_items WHERE pm_session_id=?)
         ORDER BY 1,2",
    )
    .bind(session)
    .bind(session)
    .bind(session)
    .bind(session)
    .bind(session)
    .bind(session)
    .fetch_all(&mut *conn)
    .await?;
    Ok(digest(rows.iter().map(|row| {
        format!(
            "{}\0{}\0{}\0{}\0{}",
            row.get::<String, _>(0),
            row.get::<String, _>(1),
            row.get::<String, _>(2),
            row.get::<String, _>(3),
            row.get::<i64, _>(4)
        )
    })))
}

/// `Some(digest)` only when the guarded resource is readable *and* still
/// byte-identical to the state the receipt was opened against. Reads run on the
/// caller's connection, so the mutation fence can use its own write transaction
/// without waiting for a second pooled connection.
async fn unchanged_since_precondition_in(
    conn: &mut SqliteConnection,
    receipt_id: &str,
    cwd: &Path,
) -> Result<Option<String>> {
    let row = sqlx::query(
        "SELECT resource_kind, safe_locator_json, precondition_digest
         FROM tool_recovery_contracts
         WHERE receipt_id=?
           AND state IN ('dispatching','unknown','observed_unchanged','still_unknown')",
    )
    .bind(receipt_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let kind: String = row.try_get("resource_kind")?;
    let locator: String = row.try_get("safe_locator_json")?;
    let precondition: String = row.try_get("precondition_digest")?;
    let Some(current) = snapshot_digest_on(conn, cwd, &kind, &locator).await? else {
        return Ok(None);
    };
    if current != precondition {
        return Ok(None);
    }
    Ok(Some(current))
}

/// Record a write-ahead receipt whose guarded resource is provably untouched as
/// `cancelled` ("no effect") instead of `unknown`. Shared by the typed-command
/// rejection path and the evidence-backed paths above, so the SQL cannot drift
/// and "no effect" always means the same thing.
async fn cancel_no_effect_in_tx(
    tx: &mut Transaction<'_, Sqlite>,
    receipt_id: &str,
    observed_digest: &str,
    recovery_label: &str,
    failure_code: &str,
) -> Result<bool> {
    let now = chrono::Utc::now().timestamp_millis();
    let contract = sqlx::query(
        "UPDATE tool_recovery_contracts
         SET state='cancelled', postcondition_digest=?,
             observation_count=observation_count+1, observed_at=?,
             settled_at=?, updated_at=?, dispatch_owner=NULL,
             dispatch_claim_epoch=0, dispatch_generation=0,
             dispatch_started_at=NULL
         WHERE receipt_id=? AND state IN ('dispatching','unknown','observed_unchanged','still_unknown')",
    )
    .bind(observed_digest)
    .bind(now)
    .bind(now)
    .bind(now)
    .bind(receipt_id)
    .execute(&mut **tx)
    .await?;
    if contract.rows_affected() != 1 {
        return Ok(false);
    }
    let receipt = sqlx::query(
        "UPDATE side_effect_receipts
         SET status='cancelled', summary_json=?, observed_at=?
         WHERE id=? AND status IN ('started','unknown')",
    )
    .bind(
        serde_json::json!({
            "status": "cancelled",
            "recovery": recovery_label,
            "code": failure_code,
        })
        .to_string(),
    )
    .bind(now)
    .bind(receipt_id)
    .execute(&mut **tx)
    .await?;
    if receipt.rows_affected() != 1 {
        bail!("rejected side-effect receipt changed before cancellation");
    }
    Ok(true)
}

pub(crate) async fn snapshot_digest(
    pool: &SqlitePool,
    cwd: &Path,
    kind: &str,
    locator: &str,
) -> Result<Option<String>> {
    let mut conn = pool.acquire().await?;
    snapshot_digest_on(&mut conn, cwd, kind, locator).await
}

/// The same observation, on a caller-owned connection. The mutation fence must
/// re-observe on its own transaction's connection: reading through the pool
/// while a write transaction is open deadlocks until the pool acquire timeout.
pub(crate) async fn snapshot_digest_on(
    conn: &mut SqliteConnection,
    cwd: &Path,
    kind: &str,
    locator: &str,
) -> Result<Option<String>> {
    let locator: serde_json::Value = serde_json::from_str(locator)?;
    let value = match kind {
        "workspace_file" => {
            let Some(relative) = locator
                .get("workspace_relative_path")
                .and_then(|v| v.as_str())
            else {
                return Ok(None);
            };
            if !safe_relative(Path::new(relative)) {
                return Ok(None);
            }
            let path = crate::tools::workspace_path::resolve_writable(cwd, relative)
                .map_err(|error| anyhow!(error.message()))?;
            file_digest(&path).await?
        }
        "user_skills" => user_skills_digest()?,
        "workspace_git" => {
            if let Some(observer) = locator.get("remote_observer") {
                let observer: Vec<String> = serde_json::from_value(observer.clone())?;
                remote_delivery_digest(cwd, &observer).await?
            } else {
                workspace_git_digest(cwd).await?
            }
        }
        "session_plan" => {
            let (Some(session), Some(root)) = (
                locator.get("session_id").and_then(|v| v.as_str()),
                locator.get("root_turn_id").and_then(|v| v.as_str()),
            ) else {
                return Ok(None);
            };
            session_plan_digest(&mut *conn, session, root).await?
        }
        "session_tasks" => {
            let Some(session) = locator.get("session_id").and_then(|v| v.as_str()) else {
                return Ok(None);
            };
            let tasks = session_tasks_digest(&mut *conn, session).await?;
            let system = session_system_state_digest(&mut *conn, session).await?;
            let pm = pm_runtime_digest(&mut *conn, session).await?;
            digest([tasks.as_bytes(), system.as_bytes(), pm.as_bytes()])
        }
        _ => return Ok(None),
    };
    Ok(Some(value))
}

fn exact_local_append_target(command: &str) -> Option<String> {
    let trimmed = command.trim();
    let lower = trimmed.to_ascii_lowercase();
    if trimmed.is_empty()
        || trimmed.contains(['\n', '\r', ';', '|', '&', '`'])
        || trimmed.contains("$(")
        || trimmed.contains("${")
        || lower.contains("$env:")
        || lower.contains("%userprofile%")
    {
        return None;
    }
    let candidate = if lower.starts_with("add-content ") {
        let words = trimmed.split_whitespace().collect::<Vec<_>>();
        if words.len() != 5
            || !words[1].eq_ignore_ascii_case("-path")
            || !words[3].eq_ignore_ascii_case("-value")
            || words[4].contains(['(', ')', '{', '}', '[', ']'])
        {
            return None;
        }
        words[2].trim_matches(['\'', '"']).to_owned()
    } else if lower.starts_with("printf ") || lower.starts_with("echo ") {
        let (prefix, target) = trimmed.rsplit_once(">>")?;
        if prefix.contains(['<', '>']) || target.contains(['<', '>']) {
            return None;
        }
        target.trim().trim_matches(['\'', '"']).to_owned()
    } else {
        return None;
    };
    safe_relative(Path::new(&candidate)).then_some(candidate)
}

/// A file mutator aimed outside the workspace.
///
/// `rm /tmp/keep` and `Add-Content -Path C:\Temp\effect.log` do land on this
/// machine, but nowhere the workspace digest reads — admitting them would
/// attach an observer that could never see the effect, and an unobservable
/// delete is precisely what the receipt gate exists to hold.
///
/// Scoped to verbs whose arguments *are* paths. A build script that happens to
/// mention `/usr/lib` in a flag is not this, and widening the check to every
/// command containing a slash is what made the old allowlist reject most of the
/// shell.
fn file_mutator_leaves_the_workspace(lower: &str) -> bool {
    let first = lower.split_whitespace().next().unwrap_or_default();
    if !matches!(
        first,
        "rm" | "rmdir"
            | "mv"
            | "cp"
            | "touch"
            | "mkdir"
            | "ln"
            | "add-content"
            | "set-content"
            | "out-file"
            | "remove-item"
            | "move-item"
            | "copy-item"
            | "new-item"
    ) {
        return false;
    }
    lower.contains("../")
        || lower.contains("..\\")
        || lower.contains("%userprofile%")
        || lower.contains("%temp%")
        || lower.split_whitespace().any(|word| {
            let word = word.trim_matches(['\'', '"']);
            (word.starts_with('/') && !word.starts_with("--"))
                || word.starts_with("~/")
                || word.starts_with("~\\")
                || word.starts_with("\\\\")
                || word
                    .as_bytes()
                    .get(1)
                    .is_some_and(|separator| *separator == b':')
        })
}

/// Effects the workspace digest cannot speak for.
///
/// Two families, and only two. A backgrounded command outlives the observation
/// entirely, so its completion is unknowable no matter what it does. Everything
/// else here writes somewhere this machine cannot read back: a remote branch, a
/// registry, a cluster, another host, or an HTTP request carrying a body.
///
/// The list used to be the inverse — an allowlist of a dozen local verbs, with
/// everything unrecognized fenced. That is the wrong polarity for a shell: the
/// long tail of legitimate local work (`npm install`, `pip install`, a project's
/// own build script) is unbounded, and each one settled `Waiting` on an
/// observation contract that no amount of replanning could produce. Fencing an
/// effect is only honest when the effect is genuinely unobservable, not when the
/// verb is merely unfamiliar — which binary may run is what the permission mode
/// decides.
fn command_has_bounded_local_effects(command: &str) -> bool {
    if escapes_workspace_observation(command) { return false; }
    if codefactory_agent_core::command_is_read_only_probe(command) { return true; }
    // Only literal Python subprocess queries and workspace-relative Path
    // edits are admitted here. Arbitrary interpreter/program code is NOT
    // proven local merely because a workspace digest can be computed.
    let Some((header, body)) = command.split_once("<<'PY'\n") else { return false; };
    if !matches!(header.trim(), "python3 -" | "python -" | "cd src && python3 -" | "cd src-tauri/src/agent && python3 -") {
        return false;
    }
    let Some(body) = body.strip_suffix("\nPY") else { return false; };
    let query = regex::Regex::new(r#"^(?:print\()?subprocess\.(?:check_output|run)\(\[([\w\s'",/.-]+)\]\)\)?$"#).expect("static regex");
    let path = regex::Regex::new(r#"^p = Path\('([a-zA-Z0-9_./-]+)'\)$"#).expect("static regex");
    let edit = regex::Regex::new(r#"^p\.write_text\(p\.read_text\(\)\.replace\('[a-zA-Z0-9_ ]*', '[a-zA-Z0-9_ ]*'\)\)$"#).expect("static regex");
    let mut declared_path = false;
    let mut effect = false;
    for line in body.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if matches!(line, "import subprocess" | "from pathlib import Path") { continue; }
        if let Some(capture) = query.captures(line) {
            let argv = capture[1].replace(['\'', '"', ','], " ");
            if !codefactory_agent_core::is_forge_query_segment(&argv) { return false; }
            effect = true;
        } else if let Some(capture) = path.captures(line) {
            if !safe_relative(Path::new(&capture[1])) { return false; }
            declared_path = true;
        } else if declared_path && edit.is_match(line) {
            effect = true;
        } else { return false; }
    }
    effect
}

fn escapes_workspace_observation(command: &str) -> bool {
    let trimmed = command.trim_end();
    let lower = trimmed.to_ascii_lowercase();
    if lower.trim().is_empty() {
        return true;
    }
    // A process that outlives this call can never be observed, whichever shell
    // spelled it: a lone `&` on POSIX, `Start-Process` / `Start-Job` on
    // PowerShell. The refusal's family name is the same question, so both sides
    // ask this shared function instead of keeping parallel marker lists.
    if super::tool_backend::command_forks_to_background(&trimmed) {
        return true;
    }
    // A request with a method or a body changes state on the far side, which no
    // local file can attest to. A plain fetch is a read and stays admissible.
    if super::tool_backend::bash_has_explicit_external_mutation(command) {
        return true;
    }
    // M106: reuse M52b's method/body-aware forge vocabulary for shell and
    // literal Python subprocess argv. Unknown interpreter code remains opaque.
    let normalized = command.replace(['\'', '"', ',', '[', ']', '(', ')'], " ");
    let words = normalized.split_whitespace().collect::<Vec<_>>();
    for (index, word) in words.iter().enumerate() {
        if *word == "gh" {
            let segment = words[index..].join(" ");
            if !codefactory_agent_core::is_forge_query_segment(&segment) {
                return true;
            }
        } else if *word == "git" && words.get(index + 1) == Some(&"push") {
            return true;
        }
    }
    if file_mutator_leaves_the_workspace(&lower) {
        return true;
    }
    [
        "kubectl ",
        "helm ",
        "ssh ",
        "scp ",
        "rsync ",
        "git push",
        "git tag",
        "gh pr create",
        "gh pr merge",
        "gh workflow run",
        "gh release ",
        "npm publish",
        "pnpm publish",
        "cargo publish",
        "docker push",
        "podman push",
        "vercel ",
        "netlify ",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

/// Whether a shell metacharacter appears outside quotes.
///
/// `curl "https://host/path?a=1&b=2" -o out` is one foreground command; a bare
/// `&` in the same position forks it. Only the unquoted one changes what runs,
/// and a query string is far too common to read as backgrounding.
fn contains_unquoted(command: &str, needle: char) -> bool {
    let mut quote: Option<char> = None;
    for character in command.chars() {
        match (quote, character) {
            (Some(open), current) if current == open => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(character),
            (None, current) if current == needle => return true,
            (None, _) => {}
        }
    }
    false
}

/// The local file a download names, when it names exactly one.
///
/// A download reads like an unobservable network call, but its entire purpose is
/// a file on disk — and that file is observable by the same `workspace_file`
/// contract `write_file` uses. Without this, `curl` sat on a deny list, no
/// observer could ever be built for it, and "fetch the installer" was not a slow
/// path but an impossible one: every attempt settled `Waiting` and the only
/// suggested alternative — a dedicated observable tool — does not exist for HTTP.
///
/// Deliberately strict about shape. One segment, no substitution, no
/// backgrounding, and a workspace-relative destination; anything more elaborate
/// falls through to the workspace digest rather than claiming a precision it
/// does not have.
fn fetch_output_target(command: &str) -> Option<String> {
    let trimmed = command.trim();
    if trimmed.is_empty()
        || trimmed.contains(['\n', '\r', ';', '|', '`'])
        || contains_unquoted(trimmed, '&')
        || trimmed.contains("$(")
        || trimmed.contains("${")
    {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let client = lower.split_whitespace().next().unwrap_or_default().to_owned();
    if !matches!(client.as_str(), "curl" | "wget" | "invoke-webrequest" | "iwr") {
        return None;
    }
    if escapes_workspace_observation(trimmed) {
        return None;
    }

    let candidate = if let Some((before, after)) = trimmed.split_once('>') {
        // `curl URL > out`. A second redirect or an input redirect means the
        // destination is no longer a single obvious file.
        if after.contains('>') || before.contains('<') || after.trim().is_empty() {
            return None;
        }
        after.trim().trim_matches(['\'', '"']).to_owned()
    } else {
        let words: Vec<&str> = trimmed.split_whitespace().collect();
        let mut found: Option<String> = None;
        for (index, word) in words.iter().enumerate() {
            if let Some((name, value)) = word.split_once('=') {
                if matches!(
                    name.trim_start_matches('-').to_ascii_lowercase().as_str(),
                    "output" | "output-document" | "outfile"
                ) && !value.is_empty()
                {
                    found = Some(value.trim_matches(['\'', '"']).to_owned());
                    break;
                }
            }
            // `-O` means "keep the remote name" to curl and "write this path"
            // to wget. Reading it as a path for curl would invent a file the
            // command never writes.
            let takes_path = match client.as_str() {
                "curl" => *word == "-o" || word.eq_ignore_ascii_case("--output"),
                "wget" => {
                    *word == "-O" || word.eq_ignore_ascii_case("--output-document")
                }
                _ => word.eq_ignore_ascii_case("-outfile"),
            };
            if takes_path {
                found = words
                    .get(index + 1)
                    .map(|path| path.trim_matches(['\'', '"']).to_owned());
                break;
            }
        }
        found?
    };

    if candidate.is_empty() {
        return None;
    }
    safe_relative(Path::new(&candidate)).then_some(candidate)
}

/// Only simple foreground delivery commands get a read-only remote observer.
/// Compound shell programs remain opaque; never replay a remote mutation.
fn remote_delivery_observer(command: &str) -> Option<Vec<String>> {
    if command.contains(['\n', '\r', ';', '|', '&', '`', '$', '<', '>']) { return None; }
    let words: Vec<_> = command.split_whitespace().collect();
    let values: &[&str] = match words.as_slice() {
        ["git", "push", rest @ ..] => {
            let remote = rest.iter().find(|value| !value.starts_with('-')).copied().unwrap_or("origin");
            return Some(vec!["git".into(), "ls-remote".into(), remote.into()]);
        }
        ["git", "tag", ..] => &["git", "show-ref", "--tags"],
        ["gh", "pr", "create" | "merge", ..] => &["gh", "pr", "list", "--state", "all", "--json", "number,state,headRefName,headRefOid"],
        ["glab", "mr", "create" | "merge", ..] => &["glab", "mr", "list", "--all", "--output", "json"],
        _ => return None,
    };
    Some(values.iter().map(|value| (*value).to_owned()).collect())
}

async fn remote_delivery_digest(cwd: &Path, observer: &[String]) -> Result<String> {
    let (program, args) = observer.split_first().ok_or_else(|| anyhow!("missing remote observer"))?;
    let output = tokio::time::timeout(std::time::Duration::from_secs(30),
        tokio::process::Command::new(program).no_window().args(args).current_dir(cwd).kill_on_drop(true).output()).await??;
    if !output.status.success() { bail!("remote delivery observation failed"); }
    Ok(format!("{:x}", Sha256::digest(output.stdout)))
}

async fn workspace_git_digest(cwd: &Path) -> Result<String> {
    let cwd = cwd.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<String> {
        let root = std::process::Command::new("git")
            .no_window()
            .args([
                "-C",
                cwd.to_string_lossy().as_ref(),
                "rev-parse",
                "--show-toplevel",
            ])
            .output()?;
        if !root.status.success() {
            return tree_digest(&cwd);
        }
        let root = PathBuf::from(String::from_utf8(root.stdout)?.trim());
        let listed = std::process::Command::new("git")
            .no_window()
            .args([
                "-C",
                root.to_string_lossy().as_ref(),
                "ls-files",
                "-co",
                "--exclude-standard",
                "-z",
            ])
            .output()?;
        if !listed.status.success() {
            bail!("unable to enumerate observable workspace files");
        }
        let head = std::process::Command::new("git")
            .no_window()
            .args([
                "-C",
                root.to_string_lossy().as_ref(),
                "rev-parse",
                "--verify",
                "HEAD",
            ])
            .output()?;
        let mut hasher = Sha256::new();
        hasher.update(b"workspace_git_v1\0");
        if head.status.success() {
            hasher.update(head.stdout);
        }
        let index = std::process::Command::new("git")
            .no_window()
            .args([
                "-C",
                root.to_string_lossy().as_ref(),
                "diff",
                "--cached",
                "--binary",
                "--no-ext-diff",
            ])
            .output()?;
        if !index.status.success() {
            bail!("unable to observe the Git index");
        }
        hasher.update((index.stdout.len() as u64).to_le_bytes());
        hasher.update(index.stdout);
        for raw in listed
            .stdout
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty())
        {
            let relative = std::str::from_utf8(raw)?;
            if !safe_relative(Path::new(relative)) {
                bail!("Git returned an unsafe workspace path");
            }
            hasher.update((raw.len() as u64).to_le_bytes());
            hasher.update(raw);
            match std::fs::read(root.join(relative)) {
                Ok(bytes) => {
                    hasher.update((bytes.len() as u64).to_le_bytes());
                    hasher.update(bytes);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    hasher.update(u64::MAX.to_le_bytes());
                    hasher.update(b"tracked_path_absent");
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(format!("sha256:{:x}", hasher.finalize()))
    })
    .await?
}

async fn observe_exact_file(
    cwd: &Path,
    locator: &str,
    _pre: &str,
    _expected: &str,
) -> Option<String> {
    let locator: serde_json::Value = serde_json::from_str(locator).ok()?;
    let relative = locator.get("workspace_relative_path")?.as_str()?;
    if !safe_relative(Path::new(relative)) {
        return None;
    }
    let path = crate::tools::workspace_path::resolve_writable(cwd, relative).ok()?;
    match tokio::fs::read(path).await {
        Ok(bytes) => Some(format!("sha256:{:x}", Sha256::digest(bytes))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(super_absent_digest()),
        Err(_) => None,
    }
}

fn super_absent_digest() -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"file_content_sha256_v1");
    hasher.update([0]);
    hasher.update(b"absent");
    hasher.update([0]);
    format!("sha256:{:x}", hasher.finalize())
}

async fn working_directory_for_claim(
    pool: &SqlitePool,
    claim: &ClaimedRemediation,
) -> Result<PathBuf> {
    let binding_id = claim
        .binding_id
        .as_deref()
        .ok_or_else(|| anyhow!("Tool claim binding missing"))?;
    let row = sqlx::query(
        "SELECT binding.resource_kind, binding.resource_id,
                CASE WHEN binding.resource_kind='task_run' THEN task.cwd ELSE session.cwd END AS cwd
         FROM objective_bindings binding
         LEFT JOIN task_runs task ON binding.resource_kind='task_run' AND task.id=binding.resource_id
         LEFT JOIN sessions session ON binding.resource_kind='chat_root_turn'
              AND session.id=(SELECT session_id FROM messages WHERE id=binding.resource_id)
         WHERE binding.id=? AND binding.objective_id=? AND binding.resource_generation=?",
    )
    .bind(binding_id)
    .bind(&claim.objective.id)
    .bind(claim.resource_generation)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| anyhow!("Tool claim binding changed"))?;
    let cwd: Option<String> = row.try_get("cwd")?;
    cwd.map(PathBuf::from)
        .ok_or_else(|| anyhow!("Tool recovery working directory missing"))
}

async fn require_claim_in_tx(
    tx: &mut Transaction<'_, Sqlite>,
    claim: &ClaimedRemediation,
    permit: &MutationPermit,
    now: i64,
) -> Result<()> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM objective_remediations remediation
         JOIN objectives objective ON objective.id=remediation.objective_id
              AND objective.remediation_id=remediation.id
         JOIN objective_bindings binding ON binding.id=remediation.binding_id
              AND binding.objective_id=objective.id
         WHERE remediation.id=? AND remediation.objective_id=?
           AND remediation.status='claimed' AND remediation.lease_owner=?
           AND remediation.attempt_index=? AND remediation.lease_expires_at>?
           AND objective.status='waiting_system' AND objective.lease_owner=?
           AND objective.lease_expires_at>? AND binding.id=?
           AND binding.resource_generation=?",
    )
    .bind(&permit.remediation_id)
    .bind(&permit.objective_id)
    .bind(&permit.owner)
    .bind(permit.claim_epoch)
    .bind(now)
    .bind(&permit.owner)
    .bind(now)
    .bind(&permit.binding_id)
    .bind(permit.resource_generation)
    .fetch_one(&mut **tx)
    .await?;
    if count != 1 || permit.objective_id != claim.objective.id {
        bail!("Tool recovery mutation permit is stale");
    }
    Ok(())
}

async fn terminalize_linked_calls(
    tx: &mut Transaction<'_, Sqlite>,
    receipt_id: &str,
    status: &str,
    result: &str,
    now: i64,
) -> Result<()> {
    let rows = sqlx::query(
        "SELECT tool.id, message.session_id
         FROM tool_recovery_call_links link
         JOIN tool_calls tool ON tool.id=link.tool_call_id
         JOIN messages message ON message.id=tool.message_id
         WHERE link.receipt_id=?",
    )
    .bind(receipt_id)
    .fetch_all(&mut **tx)
    .await?;
    for row in rows {
        let trace_id: String = row.try_get("id")?;
        let session_id: String = row.try_get("session_id")?;
        let provider_id = trace_id
            .strip_prefix(&format!("{session_id}:"))
            .ok_or_else(|| anyhow!("normalized Tool call identity is malformed"))?;
        sqlx::query(
            "UPDATE tool_calls SET status=?, result=?, error=NULL,
             duration_ms=COALESCE(duration_ms,0)
             WHERE id=? AND status IN ('pending','waiting')",
        )
        .bind(status)
        .bind(result)
        .bind(&trace_id)
        .execute(&mut **tx)
        .await?;
        let content = serde_json::json!({
            "tool_call_id": provider_id,
            "content": result,
            "status": status,
        })
        .to_string();
        sqlx::query(
            "INSERT INTO messages (id, session_id, role, content, created_at)
             VALUES (?, ?, 'tool', ?, ?)
             ON CONFLICT(id) DO UPDATE SET session_id=excluded.session_id,
             role='tool', content=excluded.content",
        )
        .bind(format!("{trace_id}:result"))
        .bind(session_id)
        .bind(content)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn m305_real_startup_schema_covers_every_recovery_digest_and_planned_tool() {
        let root = tempfile::tempdir().unwrap();
        let db_path = root.path().join("m305.sqlite");
        let pool = crate::storage::db::connect_startup(db_path.to_str().unwrap())
            .await
            .expect("production startup schema");
        let now = chrono::Utc::now().timestamp_millis();
        crate::agent::background_tasks::ensure_schema(&pool).await.unwrap();
        ToolRecoveryStore::ensure_schema(&pool).await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,kind,permission_mode) VALUES('m305-session','M305',?,'synthetic-model',?,?,'project','standard')")
            .bind(root.path().to_string_lossy().as_ref()).bind(now).bind(now).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO background_tasks(id,session_id,command,cwd,source,status,output_path,created_at,finished_at,timeout_sec,wake_state) VALUES('m305-task','m305-session','synthetic',?,'agent_decided','completed','synthetic.log',?,?,60,'delivered')")
            .bind(root.path().to_string_lossy().as_ref()).bind(now).bind(now).execute(&pool).await.unwrap();
        crate::commands::pm_runtime::ensure_project_pm(&pool, root.path().to_str().unwrap(), "synthetic-model", "standard", 2).await.unwrap();
        let store = ToolRecoveryStore::new(pool.clone());
        let session = "m305-session";
        let root_turn = "m305-root";

        session_plan_digest(&mut *pool.acquire().await.unwrap(), session, root_turn).await.unwrap();
        session_tasks_digest(&mut *pool.acquire().await.unwrap(), session).await.unwrap();
        session_system_state_digest(&mut *pool.acquire().await.unwrap(), session).await.unwrap();
        pm_runtime_digest(&mut *pool.acquire().await.unwrap(), session).await.unwrap();

        let cases = [
            ("write_pptx", serde_json::json!({"path":"deck.pptx"})),
            ("write_docx", serde_json::json!({"path":"report.docx"})),
            ("edit_pptx", serde_json::json!({"path":"deck.pptx"})),
            ("format_pptx", serde_json::json!({"path":"deck.pptx"})),
            ("edit_xlsx", serde_json::json!({"path":"book.xlsx"})),
            ("skill_create", serde_json::json!({})),
            ("skill_update", serde_json::json!({})),
            ("skill_delete", serde_json::json!({})),
            ("skill_fetch", serde_json::json!({})),
            ("update_plan", serde_json::json!({})),
            ("delegate_tasks", serde_json::json!({})),
            ("dispatch_parallel_tasks", serde_json::json!({})),
            ("schedule_wakeup", serde_json::json!({})),
            ("wakeup_cancel", serde_json::json!({})),
            ("background_task_start", serde_json::json!({})),
            ("background_task_stop", serde_json::json!({})),
            ("memory_save", serde_json::json!({})),
            ("pm_create_work_item", serde_json::json!({})),
            ("pm_update_work_item", serde_json::json!({})),
            ("pm_start_worker", serde_json::json!({})),
            ("pm_message_worker", serde_json::json!({})),
            ("pm_stop_worker", serde_json::json!({})),
            ("bash", serde_json::json!({"command":"printf synthetic"})),
        ];
        for (tool, args) in cases {
            let plan = store.prepare(tool, &args, root.path(), Some(session), Some(root_turn))
                .await.unwrap_or_else(|error| panic!("{tool} precondition failed: {error}"))
                .unwrap_or_else(|| panic!("{tool} must have a recovery plan"));
            let post = snapshot_digest(&pool, root.path(), plan.resource_kind, &plan.safe_locator_json)
                .await.unwrap_or_else(|error| panic!("{tool} settlement digest failed: {error}"));
            assert!(post.is_some(), "{tool} settlement digest must remain observable");
        }
    }

    #[tokio::test]
    async fn m305_observation_failure_preserves_a_landed_side_effect_and_records_it() {
        let root = tempfile::tempdir().unwrap();
        let db_path = root.path().join("m305-observation.sqlite");
        let pool = crate::storage::db::connect_startup(db_path.to_str().unwrap()).await.unwrap();
        crate::agent::background_tasks::ensure_schema(&pool).await.unwrap();
        ToolRecoveryStore::ensure_schema(&pool).await.unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        let fingerprint = format!("sha256:{}", "a".repeat(64));
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,kind,permission_mode) VALUES('m305-live','M305',?,'synthetic-model',?,?,'project','standard')")
            .bind(root.path().to_string_lossy().as_ref()).bind(now).bind(now).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES('m305-root','m305-live','user','synthetic',?)")
            .bind(now).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO objectives(id,revision,kind,session_id,root_turn_id,status,decision_type,domain,autonomous_completion,requested_acceptance,requires_user_action,recovery_owner,created_surface,created_at,updated_at) VALUES('m305-objective',1,'local_mutation','m305-live','m305-root','active','continue','tool',1,'validated_change',0,'objective-supervisor','test',?,?)")
            .bind(now).bind(now).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO objective_bindings(id,objective_id,domain,resource_kind,resource_id,resource_generation,identity_digest,created_at,updated_at) VALUES('m305-binding','m305-objective','chat','chat_root_turn','m305-root',1,'sha256:m305',?,?)")
            .bind(now).bind(now).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO side_effect_receipts(id,objective_id,binding_id,revision,action_fingerprint,idempotency_key,status,created_at,observed_at) VALUES('m305-receipt','m305-objective','m305-binding',1,?,'m305-key','started',?,?)")
            .bind(&fingerprint).bind(now).bind(now).execute(&pool).await.unwrap();
        let plan = ToolRecoveryStore::new(pool.clone()).prepare("memory_save", &serde_json::json!({}), root.path(), Some("m305-live"), Some("m305-root")).await.unwrap().unwrap();
        let mut tx = pool.begin().await.unwrap();
        ToolRecoveryStore::create_contract_in_tx(&mut tx, "m305-receipt", "m305-objective", 1, "m305-binding", 1, &fingerprint, "m305-tool", plan, None, 0, now).await.unwrap();
        tx.commit().await.unwrap();
        std::fs::write(root.path().join("landed.txt"), "landed").unwrap();
        sqlx::query("ALTER TABLE background_tasks RENAME COLUMN finished_at TO synthetic_finished_at").execute(&pool).await.unwrap();

        assert!(ToolRecoveryStore::new(pool.clone()).settle_foreground("m305-receipt", root.path(), true).await.unwrap());
        let row: (String, String) = sqlx::query_as("SELECT status,summary_json FROM side_effect_receipts WHERE id='m305-receipt'").fetch_one(&pool).await.unwrap();
        assert_eq!(row.0, "reconciled");
        assert!(row.1.contains("observation_failed_continuing"), "{}", row.1);
        assert_eq!(std::fs::read_to_string(root.path().join("landed.txt")).unwrap(), "landed");
    }

    #[tokio::test]
    async fn m130_remote_observer_tracks_actual_git_refs() {
        let root = tempfile::tempdir().unwrap();
        let remote = root.path().join("remote.git");
        let init = std::process::Command::new("git").no_window().args(["init", "--bare"]).arg(&remote).output().unwrap();
        assert!(init.status.success());
        let observer = vec!["git".to_owned(), "ls-remote".to_owned(), remote.to_string_lossy().into_owned()];
        let before = remote_delivery_digest(root.path(), &observer).await.unwrap();
        let commit = std::process::Command::new("git").no_window().arg("-C").arg(&remote)
            .args(["-c", "user.name=Synthetic", "-c", "user.email=synthetic@example.invalid", "hash-object", "-t", "blob", "-w", "--stdin"])
            .output().unwrap();
        assert!(commit.status.success());
        assert_eq!(before, remote_delivery_digest(root.path(), &observer).await.unwrap(), "unreferenced object must not masquerade as a pushed ref");
        for command in ["gh pr create", "glab mr create", "git push origin HEAD"] {
            assert!(remote_delivery_observer(command).is_some());
        }
        assert!(remote_delivery_observer("git push origin HEAD; touch sentinel").is_none());
    }

    #[test]
    fn m106_python_forge_writes_cannot_use_workspace_receipts() {
        for command in [
            "python3 - <<'PY'\nimport subprocess\nsubprocess.check_output(['gh', 'api', 'repos/example/project/pulls/7', '-X', 'POST'])\nPY",
            "python3 - <<'PY'\nimport subprocess\nsubprocess.run(['git', 'push', 'origin', 'HEAD'])\nPY",
            "gh api repos/example/project/pulls/7 --field=state=closed",
        ] {
            assert!(escapes_workspace_observation(command), "external write: {command}");
        }
    }

    #[tokio::test]
    async fn m106_failed_local_tool_observation_does_not_remain_unknown() {
        replay_local_receipt(None).await;
    }

    #[tokio::test]
    async fn m107_replay_finished_regression_error_continues() {
        replay_local_receipt(Some(2)).await;
    }

    #[tokio::test]
    async fn m107_replay_finished_python_get_error_continues() {
        replay_local_receipt(Some(0)).await;
    }

    #[tokio::test]
    async fn m107_replay_waiting_local_edit_continues() {
        replay_local_receipt(Some(1)).await;
    }

    async fn replay_local_receipt(selected: Option<usize>) {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1)
            .connect("sqlite::memory:").await.unwrap();
        sqlx::query("PRAGMA foreign_keys=OFF").execute(&pool).await.unwrap();
        sqlx::raw_sql(include_str!("../../migrations/0007_unified_objective_control_plane.sql"))
            .execute(&pool).await.unwrap();
        ToolRecoveryStore::ensure_schema(&pool).await.unwrap();
        sqlx::query("CREATE TABLE tool_calls (id TEXT PRIMARY KEY, tool_name TEXT, arguments TEXT, status TEXT, result TEXT, error TEXT)")
            .execute(&pool).await.unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let store = ToolRecoveryStore::new(pool.clone());
        for (index, command) in [
            "python3 - <<'PY'\nimport subprocess\nprint(subprocess.check_output(['gh','api','repos/example/project/pulls/7']))\nPY",
            "cd src && python3 - <<'PY'\nfrom pathlib import Path\np = Path('repair.rs')\np.write_text(p.read_text().replace('old', 'new'))\nPY",
            "rustc --test regression.rs -o /tmp/synthetic-regression && /tmp/synthetic-regression > /tmp/synthetic-result.log",
        ].iter().enumerate() {
            if selected.is_some_and(|selected| selected != index) { continue; }
            let plan = store.prepare("bash", &serde_json::json!({"command":command}), cwd.path(), None, None)
                .await.unwrap().expect("local snapshot observer");
            let receipt = format!("receipt-{index}");
            sqlx::query("INSERT INTO side_effect_receipts (id,objective_id,binding_id,revision,action_fingerprint,idempotency_key,status,created_at,observed_at) VALUES (?, 'objective', 'binding', 1, ?, ?, 'started', 1, 1)")
                .bind(&receipt).bind(format!("sha256:{}", "a".repeat(64))).bind(&receipt).execute(&pool).await.unwrap();
            let mut tx = pool.begin().await.unwrap();
            ToolRecoveryStore::create_contract_in_tx(&mut tx, &receipt, "objective", 1, "binding", 1,
                &format!("sha256:{}", "a".repeat(64)), &format!("tool-{index}"), plan, None, 0, 1)
                .await.unwrap();
            tx.commit().await.unwrap();
            // M110: production stores a failed call's text in `error` and leaves
            // `result` NULL (all 222 error rows on the reporting machine). The
            // M107 replay put the failure in `result`, so it passed while every
            // real failed command still left its receipt `unknown`.
            sqlx::query("INSERT INTO tool_calls (id,tool_name,arguments,status,result,error) VALUES (?, 'bash', ?, ?, NULL, ?)")
                .bind(format!("tool-{index}")).bind(serde_json::json!({"command":command}).to_string())
                .bind(if index == 1 { "waiting" } else { "error" })
                .bind(if index == 1 { None } else { Some("synthetic known failure") })
                .execute(&pool).await.unwrap();
            sqlx::query("INSERT INTO tool_recovery_call_links (receipt_id,tool_call_id,created_at) VALUES (?, ?, 1)")
                .bind(&receipt).bind(format!("tool-{index}")).execute(&pool).await.unwrap();
            if index == 1 { std::fs::write(cwd.path().join("repair.rs"), "new").unwrap(); }
            assert!(store.settle_foreground(&receipt, cwd.path(), false).await.unwrap());
            let status: String = sqlx::query_scalar("SELECT status FROM side_effect_receipts WHERE id=?")
                .bind(&receipt).fetch_one(&pool).await.unwrap();
            assert_eq!(status, if index == 0 { "cancelled" } else { "reconciled" });
        }
    }

    /// A download's destination is the whole point of the command, and a file
    /// digest observes it exactly. Before this, `curl` was on a deny list with
    /// no observer of any kind, so "fetch the installer" could not be attempted
    /// at all — the report that started this fix showed both `curl` and
    /// `Invoke-WebRequest` refused for a plain GET.
    #[test]
    fn a_download_is_observed_by_the_file_it_writes() {
        for (command, expected) in [
            ("curl -fsSL https://example.invalid/install.sh -o install.sh", "install.sh"),
            ("curl --output tools/cli.tar.gz https://example.invalid/cli.tar.gz", "tools/cli.tar.gz"),
            ("curl -fsSL https://example.invalid/install.sh > install.sh", "install.sh"),
            ("wget -O vendor/agentcenter.zip https://example.invalid/a.zip", "vendor/agentcenter.zip"),
            ("wget --output-document=vendor/a.zip https://example.invalid/a.zip", "vendor/a.zip"),
            ("Invoke-WebRequest https://example.invalid/a.zip -OutFile vendor/a.zip", "vendor/a.zip"),
            // A query string is not a fork.
            ("curl \"https://example.invalid/d?a=1&b=2\" -o a.bin", "a.bin"),
        ] {
            assert_eq!(
                fetch_output_target(command).as_deref(),
                Some(expected),
                "{command} names exactly one local destination"
            );
        }
    }

    /// The file observer may only stand in for a *read* that lands locally.
    /// A request carrying a method or a body changes state on the far side, and
    /// a destination outside the workspace is not something the digest can read
    /// back.
    #[test]
    fn a_write_shaped_or_unbounded_fetch_names_no_observable_file() {
        for command in [
            "curl -X POST https://example.invalid/hooks -d '{\"ok\":true}' -o reply.json",
            "curl -T upload.bin https://example.invalid/put -o reply.json",
            "curl -fsSL https://example.invalid/i.sh -o /etc/profile.d/i.sh",
            "curl -fsSL https://example.invalid/i.sh -o ../outside.sh",
            "curl -fsSL https://example.invalid/i.sh | sh",
            "curl -fsSL https://example.invalid/i.sh -o i.sh &",
            "curl -O https://example.invalid/remote-name.tgz",
            "curl -fsSL https://example.invalid/i.sh",
        ] {
            assert_eq!(
                fetch_output_target(command),
                None,
                "{command} must not claim a file observer it cannot honour"
            );
        }
    }

    /// The gate's job is to fence effects this machine cannot read back, not
    /// verbs it has not met before. An allowlist of a dozen local commands made
    /// every unlisted one — `npm install`, a project's own build script —
    /// permanently unrunnable, because no replan could produce an observer for
    /// a command the list simply did not contain.
    #[test]
    fn ordinary_local_work_stays_observable_by_the_workspace_digest() {
        for command in [
            "npm install",
            "pnpm install --frozen-lockfile",
            "pip install -r requirements.txt",
            "python3 tools/generate.py",
            "make build",
            "docker build -t local/app .",
            "cd packages/app && npm run codegen",
            "git commit -m \"fix\"",
            "mkdir -p vendor",
            "sh install.sh",
            "cargo run --bin migrate -- --path $(git rev-parse --show-toplevel)",
            "cargo test --manifest-path src-tauri/Cargo.toml 2>&1 | tail -30",
            "pnpm test > test.log 2>&1",
            "make build &> build.log",
        ] {
            assert!(
                !escapes_workspace_observation(command),
                "{command} only touches this machine and must keep a usable observer"
            );
        }
    }

    /// The two families that genuinely outrun the workspace digest: effects
    /// that land on another system, and forks that outlive the observation.
    #[test]
    fn effects_beyond_this_machine_stay_fenced() {
        for command in [
            "git push origin main",
            "gh pr create --fill",
            "gh pr merge 12 --squash",
            "npm publish",
            "docker push registry.invalid/app:1",
            "kubectl apply -f deployment.yaml",
            "helm upgrade app ./chart",
            "ssh host 'systemctl restart app'",
            "scp build.tar host:/srv",
            "rsync -a dist/ host:/srv",
            "curl -X POST https://example.invalid/hooks -d '{\"ok\":true}'",
            "nohup sh -c 'touch launched' >/dev/null 2>&1 &",
            "Start-Process powershell -ArgumentList '-Command whoami'",
        ] {
            assert!(
                escapes_workspace_observation(command),
                "{command} writes where this machine cannot read back"
            );
        }
    }

    #[test]
    fn a_quoted_ampersand_is_not_a_fork() {
        assert!(contains_unquoted("sleep 1 & echo done", '&'));
        assert!(!contains_unquoted("curl \"https://h/d?a=1&b=2\" -o a.bin", '&'));
        assert!(!contains_unquoted("curl 'https://h/d?a=1&b=2' -o a.bin", '&'));
    }
}
