// SPDX-License-Identifier: Apache-2.0
//! 阶段 2 P0/R2：`running` 但没有活着的回合执行者的 thin 会话必须被续跑。
//!
//! v1.91.1 现场（会话 6f5e87a2）：应用因安装重启时该会话停在 `running`，
//! 重启后既没有执行者也没有任何恢复动作——阶段 1 R3 的读现场恢复只覆盖「用户
//! 再发一条消息」，阶段 2 R4 的心跳只扫 `waiting_wake`，于是行永久停在
//! `running`。这里补上两处扫描（启动 + 心跳）并用同一份续跑实现收口。
//!
//! 启动只接管已捕获的中断。心跳扫描要求超过宽限期且原进程已退出。
//! 已有状态只接受 running 或已清除真实模型等待的中断。首轮尚未写状态时，必须能核对唯一回合、
//! 用户消息和对应的执行记录。扫描本身不创建或覆盖会话状态。

use sqlx::SqlitePool;
use tauri::Manager;

pub(crate) use super::tool_backend::{restart_file_proofs, RestartFiles};
#[cfg(test)]
pub(crate) use super::tool_backend::restart_files_current;

/// 心跳判定「执行者已死」的宽限期：`running` 超过这么久还没有活执行者就续跑。
pub(crate) const RUNNING_WITHOUT_EXECUTOR_GRACE_MS: i64 = 10 * 60 * 1_000;

async fn ensure_interruptions(db: &SqlitePool) -> sqlx::Result<()> {
    sqlx::query("CREATE TABLE IF NOT EXISTS thin_restart_interruptions(root_turn_id TEXT PRIMARY KEY, session_id TEXT NOT NULL, process_instance TEXT NOT NULL)")
        .execute(db).await?;
    Ok(())
}

