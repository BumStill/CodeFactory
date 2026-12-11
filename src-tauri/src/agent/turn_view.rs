// SPDX-License-Identifier: Apache-2.0
//! Live chat view. Transcript and legacy objective projections are not owners.
use serde::Serialize;
use sqlx::SqlitePool;
use tauri::{AppHandle, Emitter};

static APP: std::sync::OnceLock<AppHandle> = std::sync::OnceLock::new();

pub(crate) fn install(app: AppHandle) {
    let _ = APP.set(app);
}

pub(crate) fn changed(session: &str) {
    if let Some(app) = APP.get() {
        let _ = app.emit(&format!("turn-view:{session}"), ());
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TurnView {
    Running { detail: String, started_at: i64 },
    Waiting(Wait),
    Ended { reason: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Actor {
    System,
    User,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Wait {
    on: String,
    actor: Actor,
    until: Option<i64>,
    started_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<&'static str>,
}

impl TurnView {
    pub(crate) fn running(detail: impl Into<String>) -> Self {
        Self::Running { detail: detail.into(), started_at: now() }
    }

    pub(crate) fn waiting(on: String, actor: Actor, until: i64, started_at: i64) -> Option<Self> {
        (!on.trim().is_empty() && until > started_at).then_some(Self::Waiting(Wait {
            on, actor, until: Some(until), started_at, kind: None,
        }))
    }

    pub(crate) fn model_wait(on: String, until: Option<i64>, started_at: i64) -> Self {
        Self::Waiting(Wait { on, actor: if until.is_some() { Actor::System } else { Actor::User }, until, started_at, kind: Some("model") })
    }

    fn ended(reason: impl Into<String>) -> Self {
        Self::Ended { reason: reason.into() }
    }
}

pub(crate) fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

// Keep the desktop resume runner out of the Windows unit-test executable's
// link graph; its WebView imports require the desktop application loader.
#[cfg(not(test))]
pub(crate) fn schedule_model_reset(session: &str, at: i64) {
    let Some(app) = APP.get().cloned() else { return; };
    let delay = at.saturating_sub(now());
    if delay <= 0 { return; }
    let session = session.to_owned();
    tauri::async_runtime::spawn(async move {
        use tauri::Manager;
        tokio::time::sleep(std::time::Duration::from_millis(delay as u64)).await;
        let db = app.state::<crate::AppState>().db.read().await.clone();
        if !matches!(super::usage_windows::model_wait::load(&db, &session).await, Ok(Some(wait)) if wait.resume_at_ms == Some(at)) { return; }
        if let Err(error) = crate::commands::chat::resume_thin_running_session(app, session.clone(), super::thin_restart::ResumeOrigin::ModelAvailability).await {
            tracing::warn!(%session, %error, "model reset continuation failed");
        }
    });
}

pub(crate) fn progress(session: &str, next: TurnView) {
    if let Some(current) = crate::session_executor_view(session) {
        let mut view = current.lock().unwrap_or_else(|e| e.into_inner());
        if matches!((&*view, &next), (TurnView::Running { detail: a, .. }, TurnView::Running { detail: b, .. }) if a == b) {
            return;
        }
        *view = next;
        drop(view);
        changed(session);
    }
}

pub(crate) fn observe_event(session: &str, event: &crate::openrouter::types::StreamEvent) {
    use crate::openrouter::types::StreamEvent;
    let started = now();
    let next = match event {
        StreamEvent::PermissionRequest { tool_name, args, expires_at, .. } => {
            let action = args.get("command").and_then(|value| value.as_str()).unwrap_or(tool_name);
            let summary = crate::trajectory::redact_text(action, 180);
            TurnView::waiting(format!("等你批准：{summary}"), Actor::User, *expires_at, started)
        }
        StreamEvent::ToolCallStart { name, .. } => Some(TurnView::running(format!("正在执行工具：{name}"))),
        StreamEvent::ToolResult { .. } => Some(TurnView::running("正在处理工具结果")),
        StreamEvent::TransportRetry { reason, delay_ms, attempt, .. } if *attempt > 0 => {
            TurnView::waiting(format!("自动重试：{reason}"), Actor::System, started.saturating_add(i64::try_from(*delay_ms).unwrap_or(i64::MAX)), started)
        }
        StreamEvent::Done { .. } => Some(TurnView::running("正在整理本轮结果")),
        _ => None,
    };
    if let Some(next) = next { progress(session, next); }
}

pub(crate) async fn read(db: &SqlitePool, session: &str) -> sqlx::Result<TurnView> {
    use super::thin_state::{self, SessionState};
    // Read the live executor after the durable query, so a new admission wins
    // over a terminal snapshot belonging to its predecessor.
    if let Some(view) = crate::session_executor_view(session) {
        return Ok(view.lock().unwrap_or_else(|e| e.into_inner()).clone());
    }
    let thin = thin_state::load(db, session).await?;
    let fallback = match thin {
        Some(thin) if thin.state == SessionState::WaitingWake || thin.state == SessionState::Running => {
            if let Some(wait) = super::usage_windows::model_wait::load(db, session).await? {
                TurnView::model_wait(super::failover::plain_model_wait(&wait.reason), wait.resume_at_ms, thin.updated_at)
            } else if thin.state == SessionState::Running {
                TurnView::ended("")
            } else {
                TurnView::Waiting(Wait {
                    on: thin.waiting_for.or(thin.reason).unwrap_or_else(|| "等待唤醒".into()),
                    actor: Actor::System, until: None, started_at: thin.updated_at, kind: None,
                })
            }
        }
        Some(thin) if thin.state == SessionState::WaitingUser => TurnView::Waiting(Wait {
            on: thin.question.or(thin.reason).unwrap_or_else(|| "等待你的回复".into()),
            actor: Actor::User, until: None, started_at: thin.updated_at, kind: None,
        }),
        Some(thin) => TurnView::ended(thin.reason.unwrap_or_default()),
        None => TurnView::ended(""),
    };
    Ok(crate::session_executor_view(session)
        .map(|view| view.lock().unwrap_or_else(|e| e.into_inner()).clone())
        .unwrap_or(fallback))
}

/// Retire old projection rows only after restart admission has had its chance.
/// The exact live root is preserved; interrupted rows never become successes.
pub(crate) async fn reconcile_legacy_projections(db: &SqlitePool) -> sqlx::Result<(i64, i64)> {
    let mut tx = crate::storage::db::begin_write(db).await?;
    let pending = "SELECT COUNT(*) FROM chat_turn_state WHERE completed_at IS NULL AND terminal_reason IS NULL";
    let before: i64 = sqlx::query_scalar(pending).fetch_one(&mut *tx).await?;
    let current_process = super::objective::current_process_instance();
    sqlx::query("UPDATE chat_turn_state AS turn
        SET phase='settled', revision=revision+1, completed_at=?, updated_at=?, waiting_reason=NULL,
            status=CASE WHEN thin.reason LIKE 'cancelled%' THEN 'cancelled'
                        WHEN thin.failure_signature IS NOT NULL OR thin.consecutive_failures > 0 THEN 'failed'
                        WHEN thin.state='ended' AND thin.reason='任务已结束' THEN 'completed'
                        ELSE 'interrupted' END,
            terminal_reason=CASE WHEN thin.state='ended' THEN COALESCE(thin.reason,'会话已结束')
                                 ELSE '上一次执行已中断，已保留会话记录' END
        FROM sessions session LEFT JOIN thin_session_state thin ON thin.session_id=session.id
        WHERE turn.session_id=session.id AND turn.completed_at IS NULL AND turn.terminal_reason IS NULL
          AND (thin.state='ended' OR (NOT EXISTS (
            SELECT 1 FROM chat_run_controls run WHERE run.session_id=turn.session_id AND run.root_turn_id=turn.root_turn_id
              AND run.created_process_instance=? AND run.status IN ('active','cancel_requested')
          ) AND NOT EXISTS (SELECT 1 FROM thin_restart_interruptions i WHERE i.root_turn_id=turn.root_turn_id)
            AND NOT EXISTS (SELECT 1 FROM model_availability_waits wait WHERE wait.session_id=turn.session_id)))")
        .bind(now()).bind(now()).bind(current_process).execute(&mut *tx).await?;
    let after = sqlx::query_scalar(pending).fetch_one(&mut *tx).await?;
    tx.commit().await?;
    Ok((before, after))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stale_projection_does_not_resurrect_and_reconciliation_is_idempotent() {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql("CREATE TABLE sessions(id TEXT PRIMARY KEY);
            INSERT INTO sessions VALUES ('ended'), ('crashed');
            CREATE TABLE chat_turn_state(root_turn_id TEXT,session_id TEXT,phase TEXT,status TEXT,revision INTEGER,completed_at INTEGER,updated_at INTEGER,waiting_reason TEXT,terminal_reason TEXT);
            INSERT INTO chat_turn_state VALUES ('a','ended','working','active',1,NULL,1,NULL,NULL), ('b','crashed','working','active',1,NULL,1,NULL,NULL);
            CREATE TABLE chat_run_controls(session_id TEXT,root_turn_id TEXT,created_process_instance TEXT,status TEXT);
            INSERT INTO chat_run_controls VALUES ('crashed','b','previous-process','active');
            CREATE TABLE thin_restart_interruptions(root_turn_id TEXT);").execute(&db).await.unwrap();
        super::super::usage_windows::model_wait::ensure(&db).await.unwrap();
        super::super::thin_state::ensure(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_session_state(session_id,state,reason,updated_at) VALUES ('ended','ended','任务已结束',1), ('crashed','running',NULL,1)").execute(&db).await.unwrap();
        assert_eq!(read(&db, "ended").await.unwrap(), TurnView::ended("任务已结束"));
        assert_eq!(read(&db, "crashed").await.unwrap(), TurnView::ended(""), "an unverified owner string cannot prove interruption");
        assert_eq!(reconcile_legacy_projections(&db).await.unwrap(), (2, 0));
        assert_eq!(reconcile_legacy_projections(&db).await.unwrap(), (0, 0));
        let statuses: Vec<String> = sqlx::query_scalar("SELECT status FROM chat_turn_state ORDER BY root_turn_id").fetch_all(&db).await.unwrap();
        assert_eq!(statuses, ["completed", "interrupted"]);
    }

    #[test]
    fn waiting_requires_an_object_owner_and_future_deadline() {
        assert!(TurnView::waiting(" ".into(), Actor::User, 3, 1).is_none());
        assert!(TurnView::waiting("git push".into(), Actor::User, 1, 1).is_none());
        let view = TurnView::waiting("等你批准：git push".into(), Actor::User, 3000, 1000).unwrap();
        assert_eq!(serde_json::to_value(view).unwrap(), serde_json::json!({
            "status": "waiting", "on": "等你批准：git push", "actor": "user", "until": 3000, "started_at": 1000
        }));
    }
}
