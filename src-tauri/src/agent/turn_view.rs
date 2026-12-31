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

async fn reset_still_current(
    db: &SqlitePool,
    session: &str,
    at: i64,
    active: &crate::ChatCancelMap,
    scheduled_run: Option<&str>,
) -> bool {
    // A short cooldown can expire before the settling run drops its slot.
    // Subscribe under the admission lock, then wait without holding that lock.
    let owner = {
        let runs = active.lock().await;
        if let Some(run) = runs.get(session) {
            if scheduled_run != Some(run.run_instance_id.as_str()) {
                return false;
            }
            Some((run.released.subscribe(), run.cancel.clone()))
        } else {
            None
        }
    };
    if let Some((mut released, cancel)) = owner {
        if released.wait_for(|done| *done).await.is_err()
            || cancel.load(std::sync::atomic::Ordering::SeqCst)
            || active.lock().await.contains_key(session)
        {
            return false;
        }
    }
    matches!(super::usage_windows::model_wait::load(db, session).await,
        Ok(Some(wait)) if wait.resume_at_ms == Some(at))
}

// Keep the desktop resume runner out of the Windows unit-test executable's
// link graph; its WebView imports require the desktop application loader.
#[cfg(not(test))]
pub(crate) fn schedule_model_reset(session: &str, at: i64) {
    let Some(app) = APP.get().cloned() else { return; };
    let delay = at.saturating_sub(now());
    let scheduled = crate::session_executor_run(session);
    let session = session.to_owned();
    tauri::async_runtime::spawn(async move {
        use tauri::Manager;
        if delay > 0 { tokio::time::sleep(std::time::Duration::from_millis(delay as u64)).await; }
        let db = app.state::<crate::AppState>().db.read().await.clone();
        let active = app.state::<crate::AppState>().chat_cancels.clone();
        if !reset_still_current(&db, &session, at, &active, scheduled.as_deref()).await {
            return;
        }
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

fn live_view(session: &str) -> Option<TurnView> {
    crate::session_executor_view(session)
        .map(|view| view.lock().unwrap_or_else(|e| e.into_inner()).clone())
}

fn stored_view(
    state: super::thin_state::SessionState,
    started_at: i64,
    detail: Option<String>,
    model: Option<(String, Option<i64>)>,
) -> TurnView {
    use super::thin_state::SessionState;
    match state {
        SessionState::WaitingWake | SessionState::Running => {
            if let Some((reason, until)) = model {
                TurnView::model_wait(reason, until, started_at)
            } else if state == SessionState::Running {
                TurnView::ended("")
            } else {
                TurnView::Waiting(Wait {
                    on: detail.unwrap_or_else(|| "等待唤醒".into()),
                    actor: Actor::System, until: None, started_at, kind: None,
                })
            }
        }
        SessionState::WaitingUser => TurnView::Waiting(Wait {
            on: detail.unwrap_or_else(|| "等待你的回复".into()),
            actor: Actor::User, until: None, started_at, kind: None,
        }),
        SessionState::Ended => TurnView::ended(detail.unwrap_or_default()),
    }
}

pub(crate) async fn read(db: &SqlitePool, session: &str) -> sqlx::Result<TurnView> {
    use super::thin_state::{self, SessionState};
    if let Some(view) = live_view(session) {
        return Ok(view);
    }
    let fallback = if let Some(thin) = thin_state::load(db, session).await? {
        let model = if matches!(thin.state, SessionState::WaitingWake | SessionState::Running) {
            super::usage_windows::model_wait::load(db, session).await?
                .map(|w| (super::failover::plain_model_wait(&w.reason), w.resume_at_ms))
        } else { None };
        let detail = match thin.state {
            SessionState::WaitingWake => thin.waiting_for.or(thin.reason),
            SessionState::WaitingUser => thin.question.or(thin.reason),
            _ => thin.reason,
        };
        stored_view(thin.state, thin.updated_at, detail, model)
    } else {
        TurnView::ended("")
    };
    // A new admission wins over a terminal row belonging to its predecessor.
    Ok(live_view(session).unwrap_or(fallback))
}

async fn read_status_items(
    db: &SqlitePool,
    ids: &[String],
) -> sqlx::Result<Vec<(String, serde_json::Value)>> {
    use super::thin_state::SessionState;
    use serde_json::json;
    use sqlx::Row;

    let rows = sqlx::query(&format!(
        "WITH requested AS (SELECT value AS id,min(key) AS position FROM json_each(?) GROUP BY value),
              visible AS (SELECT id FROM ({}))
         SELECT r.id,s.id IS NOT NULL AS present,t.state,t.updated_at,w.session_id IS NOT NULL AS model,w.resume_at_ms
         FROM requested r LEFT JOIN visible s ON s.id=r.id
         LEFT JOIN thin_session_state t ON t.session_id=s.id
         LEFT JOIN model_availability_waits w ON w.session_id=s.id
         ORDER BY r.position",
        crate::commands::session::LIST_SESSIONS_SQL,
    ))
    .bind(sqlx::types::Json(ids))
    .fetch_all(db)
    .await?;
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        let session: String = row.try_get("id")?;
        if !row.try_get::<bool, _>("present")? {
            let item = json!({"session_id": &session, "status": "not_found"});
            items.push((session, item));
            continue;
        }
        let state = row.try_get::<Option<&str>, _>("state")?.and_then(SessionState::parse);
        let view = if let Some(live) = live_view(&session) {
            live
        } else if let Some(state) = state {
            let model = row.try_get::<bool, _>("model")?;
            if state == SessionState::Running && !model {
                let item = json!({"session_id": &session, "status": "unknown"});
                items.push((session, item));
                continue;
            }
            let wait = if model { Some((String::new(), row.try_get("resume_at_ms")?)) } else { None };
            stored_view(state, row.try_get("updated_at")?, None, wait)
        } else {
            let item = json!({"session_id": &session, "status": "unknown"});
            items.push((session, item));
            continue;
        };
        let item = match view {
            TurnView::Running { started_at, .. } => {
                json!({"session_id": &session, "status": "running", "started_at": started_at})
            }
            TurnView::Waiting(wait) => json!({
                "session_id": &session,
                "status": "waiting",
                "actor": wait.actor,
                "until": wait.until,
                "kind": wait.kind,
                "started_at": wait.started_at
            }),
            TurnView::Ended { .. } => json!({"session_id": &session, "status": "ended"}),
        };
        items.push((session, item));
    }
    Ok(items)
}

/// A single SQLite read for the requested visible sessions, followed by the
/// current executor overlay. Never infer event continuity or deletion from a
/// missing row. The scheduler gets no message, path, tool text or wait reason.
pub(crate) async fn status_batch(db: &SqlitePool, ids: &[String]) -> sqlx::Result<serde_json::Value> {
    let items: Vec<serde_json::Value> = read_status_items(db, ids)
        .await?
        .into_iter()
        .map(|(_, item)| item)
        .collect();
    Ok(serde_json::json!({"mode": "snapshot", "items": items}))
}

#[cfg(any(unix, test))]
const STATUS_DELTA_RETENTION_CAPACITY: usize = 128;

#[cfg(any(unix, test))]
struct RetainedStatusSnapshot {
    cursor: String,
    session_ids: Vec<String>,
    items: Vec<serde_json::Value>,
}

/// Bounded in-memory retention store for incremental batch status cursors.
///
/// Each process boot starts with a fresh `boot_epoch`, so any cursor from a
/// previous process or evicted past the retention window forces an explicit
/// authoritative `snapshot` response (`resnapshot_reason: "cursor_expired"`).
/// Diffing canonical item snapshots catches same-millisecond transitions,
/// live-executor overlays, visibility-window misses, and deleted sessions
/// without relying on monotonically increasing timestamps.
#[cfg(any(unix, test))]
pub(crate) struct StatusDeltaStore {
    boot_epoch: String,
    next_seq: u64,
    capacity: usize,
    entries: std::collections::VecDeque<RetainedStatusSnapshot>,
}

#[cfg(any(unix, test))]
impl StatusDeltaStore {
    pub(crate) fn new(boot_epoch: impl Into<String>, capacity: usize) -> Self {
        Self {
            boot_epoch: boot_epoch.into(),
            next_seq: 0,
            capacity: capacity.max(1),
            entries: std::collections::VecDeque::new(),
        }
    }

    fn fresh_epoch() -> String {
        let epoch = uuid::Uuid::new_v4().simple().to_string();
        epoch[..12].to_owned()
    }

    fn reset_fail_closed(&mut self) {
        self.boot_epoch = Self::fresh_epoch();
        self.next_seq = 0;
        self.entries.clear();
    }

    fn record_snapshot(
        &mut self,
        session_ids: Vec<String>,
        items: Vec<serde_json::Value>,
    ) -> String {
        match self.next_seq.checked_add(1) {
            Some(next) => self.next_seq = next,
            None => {
                // Fail closed on sequence wrap: rotate epoch and drop old
                // baselines so no two snapshots can ever share a cursor token.
                self.reset_fail_closed();
                self.next_seq = 1;
            }
        }
        let cursor = format!("{}-{}", self.boot_epoch, self.next_seq);
        while self.entries.len() >= self.capacity {
            self.entries.pop_front();
        }
        self.entries.push_back(RetainedStatusSnapshot {
            cursor: cursor.clone(),
            session_ids,
            items,
        });
        cursor
    }

    pub(crate) fn diff(
        &mut self,
        current: Vec<(String, serde_json::Value)>,
        cursor: Option<&str>,
    ) -> serde_json::Value {
        let mut session_ids = Vec::with_capacity(current.len());
        let mut items = Vec::with_capacity(current.len());
        for (id, item) in current {
            session_ids.push(id);
            items.push(item);
        }

        let Some(req_cursor) = cursor else {
            let next_cursor = self.record_snapshot(session_ids, items.clone());
            return serde_json::json!({
                "mode": "snapshot",
                "resnapshot_reason": "initial",
                "cursor": next_cursor,
                "items": items
            });
        };

        let Some(pos) = self.entries.iter().position(|e| e.cursor == req_cursor) else {
            let next_cursor = self.record_snapshot(session_ids, items.clone());
            return serde_json::json!({
                "mode": "snapshot",
                "resnapshot_reason": "cursor_expired",
                "cursor": next_cursor,
                "items": items
            });
        };

        if self.entries[pos].session_ids != session_ids {
            let next_cursor = self.record_snapshot(session_ids, items.clone());
            return serde_json::json!({
                "mode": "snapshot",
                "resnapshot_reason": "session_set_changed",
                "cursor": next_cursor,
                "items": items
            });
        }

        let changed: Vec<serde_json::Value> = items
            .iter()
            .zip(self.entries[pos].items.iter())
            .filter(|(now, prev)| now != prev)
            .map(|(now, _)| now.clone())
            .collect();

        if changed.is_empty() {
            // Refresh recency without churning the retention ring.
            if let Some(entry) = self.entries.remove(pos) {
                self.entries.push_back(entry);
            }
            return serde_json::json!({
                "mode": "delta",
                "cursor": req_cursor,
                "changed": []
            });
        }

        // Retain the previous baseline so a consumer retrying after a pre-ack
        // crash still receives an idempotent delta (or resnapshot if evicted).
        let next_cursor = self.record_snapshot(session_ids, items);
        serde_json::json!({
            "mode": "delta",
            "cursor": next_cursor,
            "changed": changed
        })
    }

    #[cfg(test)]
    pub(crate) fn set_next_seq_for_test(&mut self, next_seq: u64) {
        self.next_seq = next_seq;
    }
}

#[cfg(any(unix, test))]
static STATUS_DELTA_STORE: std::sync::LazyLock<std::sync::Mutex<StatusDeltaStore>> =
    std::sync::LazyLock::new(|| {
        std::sync::Mutex::new(StatusDeltaStore::new(
            StatusDeltaStore::fresh_epoch(),
            STATUS_DELTA_RETENTION_CAPACITY,
        ))
    });

#[cfg(test)]
pub(crate) async fn status_delta_with_store(
    db: &SqlitePool,
    ids: &[String],
    cursor: Option<&str>,
    store: &mut StatusDeltaStore,
) -> sqlx::Result<serde_json::Value> {
    let current = read_status_items(db, ids).await?;
    Ok(store.diff(current, cursor))
}

#[cfg(any(unix, test))]
pub(crate) async fn status_delta(
    db: &SqlitePool,
    ids: &[String],
    cursor: Option<&str>,
) -> sqlx::Result<serde_json::Value> {
    let current = read_status_items(db, ids).await?;
    let mut store = match STATUS_DELTA_STORE.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            let mut guard = poisoned.into_inner();
            // Fail closed on lock poison: rotate epoch & clear retained state so
            // callers resnapshot from authoritative storage instead of diffing
            // against potentially inconsistent in-memory baselines.
            guard.reset_fail_closed();
            STATUS_DELTA_STORE.clear_poison();
            guard
        }
    };
    Ok(store.diff(current, cursor))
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
    async fn dot044_due_reset_waits_for_the_settling_executor() {
        use super::super::{thin_restart::ResumeOrigin, usage_windows::model_wait};
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        let session = "dot044-deadline";
        let at = 90_000;
        let active = crate::ChatCancelMap::default();
        let control = std::sync::Arc::new(crate::ChatRunControl::pending());
        crate::register_session_executor(session, &control);
        active.lock().await.insert(session.into(), control.clone());
        super::super::thin_state::ensure(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_session_state(session_id,state,wake_source,updated_at)
                     VALUES (?,'waiting_wake','model-availability',1)").bind(session).execute(&db).await.unwrap();
        model_wait::record(&db, session, "synthetic busy route", Some(at)).await.unwrap();
        let origin = ResumeOrigin::ModelAvailability;
        let busy = |id: &str| crate::session_executor_alive(id) != Some(false);
        assert!(origin.candidates(&db, at, busy).await.unwrap().is_empty());

        // A single timer expires while its owner is still tearing down. Keep that
        // same future across release, without a second scan or a process restart.
        let scheduled = crate::session_executor_run(session);
        let due = async {
            if reset_still_current(&db, session, at, &active, scheduled.as_deref()).await {
                origin.candidates(&db, at, busy).await.unwrap()
            } else {
                Vec::new()
            }
        };
        tokio::pin!(due);
        assert!(futures_util::poll!(&mut due).is_pending());
        assert_eq!(control.released.receiver_count(), 1);
        active.lock().await.remove(session);
        crate::unregister_session_executor(session, &control);
        crate::unregister_session_executor(session, &control);
        let recovered = tokio::time::timeout(std::time::Duration::from_secs(2), due).await.unwrap();
        assert_eq!(recovered, [session]);
        assert_eq!(model_wait::load(&db, session).await.unwrap().unwrap().attempts, 1);
    }

    #[tokio::test]
    async fn dot044_timer_rechecks_owner_deadline_and_cancel_after_release() {
        use super::super::usage_windows::model_wait;
        use std::sync::Arc;
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        let active = crate::ChatCancelMap::default();
        for mode in ["already_released", "successor", "cancel", "renewed"] {
            let session = format!("dot044-{mode}");
            let run = Arc::new(crate::ChatRunControl::pending());
            crate::register_session_executor(&session, &run);
            active.lock().await.insert(session.clone(), run.clone());
            model_wait::record(&db, &session, "fixture", Some(99)).await.unwrap();
            let scheduled = crate::session_executor_run(&session);
            let timer = || reset_still_current(&db, &session, 99, &active, scheduled.as_deref());
            let mut pending = Box::pin(timer());
            if mode != "already_released" {
                assert!(futures_util::poll!(&mut pending).is_pending());
                assert_eq!(run.released.receiver_count(), 1);
            }
            if mode == "cancel" {
                run.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
            } else if mode == "renewed" {
                model_wait::record(&db, &session, "new wait", Some(100)).await.unwrap();
            }
            active.lock().await.remove(&session);
            crate::unregister_session_executor(&session, &run);
            let successor = Arc::new(crate::ChatRunControl::pending());
            if mode == "successor" {
                crate::register_session_executor(&session, &successor);
                active.lock().await.insert(session.clone(), successor.clone());
                crate::unregister_session_executor(&session, &run);
                assert!(!timer().await);
                assert!(!*successor.released.borrow());
            }
            assert_eq!(pending.await, mode == "already_released", "{mode}");
            if mode == "successor" {
                active.lock().await.remove(&session);
                crate::unregister_session_executor(&session, &successor);
            }
        }
    }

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