/// M189：在启动清理旧 transport 之前冻结真实中断身份。
/// 只采集旧进程仍 active 的回合，不能把 completed 控制记录反推为中断。
pub(crate) async fn capture_restart_interruptions(db: &SqlitePool) -> sqlx::Result<()> {
    ensure_interruptions(db).await?;
    // No inference from an old claim or the absence of model logs. Only a
    // committed, unconsumed preparation belonging to a dead active run can move.
    sqlx::query("CREATE TABLE IF NOT EXISTS thin_restart_preparations (
        claim_key TEXT PRIMARY KEY, run_instance_id TEXT NOT NULL UNIQUE,
        phase TEXT NOT NULL CHECK (phase IN ('preparing','interrupted','started','uncertain')),
        transfers INTEGER NOT NULL DEFAULT 0 CHECK (transfers IN (0,1)))")
        .execute(db).await?;
    let previous = sqlx::query_as::<_, (String, String, String)>(
        "SELECT turn.root_turn_id,turn.session_id,control.created_process_instance
         FROM chat_turn_state turn JOIN chat_run_controls control ON control.root_turn_id=turn.root_turn_id
         JOIN sessions session ON session.id=turn.session_id
         WHERE control.created_process_instance<>? AND turn.completed_at IS NULL
           AND ((control.status='active' AND turn.terminal_reason IS NULL)
             OR (control.status IN ('active','completed') AND session.delivery_mode='thin'
                 AND turn.status='waiting' AND turn.terminal_revision IS NULL
                 AND turn.terminal_reason IN ('permission_channel_closed','permission_timed_out')))
           AND NOT EXISTS (SELECT 1 FROM chat_run_controls live
             WHERE live.root_turn_id=turn.root_turn_id AND live.created_process_instance=?
               AND live.status IN ('active','cancel_requested'))",
    ).bind(crate::agent::objective::current_process_instance())
        .bind(crate::agent::objective::current_process_instance()).fetch_all(db).await?;
    for (root, session, owner) in previous {
        if !process_instance_exited(&owner) { continue; }
        let now = chrono::Utc::now().timestamp_millis();
        let mut tx = crate::storage::db::begin_write(db).await?;
        sqlx::query("INSERT OR IGNORE INTO thin_restart_interruptions(root_turn_id,session_id,process_instance) VALUES (?,?,?)")
            .bind(&root).bind(&session).bind(&owner).execute(&mut *tx).await?;
        sqlx::query("UPDATE thin_restart_preparations
            SET phase=CASE WHEN phase='preparing' THEN 'interrupted' ELSE 'uncertain' END
            WHERE phase IN ('preparing','started') AND run_instance_id IN (
                SELECT run_instance_id FROM chat_run_controls WHERE session_id=? AND root_turn_id=?
                  AND created_process_instance=? AND status='active' AND cancel_requested_at IS NULL
                  AND settled_at IS NULL)")
            .bind(&session).bind(&root).bind(&owner).execute(&mut *tx).await?;
        // A claimed restart can itself settle into a model wait. If a later
        // executor of that same turn dies, retain the spent claim and bind
        // only its uncertain outcome to the last owner, even across multiple
        // interrupted wakeups. Never reopen the claim for dispatch.
        sqlx::query(
            "UPDATE thin_restart_preparations AS p
             SET phase='uncertain', run_instance_id=dead.run_instance_id
             FROM chat_run_controls prior JOIN chat_run_controls dead
               ON dead.session_id=prior.session_id AND dead.root_turn_id=prior.root_turn_id
              AND dead.objective_id=prior.objective_id AND dead.objective_revision>=prior.objective_revision
              AND dead.rowid>prior.rowid
             WHERE p.phase IN ('started','uncertain') AND p.run_instance_id=prior.run_instance_id
               AND prior.status='completed' AND prior.settled_at IS NOT NULL AND prior.cancel_requested_at IS NULL
               AND dead.session_id=? AND dead.root_turn_id=? AND dead.created_process_instance=?
               AND dead.status='active' AND dead.cancel_requested_at IS NULL AND dead.settled_at IS NULL
               AND NOT EXISTS (SELECT 1 FROM chat_run_controls newer
                 WHERE newer.session_id=dead.session_id AND newer.rowid>dead.rowid)",
        )
        .bind(&session).bind(&root).bind(&owner).execute(&mut *tx).await?;
        // Registration commits before the executor reports its wait. Do not
        // let a crash in that interval dispatch the same delivery again.
        crate::tools::delivery::restore_interrupted_pr_wait(&mut tx, &session, &root, &owner, now)
            .await?;
        // A pending approval is a live waiter only while its response channel
        // exists. Close the dead channel before restart admission, even when
        // its wall-clock TTL has not elapsed. Never carry approval forward.
        sqlx::query("UPDATE permission_intents
            SET status='channel_closed', failure_code='permission_channel_closed', decided_at=?, updated_at=?
            WHERE session_id=? AND created_process_instance=? AND status='pending'
              AND EXISTS (SELECT 1 FROM sessions WHERE id=permission_intents.session_id AND delivery_mode='thin')")
            .bind(now).bind(now).bind(&session).bind(&owner).execute(&mut *tx).await?;
        sqlx::query("UPDATE chat_turn_state SET terminal_reason=NULL, waiting_reason=NULL, revision=revision+1
            WHERE root_turn_id=? AND status='waiting' AND completed_at IS NULL AND terminal_revision IS NULL
              AND terminal_reason IN ('permission_channel_closed','permission_timed_out')")
            .bind(&root).execute(&mut *tx).await?;
        tx.commit().await?;
    }
    Ok(())
}

pub(crate) fn process_instance_exited(owner: &str) -> bool {
    let Some((pid, token)) = owner.split_once(':') else { return false; };
    let Ok(pid) = pid.parse::<u32>() else { return false; };
    let token = (!token.is_empty() && token != "unknown-process-start").then_some(token);
    pid != 0 && !crate::storage::db::process_identity_is_live(pid, token)
}

/// M189：恢复资格必须来自未结束的旧进程回合，而非过期的 running 投影。
pub(crate) async fn filter_restart_candidates(
    db: &SqlitePool,
    now_ms: i64,
    rows: Vec<String>,
    exact_root: Option<&str>,
) -> sqlx::Result<Vec<String>> {
    let has_intents: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='permission_intents'")
        .fetch_one(db).await?;
    // M281 R1.2：本轮正停在一条未过期的 pending 审批上，说明它在等**用户**，不是僵尸回合。
    // 续跑扫描把它当「没有执行者」会把审批覆盖成「系统作废」（现场 2026-08-19 的
    // 「审批已被取消」就是这么产生的）。已有决定或已过期则不再豁免。
    let mut rows = rows;
    if has_intents == 1 {
        let mut waiting = Vec::new();
        for session in &rows {
            let pending: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM permission_intents WHERE session_id=? AND status='pending' AND expires_at>?",
            )
            .bind(session).bind(now_ms)
            .fetch_one(db).await?;
            if pending > 0 { waiting.push(session.clone()); }
        }
        rows.retain(|session| !waiting.contains(session));
    }
    let full_schema: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='chat_run_controls'")
        .fetch_one(db).await?;
    if full_schema == 0 { return Ok(Vec::new()); }
    ensure_interruptions(db).await?;
    let mut eligible = Vec::new();
    for session in rows {
        let owners = sqlx::query_scalar::<_, String>(
            "SELECT CASE WHEN control.status='active' THEN control.created_process_instance ELSE interrupted.process_instance END FROM chat_turn_state turn
             JOIN chat_run_controls control ON control.root_turn_id=turn.root_turn_id
             LEFT JOIN thin_restart_interruptions interrupted ON interrupted.root_turn_id=turn.root_turn_id
             LEFT JOIN messages root ON root.id=turn.root_turn_id AND root.session_id=turn.session_id AND root.role='user'
             WHERE turn.session_id=? AND (? IS NULL OR turn.root_turn_id=?)
               AND turn.completed_at IS NULL AND turn.terminal_reason IS NULL
               AND ((control.status='active' AND control.created_process_instance<>?)
                 OR (control.status<>'active' AND interrupted.root_turn_id IS NOT NULL))
                   AND NOT EXISTS (SELECT 1 FROM permission_intents denied
                     WHERE denied.session_id=turn.session_id AND denied.status='denied'
                       AND CASE WHEN turn.objective_id IS NOT NULL AND denied.objective_id IS NOT NULL
                           THEN denied.objective_id=turn.objective_id
                           ELSE denied.created_at>=turn.started_at
                                AND denied.created_process_instance=control.created_process_instance END)
               AND NOT EXISTS (SELECT 1 FROM messages answer WHERE answer.session_id=turn.session_id
                 AND answer.role='assistant'
                 AND CASE WHEN root.seq IS NOT NULL AND answer.seq IS NOT NULL
                          THEN answer.seq>root.seq ELSE answer.created_at>=turn.started_at END
                 AND TRIM(answer.content)<>''
                 AND (answer.tool_calls IS NULL OR answer.tool_calls='' OR answer.tool_calls='[]')
                 AND NOT EXISTS (SELECT 1 FROM tool_calls invocation WHERE invocation.message_id=answer.id)
                 AND (answer.completion_state IS NULL OR answer.completion_state='' OR answer.completion_state='final'))")
            .bind(&session).bind(exact_root).bind(exact_root)
            .bind(crate::agent::objective::current_process_instance())
            .fetch_all(db).await?;
        if owners.iter().any(|owner| process_instance_exited(owner)) { eligible.push(session); }
    }
    Ok(eligible)
}

// A due model wait registers a new executor but does not consume a process
// restart claim. The wait row is cleared on the first successful model response,
// so retain the admitted identity only for this run of the chat loop.
tokio::task_local! {
    pub(crate) static MODEL_WAKE: (String, String, String);
}

pub(super) fn is_model_wake(session: &str, root: &str, run: &str) -> bool {
    MODEL_WAKE.try_with(|(s, t, r)| s == session && t == root && r == run).unwrap_or(false)
}

pub(super) fn is_file_wake(session: &str, root: &str, run: &str, name: &str) -> bool {
    matches!(name, "write_file" | "edit_file") && is_model_wake(session, root, run)
}

// The collision check and actual dispatch must see exactly the same owners.
// This fragment contains only fixed SQL. Session, root and run are bound by
// the caller, which also verifies the attempted action and journal owner.
pub(super) fn receipt_owners(receipt_wake: bool) -> &'static str {
    if receipt_wake {
        // A second batch after wake can repeat a write completed by this
        // same executor. Keep the same turn boundary and ignore cancelled runs.
        "chat_run_controls current JOIN chat_run_controls old
           ON old.session_id=current.session_id AND old.root_turn_id=current.root_turn_id
          AND old.objective_id=current.objective_id AND old.objective_revision<=current.objective_revision
          AND (old.rowid=current.rowid OR
               (old.rowid<current.rowid AND old.run_instance_id<>current.run_instance_id
                AND old.status='completed' AND old.settled_at IS NOT NULL))
          AND old.cancel_requested_at IS NULL
          AND current.status='active' AND current.settled_at IS NULL AND current.cancel_requested_at IS NULL"
    } else {
        // The interrupted process may itself have resumed a model wait.
        // A settled owner of the same turn can therefore precede that
        // process. Anchor both sides to the captured owner, never to time.
        "thin_restart_claims claim
         JOIN thin_restart_interruptions i USING(session_id,root_turn_id)
         JOIN chat_run_controls old USING(session_id,root_turn_id)
         JOIN chat_run_controls current
           ON current.session_id=claim.session_id AND current.root_turn_id=claim.root_turn_id
          AND current.objective_id=old.objective_id AND current.rowid>old.rowid
          AND current.created_process_instance<>i.process_instance
          AND old.run_instance_id<>current.run_instance_id
          AND (old.created_process_instance=i.process_instance OR (
               old.objective_revision<=current.objective_revision
               AND EXISTS (SELECT 1 FROM chat_run_controls original
                   WHERE original.session_id=claim.session_id AND original.root_turn_id=claim.root_turn_id
                     AND original.objective_id=current.objective_id
                     AND original.created_process_instance=i.process_instance
                     AND original.status='completed' AND original.settled_at IS NOT NULL
                     AND (original.rowid<old.rowid OR (
                          old.rowid<original.rowid AND original.rowid<current.rowid
                          AND old.objective_revision<=original.objective_revision
                          AND original.objective_revision<=current.objective_revision
                          AND old.cancel_requested_at IS NULL AND original.cancel_requested_at IS NULL)))))
          AND old.status='completed' AND old.settled_at IS NOT NULL"
    }
}

/// M189：按工具调用身份（无工具时按根回合）原子认领，跨进程也最多一次。
/// 先落 claim 再调用模型；崩溃后的不确定结果不能靠换时间戳无限重放。
pub(crate) async fn begin_restart_claim(
    db: &SqlitePool,
    session: &str,
    root: &str,
) -> sqlx::Result<Option<(String, i64, sqlx::Transaction<'static, sqlx::Sqlite>)>> {
    sqlx::query("CREATE TABLE IF NOT EXISTS thin_restart_claims (claim_key TEXT PRIMARY KEY, session_id TEXT NOT NULL, root_turn_id TEXT NOT NULL, claimed_at INTEGER NOT NULL)")
        .execute(db).await?;
    if filter_restart_candidates(db, chrono::Utc::now().timestamp_millis(), vec![session.to_string()], Some(root)).await?.is_empty() {
        return Ok(None);
    }
    sqlx::query("CREATE UNIQUE INDEX IF NOT EXISTS thin_restart_claim_root ON thin_restart_claims(root_turn_id)").execute(db).await?;
    let mut tx = crate::storage::db::begin_write(db).await?;
    let tool: Option<String> = sqlx::query_scalar(
        "SELECT tool.id FROM tool_calls tool JOIN messages message ON message.id=tool.message_id
         JOIN chat_turn_state turn ON turn.root_turn_id=? AND turn.session_id=message.session_id
         WHERE message.session_id=? AND tool.created_at>=turn.started_at
           AND tool.status IN ('pending','approved') AND (tool.result IS NULL OR TRIM(tool.result)='')
         ORDER BY tool.created_at DESC,tool.id DESC LIMIT 1")
        .bind(root).bind(session).fetch_optional(&mut *tx).await?;
    let key = tool.map_or_else(|| format!("turn:{root}"), |id| format!("tool:{id}"));
    let now = chrono::Utc::now().timestamp_millis();
    let written = sqlx::query("INSERT OR IGNORE INTO thin_restart_claims(claim_key,session_id,root_turn_id,claimed_at) VALUES (?,?,?,?)")
        .bind(&key).bind(session).bind(root).bind(now)
        .execute(&mut *tx).await?.rows_affected();
    if written != 1 {
        tx.rollback().await?;
        return Ok(None);
    }
    // The caller must bind its owner before committing. Keep interruption
    // evidence intact for the subsequent reconciliation of the old attempt.
    Ok(Some((key, now, tx)))
}

// Direct restart fixtures exercise the unique claim without starting a model.
#[cfg(test)]
pub(crate) async fn claim_restart(
    db: &SqlitePool,
    session: &str,
    root: &str,
) -> sqlx::Result<Option<String>> {
    let Some((key, _, tx)) = begin_restart_claim(db, session, root).await? else {
        return Ok(None);
    };
    tx.commit().await?;
    Ok(Some(key))
}

/// 纯查询 + 可注入的「活执行者」判定，合成 fixture 可直接驱动。
pub(crate) async fn running_without_executor(
    db: &SqlitePool,
    now_ms: i64,
    grace_ms: i64,
    mut has_live_executor: impl FnMut(&str) -> bool,
) -> sqlx::Result<Vec<String>> {
    let grace_ms = grace_ms.max(RUNNING_WITHOUT_EXECUTOR_GRACE_MS);
    crate::agent::thin_state::ensure(db).await?;
    let has_controls: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='chat_run_controls'")
        .fetch_one(db).await?;
    if has_controls == 1 {
        ensure_interruptions(db).await?;
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT session.id FROM sessions session
             WHERE session.delivery_mode='thin'
               AND EXISTS (SELECT 1 FROM chat_turn_state turn
                 JOIN chat_run_controls control ON control.root_turn_id=turn.root_turn_id
                 LEFT JOIN thin_session_state state ON state.session_id=turn.session_id
                 WHERE turn.session_id=session.id AND turn.completed_at IS NULL
                   AND turn.terminal_reason IS NULL AND control.status<>'cancelled'
                   AND control.updated_at<=? AND turn.updated_at<=?
                   AND ((state.updated_at<=? AND (state.state='running' OR (
                       state.state='waiting_wake' AND state.wake_source='model-availability'
                       AND state.question IS NULL AND state.failure_signature IS NULL
                       AND turn.status='active'
                       AND EXISTS (SELECT 1 FROM thin_restart_interruptions i
                         WHERE i.session_id=turn.session_id AND i.root_turn_id=turn.root_turn_id)
                       AND NOT EXISTS (SELECT 1 FROM model_availability_waits w WHERE w.session_id=turn.session_id))))
                     OR (state.session_id IS NULL AND turn.status IN ('active','running')
                       AND control.status='active' AND control.session_id=turn.session_id
                       AND control.objective_id=turn.objective_id
                       AND EXISTS (SELECT 1 FROM messages root WHERE root.id=turn.root_turn_id
                         AND root.session_id=turn.session_id AND root.role='user')
                       AND NOT EXISTS (SELECT 1 FROM chat_turn_state other
                         WHERE other.session_id=turn.session_id AND other.root_turn_id<>turn.root_turn_id)
                       AND NOT EXISTS (SELECT 1 FROM chat_run_controls other
                         WHERE other.root_turn_id=turn.root_turn_id AND other.run_instance_id<>control.run_instance_id))))
               AND NOT EXISTS (SELECT 1 FROM messages message
                 WHERE message.session_id=session.id AND message.created_at>?)
               AND NOT EXISTS (SELECT 1 FROM chat_turn_state recent
                 WHERE recent.session_id=session.id AND recent.updated_at>?)
               AND NOT EXISTS (SELECT 1 FROM chat_run_controls recent
                 WHERE recent.session_id=session.id AND recent.updated_at>?)
               AND NOT EXISTS (SELECT 1 FROM chat_session_cancel_intents stop
                 WHERE stop.session_id=session.id AND stop.status='requested')
             ORDER BY session.id",
        ).bind(now_ms.saturating_sub(grace_ms))
            .bind(now_ms.saturating_sub(grace_ms))
            .bind(now_ms.saturating_sub(grace_ms))
            .bind(now_ms.saturating_sub(grace_ms))
            .bind(now_ms.saturating_sub(grace_ms))
            .bind(now_ms.saturating_sub(grace_ms)).fetch_all(db).await?;
        return filter_restart_candidates(db, now_ms, rows.into_iter().filter(|session| !has_live_executor(session)).collect(), None).await;
    }
    crate::agent::thin_state::ensure(db).await?;
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT state.session_id FROM thin_session_state state
         JOIN sessions session ON session.id=state.session_id
         WHERE state.state='running' AND state.updated_at <= ?
         ORDER BY state.updated_at ASC",
    )
    .bind(now_ms.saturating_sub(grace_ms))
    .fetch_all(db)
    .await?;
    filter_restart_candidates(db, now_ms, rows
        .into_iter()
        .filter(|session| !has_live_executor(session))
        .collect(), None).await
}

/// Startup considers only captured, unsettled roots whose previous owner exited.
pub(crate) async fn running_interrupted_by_restart(
    db: &SqlitePool,
    now_ms: i64,
    mut has_live_executor: impl FnMut(&str) -> bool,
) -> sqlx::Result<Vec<String>> {
    let captured: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='thin_restart_interruptions')")
        .fetch_one(db).await?;
    if !captured { return Ok(Vec::new()); }
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT interruption.session_id FROM thin_restart_interruptions interruption
         JOIN chat_turn_state turn ON turn.root_turn_id=interruption.root_turn_id AND turn.session_id=interruption.session_id
         JOIN sessions session ON session.id=interruption.session_id
         WHERE session.delivery_mode='thin' AND turn.completed_at IS NULL AND turn.terminal_reason IS NULL
           AND NOT EXISTS (SELECT 1 FROM chat_session_cancel_intents stop
             WHERE stop.session_id=turn.session_id AND (stop.status='requested' OR stop.requested_at>=turn.started_at))
         ORDER BY interruption.session_id",
    ).fetch_all(db).await?;
    filter_restart_candidates(db, now_ms, rows
        .into_iter()
        .filter(|session| !has_live_executor(session))
        .collect(), None).await
}

/// 阶段 2 P0/R2：中断现场标记。`pending`/`approved` 且没有结果的工具调用在重启后
/// 不可能再拿到真实结果，必须显式写成「中断，结果未知」，而不是一直挂着 pending。
pub(crate) const INTERRUPTED_TOOL_NOTE: &str =
    "中断，结果未知：应用重启，工具可能已执行也可能未执行";

pub(crate) async fn mark_interrupted_tool_calls(
    db: &SqlitePool,
    session: &str,
) -> sqlx::Result<u64> {
    let has_tools: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='tool_calls'",
    )
    .fetch_one(db)
    .await?;
    if has_tools == 0 {
        return Ok(0);
    }
    let marked = sqlx::query(
        "UPDATE tool_calls SET status='error', error=?
         WHERE message_id IN (SELECT id FROM messages WHERE session_id=?)
           AND status IN ('pending','approved','running','waiting')
           AND (result IS NULL OR TRIM(result)='')",
    )
    .bind(INTERRUPTED_TOOL_NOTE)
    .bind(session)
    .execute(db)
    .await?;
    Ok(marked.rows_affected())
}

pub(crate) async fn reconcile_interrupted_tool_calls_on_startup(
    db: &SqlitePool,
) -> anyhow::Result<usize> {
    let has_tools: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='tool_calls'",
    )
    .fetch_one(db)
    .await?;
    if has_tools == 0 {
        return Ok(0);
    }
    let sessions: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT message.session_id
         FROM tool_calls tool JOIN messages message ON message.id=tool.message_id
         WHERE tool.status IN ('pending','approved','running','waiting')
           AND (tool.result IS NULL OR TRIM(tool.result)='')
         ORDER BY message.session_id",
    )
    .fetch_all(db)
    .await?;
    let mut reconciled = 0usize;
    for session_id in sessions {
        // Startup runs off the UI thread. A new turn can already own tools,
        // even if this session was selected before the user sent a message.
        let mut tx = crate::storage::db::begin_write(db).await?;
        let control: Option<String> = sqlx::query_scalar(
            "SELECT created_process_instance FROM chat_run_controls
             WHERE session_id=? AND status IN ('active','cancel_requested')",
        )
        .bind(&session_id)
        .fetch_optional(&mut *tx)
        .await?;
        let has_live_writer = control
            .is_some_and(|process| !process_instance_exited(&process));
        // With a live writer, leave both its own tools and legacy calls of
        // uncertain ownership alone. RETURNING ties the notice to the rows
        // actually changed; a newer live tool must not supply its name.
        let marked: Vec<(i64, String, String)> = sqlx::query_as(
            "UPDATE tool_calls SET status='error', error=?
             WHERE message_id IN (SELECT id FROM messages WHERE session_id=?)
               AND status IN ('pending','approved','running','waiting')
               AND (result IS NULL OR TRIM(result)='')
               AND (NOT ? OR EXISTS (
                   SELECT 1 FROM chat_run_controls old
                   WHERE old.session_id=? AND old.status IN ('completed','cancelled')
                     AND old.settled_at IS NOT NULL
                     AND old.run_instance_id=CASE WHEN json_valid(tool_calls.metadata)
                         THEN json_extract(tool_calls.metadata, '$.write_owner.run') END
               ))
             RETURNING created_at,id,tool_name",
        )
        .bind(INTERRUPTED_TOOL_NOTE)
        .bind(&session_id)
        .bind(has_live_writer)
        .bind(&session_id)
        .fetch_all(&mut *tx)
        .await?;
        if let Some((at, _, tool_name)) = marked.iter().max() {
            // Startup proves interruption, not that a resume will be admitted.
            // Only a captured, unsettled root may later promote its own notice.
            let captured: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='thin_restart_interruptions')",
            ).fetch_one(&mut *tx).await?;
            let root: Option<String> = if captured && !has_live_writer {
                sqlx::query_scalar(
                    "SELECT t.root_turn_id FROM thin_restart_interruptions i
                     JOIN chat_turn_state t USING(session_id,root_turn_id)
                     WHERE t.session_id=? AND t.started_at<=?
                       AND t.completed_at IS NULL AND t.terminal_reason IS NULL
                     ORDER BY t.started_at DESC, t.rowid DESC LIMIT 1",
                ).bind(&session_id).bind(at).fetch_optional(&mut *tx).await?
            } else { None };
            let marker = root.as_ref().map_or_else(
                || "startup-interrupted-tools".to_owned(),
                |root| format!("startup-interrupted-tools:{root}"),
            );
            let inserted = crate::storage::persist_turn_notice_once_in_tx(
                &mut tx, &session_id, &marker,
                &crate::commands::chat::interrupted_step_text(tool_name),
            ).await?;
            // persist_turn_notice_once_in_tx inserts the message last. Bind
            // its exact row, never a session-wide "most recent" message.
            if inserted && root.is_some() {
                sqlx::query(
                    "UPDATE gate_events SET message_id=(
                         SELECT id FROM messages WHERE rowid=last_insert_rowid()
                           AND session_id=? AND role='system' AND completion_state='turn_notice')
                     WHERE session_id=? AND kind='notice_marker' AND content=?",
                ).bind(&session_id).bind(&session_id).bind(&marker).execute(&mut *tx).await?;
            }
        }
        tx.commit().await?;
        reconciled += marked.len();
    }
    Ok(reconciled)
}

/// 扫描来源决定「没有活执行者」的时间口径：启动不设宽限，心跳必须守宽限。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResumeOrigin {
    Startup,
    Heartbeat,
    ModelAvailability,
}

impl ResumeOrigin {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Startup => "startup",
            Self::Heartbeat => "heartbeat",
            Self::ModelAvailability => "model-availability",
        }
    }

    /// 与扫描入口同一份判定，续跑实现内部复验时复用，避免两处口径分叉。
    pub(crate) async fn candidates(
        self,
        db: &SqlitePool,
        now_ms: i64,
        mut has_live_executor: impl FnMut(&str) -> bool,
    ) -> sqlx::Result<Vec<String>> {
        match self {
            Self::ModelAvailability => {
                let rows = sqlx::query_scalar::<_, String>(
                    "SELECT wait.session_id FROM model_availability_waits wait
                     JOIN thin_session_state thin ON thin.session_id=wait.session_id
                     WHERE thin.state IN ('running','waiting_wake')
                       AND (wait.resume_at_ms IS NULL OR wait.resume_at_ms <= ?)
                       AND NOT EXISTS (SELECT 1 FROM chat_session_cancel_intents stop
                         WHERE stop.session_id=wait.session_id AND stop.status='requested')",
                ).bind(now_ms).fetch_all(db).await?;
                Ok(rows.into_iter().filter(|session| !has_live_executor(session)).collect())
            }
            // Startup is a single scan. Queue only captured interruptions even
            // if a local slot is temporarily occupied. Actual admission waits
            // for its release and fences the exact root again before dispatch.
            Self::Startup => running_interrupted_by_restart(db, now_ms, |session| {
                crate::session_executor_alive(session).is_none()
            }).await,
            Self::Heartbeat => {
                running_without_executor(
                    db,
                    now_ms,
                    RUNNING_WITHOUT_EXECUTOR_GRACE_MS,
                    has_live_executor,
                )
                .await
            }
        }
    }
}

/// 启动与心跳共用的入口：扫描并把每个候选交给续跑实现（各自一个任务，
/// 启动流程不在模型调用上阻塞）。返回被接管的数量。
pub(crate) async fn resume_running_without_executor(
    app: tauri::AppHandle,
    pool: &SqlitePool,
    origin: ResumeOrigin,
) -> usize {
    let live: std::collections::HashSet<String> = app
        .state::<crate::AppState>()
        .chat_cancels
        .lock()
        .await
        .keys()
        .cloned()
        .collect();
    #[cfg(not(test))]
    if origin == ResumeOrigin::ModelAvailability {
        let future = sqlx::query_as::<_, (String, i64)>(
            "SELECT session_id, resume_at_ms FROM model_availability_waits WHERE resume_at_ms > ?"
        ).bind(super::turn_view::now()).fetch_all(pool).await;
        match future {
            Ok(rows) => for (session, at) in rows { super::turn_view::schedule_model_reset(&session, at); },
            Err(error) => tracing::warn!(%error, "model wait timer recovery failed"),
        }
    }
    let candidates = match origin
        .candidates(
            pool,
            chrono::Utc::now().timestamp_millis(),
            |session| live.contains(session) || crate::session_executor_alive(session) != Some(false),
        )
        .await
    {
        Ok(candidates) => candidates,
        Err(error) => {
            tracing::warn!(%error, origin = origin.label(), "thin restart: running-session scan failed");
            return 0;
        }
    };
    for session_id in &candidates {
        tracing::info!(
            session = %session_id,
            origin = origin.label(),
            "thin restart: resuming a running session with no live executor"
        );
        let app = app.clone();
        let session_id = session_id.clone();
        tauri::async_runtime::spawn(async move {
            if let Err(error) =
                crate::commands::chat::resume_thin_running_session(app, session_id.clone(), origin)
                    .await
            {
                tracing::warn!(%error, session = %session_id, "thin restart: resume failed");
            }
        });
    }
    candidates.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::no_window::NoWindow;


    #[tokio::test]
    async fn dot048c_file_wake_never_crosses_session_root_run_or_tool() {
        assert!(!is_file_wake("s", "root", "next", "write_file"));
        MODEL_WAKE.scope(("s".into(), "root".into(), "next".into()), async {
            assert!(is_file_wake("s", "root", "next", "write_file"));
            assert!(is_file_wake("s", "root", "next", "edit_file"));
            assert!(!is_file_wake("other", "root", "next", "write_file"));
            assert!(!is_file_wake("s", "other", "next", "write_file"));
            assert!(!is_file_wake("s", "root", "other", "write_file"));
            assert!(!is_file_wake("s", "root", "next", "bash"));
            assert!(!tokio::spawn(async { is_file_wake("s", "root", "next", "write_file") }).await.unwrap());
        }).await;
        assert!(!is_file_wake("s", "root", "next", "write_file"));
    }

    async fn fixture() -> SqlitePool {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql("CREATE TABLE sessions (id TEXT PRIMARY KEY, delivery_mode TEXT);")
            .execute(&db)
            .await
            .unwrap();
        crate::agent::thin_state::ensure(&db).await.unwrap();
        db
    }

    async fn session(db: &SqlitePool, id: &str, state: &str, updated_at: i64) {
        sqlx::query("INSERT INTO sessions (id, delivery_mode) VALUES (?, 'thin')")
            .bind(id)
            .execute(db)
            .await
            .unwrap();
        let mut value = crate::agent::thin_state::ThinState::running();
        value.state = match state {
            "running" => crate::agent::thin_state::SessionState::Running,
            "waiting_wake" => crate::agent::thin_state::SessionState::WaitingWake,
            _ => crate::agent::thin_state::SessionState::Ended,
        };
        if value.state == crate::agent::thin_state::SessionState::WaitingWake {
            // A restart fixture may contain a legacy wait rejected by new R4 admission.
            crate::agent::thin_state::ensure(db).await.unwrap();
            sqlx::query("INSERT INTO thin_session_state(session_id,state,updated_at) VALUES (?,'waiting_wake',0)")
                .bind(id).execute(db).await.unwrap();
        } else {
            crate::agent::thin_state::save(db, id, &value).await.unwrap();
        }
        sqlx::query("UPDATE thin_session_state SET updated_at=? WHERE session_id=?")
            .bind(updated_at)
            .bind(id)
            .execute(db)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn m189_final_answer_survives_three_recovery_sweeps() {
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('m189-final','synthetic','/synthetic','model',1,1,'thin');
            INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at) VALUES ('m189-root','m189-final','running','running',1,1);
            INSERT INTO chat_run_controls(run_instance_id,session_id,root_turn_id,status,created_process_instance,created_at,updated_at,settled_at) VALUES ('m189-run','m189-final','m189-root','completed','old-process',1,1,2);
            INSERT INTO messages(id,session_id,role,content,completion_state,created_at) VALUES ('m189-answer','m189-final','assistant','synthetic finished','final',2);")
            .execute(&db).await.unwrap();
        crate::agent::thin_state::save(&db, "m189-final", &crate::agent::thin_state::ThinState::running()).await.unwrap();
        sqlx::query("UPDATE thin_session_state SET updated_at=1 WHERE session_id='m189-final'").execute(&db).await.unwrap();
        for tick in 1..=3 {
            let now = tick * 10_000_000;
            assert!(running_without_executor(&db, now, 0, |_| false).await.unwrap().is_empty(), "completed turn must never dispatch another model run");
            assert!(running_interrupted_by_restart(&db, now, |_| false).await.unwrap().is_empty(), "restart must not reopen a final answer");
        }
        let view = crate::agent::thin_derive::refresh(&db, "m189-final").await.unwrap();
        assert_eq!(view.state, crate::agent::thin_state::SessionState::Ended);
        assert_eq!(crate::agent::thin_state::load(&db, "m189-final").await.unwrap().unwrap().state, crate::agent::thin_state::SessionState::Running, "a display read must not rewrite the old projection");
        let notices: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE session_id='m189-final' AND role='system'").fetch_one(&db).await.unwrap();
        assert_eq!(notices, 0);
    }

    #[test]
    fn m189_restart_claim_survives_real_process_restart() {
        const ENV: &str = "CODEFACTORY_M189_SYNTHETIC_DB";
        if let Some(url) = std::env::var_os(ENV) {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                let db = crate::storage::db::connect(url.to_str().unwrap()).await.unwrap();
                capture_restart_interruptions(&db).await.unwrap();
                crate::agent::objective::ObjectiveStore::new(db.clone())
                    .reconcile_stale_chat_run_controls(&crate::agent::objective::current_process_instance()).await.unwrap();
                crate::agent::thin_derive::reconcile_orphan_turns(&db).await.unwrap();
                let claim = claim_restart(&db, "m189-restart", "m189-root").await.unwrap();
                if std::env::var("CODEFACTORY_M189_EXPECT_CLAIM").unwrap() == "yes" {
                    assert_eq!(claim.as_deref(), Some("tool:m189-tool"));
                    crate::commands::chat::persist_resume_interrupt_notice(&db, "m189-restart", claim.as_deref().unwrap()).await.unwrap();
                    mark_interrupted_tool_calls(&db, "m189-restart").await.unwrap();
                } else { assert!(claim.is_none()); }
                for _ in 0..3 {
                    assert!(claim_restart(&db, "m189-restart", "m189-root").await.unwrap().is_none());
                }
                let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM thin_restart_claims").fetch_one(&db).await.unwrap();
                assert_eq!(count, 1);
                let notices: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE role='system'").fetch_one(&db).await.unwrap();
                assert_eq!(notices, 1);
            });
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite:{}?mode=rwc", dir.path().join("synthetic.db").display());
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let db = crate::storage::db::connect(&url).await.unwrap();
            sqlx::raw_sql("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('m189-restart','synthetic','/synthetic','model',1,1,'thin');
                INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at) VALUES ('m189-root','m189-restart','running','running',1,1);
                INSERT INTO messages(id,session_id,role,content,tool_calls,created_at) VALUES ('m189-call','m189-restart','assistant','','[]',2);
                INSERT INTO tool_calls(id,message_id,tool_name,arguments,status,created_at) VALUES ('m189-tool','m189-call','background_task_list','{}','pending',2);")
                .execute(&db).await.unwrap();
            sqlx::query("INSERT INTO chat_run_controls(run_instance_id,session_id,root_turn_id,status,created_process_instance,created_at,updated_at) VALUES ('m189-run','m189-restart','m189-root','active',?,1,1)")
                .bind(crate::agent::objective::current_process_instance()).execute(&db).await.unwrap();
            crate::agent::thin_state::save(&db, "m189-restart", &crate::agent::thin_state::ThinState::running()).await.unwrap();
            assert!(claim_restart(&db, "m189-restart", "m189-root").await.unwrap().is_none(), "same process is not a restart");
            db.close().await;
        });
        // A second app instance while the first owner is alive is not a restart.
        // Seed a real process identity, then wait for that owner to exit before
        // exercising the independent recovery process below.
        #[cfg(unix)]
        let mut owner = std::process::Command::new("sleep")
            .no_window()
            .arg("30")
            .spawn()
            .unwrap();
        #[cfg(windows)]
        let mut owner = std::process::Command::new("powershell.exe")
            .no_window()
            .args(["-NoProfile", "-NonInteractive", "-Command", "Start-Sleep -Seconds 30"])
            .spawn().unwrap();
        let pid = owner.id();
        let identity = format!("{pid}:unknown-process-start");
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let db = crate::storage::db::connect(&url).await.unwrap();
            sqlx::query("UPDATE chat_run_controls SET created_process_instance=? WHERE run_instance_id='m189-run'")
                .bind(&identity).execute(&db).await.unwrap();
            capture_restart_interruptions(&db).await.unwrap();
            assert!(claim_restart(&db, "m189-restart", "m189-root").await.unwrap().is_none(), "a different live process is not a restart");
            db.close().await;
        });
        owner.kill().unwrap();
        owner.wait().unwrap();
        for expected in ["yes", "no", "no"] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "agent::thin_restart::tests::m189_restart_claim_survives_real_process_restart", "--nocapture"])
                .env(ENV, &url).env("CODEFACTORY_M189_EXPECT_CLAIM", expected)
                .current_dir(dir.path()).output().unwrap();
            assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        }
    }

    #[tokio::test]
    async fn startup_selects_running_sessions_without_executor_and_ignores_the_rest() {
        let db = fixture().await;
        let now = 10_000_000_i64;
        session(&db, "stale-running", "running", now - 60 * 60 * 1_000).await;
        session(&db, "live-running", "running", now - 60 * 60 * 1_000).await;
        session(&db, "fresh-running", "running", now - 1_000).await;
        session(&db, "waiting", "waiting_wake", now - 60 * 60 * 1_000).await;
        session(&db, "ended", "ended", now - 60 * 60 * 1_000).await;

        let selected = running_without_executor(&db, now, 0, |session| session == "live-running")
            .await
            .unwrap();
        // A stale projection alone cannot prove that a previous process owned a turn.
        assert!(selected.is_empty());

        let heartbeat = running_without_executor(&db, now, RUNNING_WITHOUT_EXECUTOR_GRACE_MS, |_| false)
            .await
            .unwrap();
        assert!(heartbeat.is_empty());
    }

    #[tokio::test]
    async fn recovery_never_reopens_ended_even_with_stale_unfinished_controls() {
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('ended-recovery','synthetic','/synthetic','model',1,1,'thin')")
            .execute(&db).await.unwrap();
        crate::agent::thin_state::save(&db, "ended-recovery", &crate::agent::thin_state::ThinState::ended("cancelled", "synthetic")).await.unwrap();
        sqlx::query("INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at) VALUES ('old-root','ended-recovery','running','running',1,1)")
            .execute(&db).await.unwrap();
        sqlx::query("INSERT INTO chat_run_controls(run_instance_id,session_id,root_turn_id,status,created_process_instance,created_at,updated_at) VALUES ('old-run','ended-recovery','old-root','active','old-process',1,1)")
            .execute(&db).await.unwrap();
        for grace in [0, RUNNING_WITHOUT_EXECUTOR_GRACE_MS] {
            assert!(running_without_executor(&db, 10_000_000, grace, |_| false).await.unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn recovery_uses_latest_user_activity_not_an_old_control() {
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('recent-user','synthetic','/synthetic','model',1,1,'thin')")
            .execute(&db).await.unwrap();
        let mut state = crate::agent::thin_state::ThinState::running();
        state.updated_at = 1;
        crate::agent::thin_state::save(&db, "recent-user", &state).await.unwrap();
        sqlx::raw_sql("INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at) VALUES ('recent-root','recent-user','running','running',1,1);
            INSERT INTO chat_run_controls(run_instance_id,session_id,root_turn_id,status,created_process_instance,created_at,updated_at) VALUES ('recent-run','recent-user','recent-root','active','2147483647:unknown-process-start',1,1);
            INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('recent-message','recent-user','user','synthetic new task',9999000);")
            .execute(&db).await.unwrap();
        assert!(running_without_executor(&db, 10_000_000, 0, |_| false).await.unwrap().is_empty());
        assert_eq!(running_without_executor(&db, 10_600_001, 0, |_| false).await.unwrap(), vec!["recent-user"]);
    }

    #[tokio::test]
    async fn recovery_protects_fresh_session_even_when_startup_passes_zero_grace() {
        let db = fixture().await;
        session(&db, "fresh", "running", 9_999_000).await;
        assert!(running_without_executor(&db, 10_000_000, 0, |_| false).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_running_projection_without_prior_owner_does_not_restart() {
        let db = fixture().await;
        let now = 10_000_000_i64;
        session(
            &db,
            "restart",
            "running",
            now - RUNNING_WITHOUT_EXECUTOR_GRACE_MS,
        )
        .await;
        let selected =
            running_without_executor(&db, now, RUNNING_WITHOUT_EXECUTOR_GRACE_MS, |_| false)
                .await
                .unwrap();
        assert!(selected.is_empty());
    }

    async fn turn_fixture(root_turn_id: &str) -> SqlitePool {
        let db = fixture().await;
        sqlx::raw_sql(
            "CREATE TABLE chat_turn_state (
               root_turn_id TEXT PRIMARY KEY, session_id TEXT, revision INTEGER DEFAULT 0,
               phase TEXT, status TEXT, recent_activity_kind TEXT, recent_activity_label TEXT,
               waiting_reason TEXT, updated_at INTEGER, completed_at INTEGER,
               terminal_revision INTEGER, terminal_reason TEXT);",
        )
        .execute(&db)
        .await
        .unwrap();
        sqlx::query("INSERT INTO sessions (id, delivery_mode) VALUES ('s1', 'thin')")
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO chat_turn_state (root_turn_id, session_id) VALUES (?, 's1')")
            .bind(root_turn_id)
            .execute(&db)
            .await
            .unwrap();
        db
    }

    /// R1: a bounded `Blocked` stop that already delivered the final answer
    /// settles as a final answer — the v1.91.1 defect wrote `running` here.
    #[tokio::test]
    async fn a_final_answer_never_settles_running() {
        let db = turn_fixture("turn-final").await;
        let settled = crate::agent::thin_state::settle_outcome(
            &db,
            "s1",
            "turn-final",
            false,
            true,
            "页面标题是 Example Domain",
            "Blocked",
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            settled.state,
            crate::agent::thin_state::SessionState::Ended,
            "a delivered final answer must end the session, not leave it running"
        );
        assert!(settled.failure_signature.is_none());
        assert_eq!(settled.consecutive_failures, 0);
        let terminal: Option<String> =
            sqlx::query_scalar("SELECT terminal_reason FROM chat_turn_state WHERE root_turn_id=?")
                .bind("turn-final")
                .fetch_one(&db)
                .await
                .unwrap();
        assert!(
            terminal.is_some(),
            "the turn projection must be terminal too"
        );
    }

    /// The other half of the same rule: no answer means a real technical
    /// failure, which the heartbeat then has to pick up.
    #[tokio::test]
    async fn a_blocked_stop_without_an_answer_stays_a_technical_failure() {
        let db = turn_fixture("turn-silent").await;
        let settled = crate::agent::thin_state::settle_outcome(
            &db,
            "s1",
            "turn-silent",
            false,
            true,
            "   ",
            "Blocked",
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            settled.state,
            crate::agent::thin_state::SessionState::Running
        );
        assert_eq!(
            settled.failure_signature.as_deref(),
            Some("agent loop stopped: Blocked")
        );
        assert_eq!(settled.consecutive_failures, 1);
    }

    #[test]
    fn settlement_predicate_is_finished_or_blocked_with_text() {
        use crate::agent::thin_state::outcome_settles_final;
        assert!(outcome_settles_final(true, false, ""));
        assert!(outcome_settles_final(false, true, "done"));
        assert!(!outcome_settles_final(false, true, ""));
        assert!(!outcome_settles_final(false, false, "partial"));
    }

    /// R2: a known interruption without a resumable turn ends without asking.
    #[tokio::test]
    async fn a_running_row_with_nothing_to_resume_can_end_without_asking() {
        let db = turn_fixture("turn-orphan").await;
        let state = crate::agent::thin_state::end_with_reason(&db, "s1", "未找到可续跑的回合；原记录已保留")
            .await
            .unwrap();
        assert_eq!(state.state, crate::agent::thin_state::SessionState::Ended);
        assert!(state.question.is_none());
        let loaded = crate::agent::thin_state::load(&db, "s1")
            .await
            .unwrap()
            .unwrap();
        assert_ne!(
            loaded.state,
            crate::agent::thin_state::SessionState::Running,
            "a session with no resumable turn must not stay running"
        );
    }

    // CF-DOT-044: inject the transport failure at the persistence boundary, not a
    // successful model response. Keep the real process identity across the gap.
    async fn paused_thin_turn() -> (SqlitePool, i64) {
        use crate::agent::thin_state as thin;
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode)
            VALUES ('pause','fixture','/synthetic','model',1,1,'thin');
            INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('root','pause','user','continue',2);
            INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at)
            VALUES ('root','pause','working','active',2,2)")
            .execute(&db).await.unwrap();
        sqlx::query("INSERT INTO chat_run_controls(run_instance_id,session_id,root_turn_id,status,created_process_instance,created_at,updated_at)
            VALUES ('run','pause','root','active',?,2,2)")
            .bind(crate::agent::objective::current_process_instance()).execute(&db).await.unwrap();
        let failure = thin::settle_error(&db, "pause", "root",
            "provider_stream_interrupted_no_side_effect: ChatGPT Responses SSE idle deadline exceeded; retry the same turn")
            .await.unwrap();
        thin::project_turn(&db, "root", &failure).await.unwrap();
        let at = sqlx::query_scalar::<_, i64>("SELECT max(t.updated_at,s.updated_at) FROM chat_turn_state t JOIN thin_session_state s ON t.session_id=s.session_id WHERE t.root_turn_id='root'")
            .fetch_one(&db).await.unwrap();
        (db, at)
    }

    #[tokio::test]
    async fn dot044_same_process_idle_recovers_once() {
        let (db, at) = paused_thin_turn().await;
        let scan = ResumeOrigin::Heartbeat;
        let back = at + 2 * 60 * 60 * 1000;
        assert!(scan.candidates(&db, at, |_| false).await.unwrap().is_empty());
        assert!(scan.candidates(&db, back, |_| true).await.unwrap().is_empty());
        let recovered = scan.candidates(&db, back, |_| false).await.unwrap();
        let first = claim_restart(&db, "pause", "root").await.unwrap();
        let again = claim_restart(&db, "pause", "root").await.unwrap();
        assert_eq!((recovered, first, again), (vec!["pause".to_owned()], Some("turn:root".to_owned()), None));
    }

    #[tokio::test]
    async fn dot044_cancel_blocks_same_process_resume() {
        let (db, at) = paused_thin_turn().await;
        sqlx::query("INSERT INTO chat_session_cancel_intents(session_id,status,requested_at,updated_at) VALUES ('pause','requested',?,?)")
            .bind(at).bind(at).execute(&db).await.unwrap();
        assert!(ResumeOrigin::Heartbeat.candidates(&db, at + 7_200_000, |_| false).await.unwrap().is_empty());
        assert!(claim_restart(&db, "pause", "root").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn dot044_receipts_never_become_tool_claims() {
        for receipt in ["started", "committed"] {
            let (db, at) = paused_thin_turn().await;
            sqlx::raw_sql("INSERT INTO objectives(id,kind,session_id,root_turn_id,status,decision_type,domain,requested_acceptance,created_at,updated_at)
                VALUES ('o','local_mutation','pause','root','active','continue','chat','synthetic',2,2);
                UPDATE chat_turn_state SET objective_id='o' WHERE root_turn_id='root';
                INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('m','pause','assistant','tool',3);
                INSERT INTO tool_calls(id,message_id,tool_name,arguments,status,created_at) VALUES ('k','m','write_file','{}','running',4)")
                .execute(&db).await.unwrap();
            sqlx::query("INSERT INTO side_effect_receipts(id,objective_id,revision,action_fingerprint,idempotency_key,status,created_at,observed_at) VALUES ('r','o',1,'action','once',?,4,5)")
                .bind(receipt).execute(&db).await.unwrap();
            sqlx::query("INSERT INTO tool_recovery_call_links(receipt_id,tool_call_id,created_at) VALUES ('r','k',4)").execute(&db).await.unwrap();
            let candidates = ResumeOrigin::Heartbeat.candidates(&db, at + 7_200_000, |_| false).await.unwrap();
            let key = claim_restart(&db, "pause", "root").await.unwrap();
            if receipt == "started" {
                assert!(candidates.is_empty() && key.is_none());
            }
            assert_ne!(key.as_deref(), Some("tool:k"));
            assert!(claim_restart(&db, "pause", "root").await.unwrap().is_none());
            let stored: String = sqlx::query_scalar("SELECT r.status FROM side_effect_receipts r JOIN tool_recovery_call_links l ON l.receipt_id=r.id WHERE l.tool_call_id='k'")
                .fetch_one(&db).await.unwrap();
            assert_eq!(stored, receipt);
        }
    }

    #[tokio::test]
    async fn dot044_cancel_projects_terminal_finalizing() {
        use crate::agent::thin_state as thin;
        let (db, _) = paused_thin_turn().await;
        let state = thin::settle_outcome(&db, "pause", "root", false, false, "", "Cancelled", None).await.unwrap();
        thin::project_turn(&db, "root", &state).await.unwrap();
        let projection: (String, bool) = sqlx::query_as("SELECT phase,completed_at IS NOT NULL FROM chat_turn_state WHERE root_turn_id='root'").fetch_one(&db).await.unwrap();
        assert_eq!(projection, ("finalizing".into(), true));
    }

    #[tokio::test]
    async fn dot044_uncovered_wait_expires_without_replay() {
        use crate::agent::thin_state as thin;
        let (db, _) = paused_thin_turn().await;
        // Legacy row after the monitor vanished. Exercise the actual projector and sweeper.
        sqlx::query("UPDATE thin_session_state SET state='waiting_wake',waiting_for='network',wake_source=NULL,updated_at=10 WHERE session_id='pause'")
            .execute(&db).await.unwrap();
        let wait = thin::load(&db, "pause").await.unwrap().unwrap();
        thin::project_turn(&db, "root", &wait).await.unwrap();
        let phase = "SELECT phase,completed_at IS NOT NULL FROM chat_turn_state WHERE root_turn_id='root'";
        assert_eq!(sqlx::query_as::<_, (String, bool)>(phase).fetch_one(&db).await.unwrap(), ("waiting".into(), false));
        let expiry = 10 + thin::WAKE_EXPIRY_MS;
        assert_eq!(thin::sweep(&db, expiry - 1).await.unwrap(), 0);
        assert_eq!(thin::sweep(&db, expiry).await.unwrap(), 1);
        let ended = thin::load(&db, "pause").await.unwrap().unwrap();
        thin::project_turn(&db, "root", &ended).await.unwrap();
        assert_eq!(sqlx::query_as::<_, (String, bool)>(phase).fetch_one(&db).await.unwrap(), ("finalizing".into(), true));
        assert!(ResumeOrigin::Heartbeat.candidates(&db, expiry, |_| false).await.unwrap().is_empty());
    }

    async fn seed_interruption(db: &SqlitePool, id: &str, at: i64) {
        sqlx::query("INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at) VALUES (?,?,'running','running',?,?)")
            .bind(format!("root-{id}")).bind(id).bind(at).bind(at).execute(db).await.unwrap();
        sqlx::query("INSERT INTO chat_run_controls(run_instance_id,session_id,root_turn_id,status,created_process_instance,created_at,updated_at) VALUES (?,?,?,'active','2147483647:unknown-process-start',?,?)")
            .bind(format!("run-{id}")).bind(id).bind(format!("root-{id}")).bind(at).bind(at).execute(db).await.unwrap();
        capture_restart_interruptions(db).await.unwrap();
    }

    /// 阶段 2 P0/R2：重启时，66 秒前还在跑的回合必须立刻续跑。v1.91.7 现场是
    /// `sleep 60` 中途重启（回合开始后 66 秒），心跳的 10 分钟宽限把它挡在门外。
    #[tokio::test]
    async fn restart_resumes_a_turn_interrupted_a_minute_ago() {
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        let now = 10_000_000_i64;
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('interrupted','fixture','/synthetic','model',1,1,'thin')").execute(&db).await.unwrap();
        assert!(running_interrupted_by_restart(&db, now, |_| false).await.unwrap().is_empty());
        seed_interruption(&db, "interrupted", now - 66_000).await;
        let selected = running_interrupted_by_restart(&db, now, |_| false)
            .await
            .unwrap();
        assert_eq!(selected, vec!["interrupted".to_string()]);
        // 同一个会话在心跳口径下仍然守宽限，不会被重复接管。
        assert!(running_without_executor(&db, now, RUNNING_WITHOUT_EXECUTOR_GRACE_MS, |_| false)
            .await
            .unwrap()
            .is_empty());
    }

    /// M281 R1.2：会话正停在一条**未过期**的 pending 审批上时，启动/心跳续跑扫描都必须
    /// 跳过它——它等的是用户，不是执行者。用户已有决定、或审批已过期，才重新成为候选。
    #[tokio::test]
    async fn m281_pending_approval_session_is_not_a_restart_candidate() {
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        let now = 10_000_000_i64;
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('awaiting','fixture','/synthetic','model',1,1,'thin')").execute(&db).await.unwrap();
        seed_interruption(&db, "awaiting", now - 66_000).await;
        // Use a minimal approval table so this test only exercises the scanner's predicate.
        sqlx::raw_sql("DROP TABLE permission_intents; CREATE TABLE permission_intents (intent_id TEXT, session_id TEXT, status TEXT, expires_at INTEGER, created_at INTEGER, created_process_instance TEXT, objective_id TEXT);")
            .execute(&db).await.unwrap();
        sqlx::query("INSERT INTO permission_intents VALUES ('i1','awaiting','pending',?,1,NULL,NULL)")
            .bind(now + 120_000).execute(&db).await.unwrap();
        assert!(
            running_interrupted_by_restart(&db, now, |_| false).await.unwrap().is_empty(),
            "停在本轮审批上的会话不是僵尸回合，不得被重启扫描接管"
        );
        assert!(
            running_without_executor(&db, now, RUNNING_WITHOUT_EXECUTOR_GRACE_MS, |_| false).await.unwrap().is_empty(),
            "心跳扫描同样不该接管在等用户的会话"
        );
        // 用户已批：不再豁免，必须继续跑。
        sqlx::query("UPDATE permission_intents SET status='allowed' WHERE intent_id='i1'")
            .execute(&db).await.unwrap();
        assert_eq!(
            running_interrupted_by_restart(&db, now, |_| false).await.unwrap(),
            vec!["awaiting".to_string()],
            "审批有了结果后会话必须重新成为续跑候选"
        );
        // R1.3：审批被 `extend_pending` 续期后，过 2 分钟也不该被续跑扫描作废（虚拟时间）。
        sqlx::query("UPDATE permission_intents SET status='pending', expires_at=? WHERE intent_id='i1'")
            .bind(now + 180_000)
            .execute(&db)
            .await
            .unwrap();
        for later in [now + 60_000, now + 120_000] {
            assert!(
                running_interrupted_by_restart(&db, later, |_| false).await.unwrap().is_empty(),
                "续期后的审批在原地等待两分钟不得被当成僵尸回合"
            );
            assert!(running_without_executor(&db, later, 0, |_| false).await.unwrap().is_empty());
        }
        // 审批已过期：也不再豁免。
        sqlx::query("UPDATE permission_intents SET status='pending', expires_at=? WHERE intent_id='i1'")
            .bind(now - 1).execute(&db).await.unwrap();
        assert_eq!(
            running_interrupted_by_restart(&db, now, |_| false).await.unwrap(),
            vec!["awaiting".to_string()],
            "过期审批不得把会话永久钉住"
        );
    }

    #[tokio::test]
    async fn m332_restart_admits_an_unexpired_prompt_from_the_exited_executor() {
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('m332','fixture','/synthetic','model',1,1,'thin')").execute(&db).await.unwrap();
        seed_interruption(&db, "m332", now - 1000).await;
        sqlx::raw_sql("DROP TABLE permission_intents;
            CREATE TABLE permission_intents (intent_id TEXT, session_id TEXT, status TEXT,
                expires_at INTEGER, created_at INTEGER, created_process_instance TEXT,
                decided_at INTEGER, updated_at INTEGER, failure_code TEXT, objective_id TEXT);
            INSERT INTO permission_intents(intent_id, session_id, status, expires_at, created_at, created_process_instance)
            VALUES ('old-approval','m332','pending',9223372036854775807,1,'2147483647:unknown-process-start');")
            .execute(&db).await.unwrap();
        sqlx::query("UPDATE chat_turn_state SET status='waiting', terminal_reason='permission_channel_closed' WHERE root_turn_id='root-m332'")
            .execute(&db).await.unwrap();
        capture_restart_interruptions(&db).await.unwrap();
        assert_eq!(running_interrupted_by_restart(&db, now, |_| false).await.unwrap(), vec!["m332"]);
        assert!(claim_restart(&db, "m332", "root-m332").await.unwrap().is_some());
        let status: String = sqlx::query_scalar("SELECT status FROM permission_intents WHERE intent_id='old-approval'")
            .fetch_one(&db).await.unwrap();
        assert_eq!(status, "channel_closed", "the old prompt must not grant authority");
    }

    /// R2：有活执行者、用户已要求停止、已经结束的会话都不在启动扫描里。
    #[tokio::test]
    async fn restart_skips_live_executors_stops_and_finished_sessions() {
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql(
            "INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES
               ('live','s','/s','m',1,1,'thin'),
               ('stopped','s','/s','m',1,1,'thin'),
               ('finished','s','/s','m',1,1,'thin');",
        )
        .execute(&db)
        .await
        .unwrap();
        for session_id in ["live", "stopped", "finished"] {
            let mut state = crate::agent::thin_state::ThinState::running();
            state.updated_at = 1000;
            let state = if session_id == "finished" {
                crate::agent::thin_state::ThinState::ended("最终回答已完成", "")
            } else {
                state
            };
            crate::agent::thin_state::save(&db, session_id, &state)
                .await
                .unwrap();
        }
        sqlx::query("INSERT INTO chat_session_cancel_intents(session_id,status,requested_at,updated_at) VALUES ('stopped','requested',900,900)")
            .execute(&db)
            .await
            .unwrap();
        let selected = running_interrupted_by_restart(&db, 10_000_000, |id| id == "live")
            .await
            .unwrap();
        assert!(selected.is_empty(), "不该接管：{selected:?}");
    }

    #[tokio::test]
    async fn startup_tools_preserve_live_receipts_and_settle_only_interrupted_attempts() {
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql(r#"
            INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at)
               VALUES ('mixed','fixture','/synthetic','m',1,1),('stopping','fixture','/synthetic','m',1,1),
                      ('dead','fixture','/synthetic','m',1,1);
            INSERT INTO messages(id,session_id,role,content,created_at)
               VALUES ('a','mixed','assistant','',1),('b','stopping','assistant','',1),('c','dead','assistant','',1);
            INSERT INTO chat_run_controls(run_instance_id,session_id,status,created_process_instance,created_at,updated_at,settled_at,cancel_requested_at)
               VALUES ('old','mixed','completed','old-process',1,1,1,NULL),
                      ('live','mixed','active','current',2,2,NULL,NULL),
                      ('stop','stopping','cancel_requested','current',2,2,NULL,2),
                      ('orphan','dead','active','2147483647:unknown-process-start',1,1,NULL,NULL);
            INSERT INTO tool_calls(id,message_id,tool_name,arguments,status,created_at,metadata)
               VALUES ('1','a','old_tool','{}','waiting',1,'{"write_owner":{"run":"old","attempt":"1"}}'),
                      ('2','a','live_tool','{}','pending',2,'{"write_owner":{"run":"live","attempt":"2"}}'),
                      ('3','b','stop_tool','{}','running',3,'{"write_owner":{"run":"stop","attempt":"3"}}'),
                      ('4','c','orphan_tool','{}','approved',4,'{"write_owner":{"run":"orphan","attempt":"4"}}'),
                      ('5','c','legacy_tool','{}','running',5,NULL),
                      ('6','a','unbound','{}','pending',6,NULL);
        "#).execute(&db).await.unwrap();
        sqlx::query("UPDATE chat_run_controls SET created_process_instance=? WHERE created_process_instance='current'")
            .bind(crate::agent::objective::current_process_instance()).execute(&db).await.unwrap();

        let marked = reconcile_interrupted_tool_calls_on_startup(&db).await.unwrap();
        let states: Vec<String> = sqlx::query_scalar("SELECT status FROM tool_calls ORDER BY id")
            .fetch_all(&db).await.unwrap();
        assert_eq!(states, ["error", "pending", "running", "error", "error", "pending"]);
        assert_eq!(marked, 3);
        let notices: Vec<(String, String)> = sqlx::query_as(
            "SELECT session_id,content FROM messages WHERE completion_state='turn_notice' ORDER BY session_id")
            .fetch_all(&db).await.unwrap();
        assert_eq!(notices, vec![
            ("dead".into(), crate::commands::chat::interrupted_step_text("legacy_tool")),
            ("mixed".into(), crate::commands::chat::interrupted_step_text("old_tool")),
        ]);
        assert_eq!(reconcile_interrupted_tool_calls_on_startup(&db).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn startup_tools_rollback_status_and_marker_if_notice_fails_then_retry_once() {
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql("
            INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at)
               VALUES ('retry','fixture','/synthetic','m',1,1);
            INSERT INTO messages(id,session_id,role,content,created_at)
               VALUES ('a','retry','assistant','',1);
            INSERT INTO tool_calls(id,message_id,tool_name,arguments,status,created_at)
               VALUES ('1','a','read_file','{}','pending',1);
            CREATE TRIGGER fail_notice BEFORE INSERT ON messages
              WHEN NEW.completion_state='turn_notice' BEGIN SELECT RAISE(ABORT, 'synthetic failure'); END;
        ").execute(&db).await.unwrap();
        let error = reconcile_interrupted_tool_calls_on_startup(&db).await.unwrap_err();
        assert!(error.to_string().contains("synthetic failure"));
        let before: (String, Option<String>, i64) = sqlx::query_as(
            "SELECT status,error,(SELECT COUNT(*) FROM gate_events) FROM tool_calls WHERE id='1'")
            .fetch_one(&db).await.unwrap();
        assert_eq!(before, ("pending".into(), None, 0));
        sqlx::query("DROP TRIGGER fail_notice").execute(&db).await.unwrap();
        assert_eq!(reconcile_interrupted_tool_calls_on_startup(&db).await.unwrap(), 1);
        assert_eq!(reconcile_interrupted_tool_calls_on_startup(&db).await.unwrap(), 0);
        sqlx::query("INSERT INTO tool_calls(id,message_id,tool_name,arguments,status,created_at)
                     VALUES ('2','a','read_file','{}','pending',2)").execute(&db).await.unwrap();
        assert_eq!(reconcile_interrupted_tool_calls_on_startup(&db).await.unwrap(), 1);
        let after: (i64,i64,i64) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM tool_calls WHERE status='error'),
                    (SELECT COUNT(*) FROM gate_events WHERE kind='notice_marker'),
                    (SELECT COUNT(*) FROM messages WHERE completion_state='turn_notice')")
            .fetch_one(&db).await.unwrap();
        assert_eq!(after, (2,1,1));
    }

    #[tokio::test]
    async fn m293_startup_settles_interrupted_tools_even_when_session_already_ended() {
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql(
            "INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode)
               VALUES ('ended','ended','/synthetic','m',1,1,'thin');
             INSERT INTO messages(id,session_id,role,content,created_at)
               VALUES ('m','ended','assistant','',1);
             INSERT INTO tool_calls(id,message_id,tool_name,arguments,status,created_at)
               VALUES ('tool','m','bash','{\"command\":\"sleep 120\"}','running',1);
             INSERT INTO thin_session_state(session_id,state,reason,updated_at)
               VALUES ('ended','ended','cancelled：用户已停止会话',2);",
        )
        .execute(&db)
        .await
        .unwrap();

        assert_eq!(reconcile_interrupted_tool_calls_on_startup(&db).await.unwrap(), 1);
        assert_eq!(reconcile_interrupted_tool_calls_on_startup(&db).await.unwrap(), 0);
        let (status, error): (String, Option<String>) =
            sqlx::query_as("SELECT status,error FROM tool_calls WHERE id='tool'")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(status, "error");
        assert!(error.unwrap_or_default().contains("中断，结果未知"));
        let notices: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM messages WHERE session_id='ended'
             AND role='system' AND completion_state='turn_notice'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(notices, 1, "startup interruption notice must be visible and idempotent");
        let text: String = sqlx::query_scalar("SELECT content FROM messages WHERE completion_state='turn_notice'").fetch_one(&db).await.unwrap();
        assert!(text.contains("结果未知") && !text.contains("自动继续"), "ended session announced an unstarted resume");
    }

    /// R2：重启后不可能再拿到真实结果的工具调用必须写成「中断，结果未知」，
    /// 而不是一直挂在 `pending` 上让界面显示“正在执行”。
    #[tokio::test]
    async fn restart_marks_pending_tool_calls_as_interrupted() {
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql(
            "INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode)
               VALUES ('s','s','/s','m',1,1,'thin');
             INSERT INTO messages(id,session_id,role,content,created_at)
               VALUES ('m','s','assistant','准备执行',1);
             INSERT INTO tool_calls(id,message_id,tool_name,arguments,status,created_at) VALUES
               ('pending','m','bash','{\"command\":\"sleep 60; echo LIVENESS-DONE\"}','pending',1),
               ('running','m','bash','{\"command\":\"sleep 60\"}','running',2),
               ('waiting','m','bash','{\"command\":\"sleep 60\"}','waiting',3),
               ('done','m','bash','{\"command\":\"pwd\"}','done',4);",
        )
        .execute(&db)
        .await
        .unwrap();
        assert_eq!(mark_interrupted_tool_calls(&db, "s").await.unwrap(), 3);
        let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
            "SELECT id, status, error FROM tool_calls WHERE id IN ('pending','running','waiting') ORDER BY id",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(rows.len(), 3);
        for (id, status, error) in rows {
            assert_eq!(status, "error", "{id} 工具必须进入明确终态");
            assert!(
                error.unwrap_or_default().contains("中断，结果未知"),
                "{id} 工具必须显式标成中断、结果未知"
            );
        }
        let done: String = sqlx::query_scalar("SELECT status FROM tool_calls WHERE id='done'")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(done, "done", "已有结果的调用不得被改写");
    }

    /// R1：终态目标不关闭 thin 的活跃回合（启动收敛形态 2 必须跳过 thin）。
    #[tokio::test]
    async fn reconcile_never_closes_a_thin_turn_because_its_objective_is_terminal() {
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('session-thin-live','t','/t','m',1,1,'thin')")
            .execute(&db)
            .await
            .unwrap();
        crate::agent::thin_state::save(&db, "session-thin-live", &crate::agent::thin_state::ThinState::running())
            .await
            .unwrap();
        let store = crate::agent::objective::ObjectiveStore::new(db.clone());
        let objective = store
            .create(crate::agent::objective::CreateObjective {
                id: "objective-thin-live".into(),
                kind: crate::agent::objective::ObjectiveKind::Informational,
                session_id: Some("session-thin-live".into()),
                root_turn_id: Some("turn-thin-live".into()),
                domain: crate::agent::objective::RecoveryDomain::Chat,
                requested_acceptance: "informational_answer".into(),
                created_surface: "test".into(),
            })
            .await
            .unwrap();
        sqlx::query("UPDATE objectives SET status='legacy_orphan', completed_at=1 WHERE id=?")
            .bind(&objective.id)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at,objective_id) VALUES ('turn-thin-live','session-thin-live','running','active',1,2,?)")
            .bind(&objective.id)
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(store.reconcile_stale_chat_turns().await.unwrap(), 0);
        let terminal: Option<String> = sqlx::query_scalar(
            "SELECT terminal_reason FROM chat_turn_state WHERE root_turn_id='turn-thin-live'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert!(
            terminal.is_none(),
            "thin 回合不能被 legacy 目标终态关闭：{terminal:?}"
        );
    }
}
