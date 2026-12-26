// SPDX-License-Identifier: Apache-2.0
use chrono::Utc;
use serde::Serialize;
use std::collections::HashSet;
use tauri::{AppHandle, Emitter, State};
use uuid::Uuid;

use crate::errors::AppError;
use crate::session_title::{
    PLACEHOLDER_TITLE, SESSION_TITLE_UPDATED_EVENT, TITLE_SOURCE_MANUAL, TITLE_SOURCE_PLACEHOLDER,
};
use crate::storage::{Message, Session};
use crate::AppState;

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct SessionListItem {
    #[serde(flatten)]
    #[sqlx(flatten)]
    session: Session,
    /// Durable activity survives a WebView/App reload, unlike the frontend's
    /// per-session streaming bucket.
    is_running: bool,
    #[sqlx(skip)]
    sidebar_receipt: Option<sidebar::Receipt>,
}

mod sidebar {
    //! Read-only presentation adapter. Never renew a lease or change the dispatch flag.
    use super::SessionListItem;
    use crate::agent::turn_view::{now, TurnView};
    use sqlx::SqlitePool;

    #[derive(Debug, serde::Serialize)]
    pub(super) struct Receipt {
        root_turn_id: String,
        state: &'static str,
        expires_at: i64,
    }

    #[derive(sqlx::FromRow)]
    struct Evidence {
        session_id: String,
        root_turn_id: String,
        status: String,
        run_id: Option<String>,
        approval: Option<i64>,
        owner_kind: Option<String>,
        deadline_at: Option<i64>,
        channel_alive: Option<bool>,
        lease_root: Option<String>,
    }

    // Join on the most recent user turn, not the most recently updated old turn.
    // Query once for the visible list. No message bodies or prompt arguments cross IPC.
    const QUERY: &str = "
SELECT s.id session_id, t.root_turn_id, t.status,
       (SELECT r.run_instance_id FROM chat_run_controls r
        WHERE r.session_id=s.id AND r.root_turn_id=t.root_turn_id
          AND r.status='active' ORDER BY r.created_at DESC LIMIT 1) run_id,
       (SELECT MAX(p.expires_at) FROM permission_intents p JOIN objectives o
         ON o.id=p.objective_id AND o.session_id=p.session_id AND o.revision=p.objective_revision
        WHERE p.session_id=s.id AND o.root_turn_id=t.root_turn_id AND p.status='pending'
          AND o.status IN ('active','waiting_authorization')) approval,
       l.owner_kind, l.deadline_at, l.channel_alive, l.root_turn_id lease_root
FROM sessions s JOIN chat_turn_state t ON t.session_id=s.id AND t.root_turn_id=(
    SELECT m.id FROM messages m WHERE m.session_id=s.id AND m.role='user'
    ORDER BY m.seq DESC LIMIT 1)
LEFT JOIN session_liveness_leases l ON l.session_id=s.id AND l.status='active'
WHERE s.id IN (SELECT value FROM json_each(?))";

    impl Evidence {
        fn receipt(self, at: i64, executing: bool) -> Option<Receipt> {
            // A foreground observation can survive one missed two-second refresh,
            // but never extend the actual approval/lease deadline.
            let mut expires_at = at + 4_000;
            let state = if self.status == "interrupted" {
                "interrupted"
            } else if !matches!(self.status.as_str(), "running" | "working" | "waiting" | "active") {
                return None;
            } else if let Some(end) = self.approval {
                expires_at = expires_at.min(end);
                "waiting_user"
            } else {
                if !executing || self.status == "waiting" {
                    return None;
                }
                if let Some(deadline) = self.deadline_at {
                    if self.lease_root.as_deref() != Some(self.root_turn_id.as_str())
                        || self.channel_alive == Some(false)
                        || !matches!(self.owner_kind.as_deref(), Some("model" | "tool" | "delivery" | "background_task"))
                    {
                        return None;
                    }
                    expires_at = expires_at.min(deadline);
                }
                "running"
            };
            (expires_at > at).then_some(Receipt { root_turn_id: self.root_turn_id, state, expires_at })
        }
    }

    pub(super) async fn attach(db: &SqlitePool, sessions: &mut [SessionListItem]) -> sqlx::Result<()> {
        let ids: Vec<_> = sessions.iter().map(|item| &item.session.id).collect();
        let at = now();
        let rows = sqlx::query_as::<_, Evidence>(QUERY)
            .bind(sqlx::types::Json(ids))
            .fetch_all(db).await?;
        for row in rows {
            let Some(item) = sessions.iter_mut().find(|item| item.session.id == row.session_id) else { continue };
            // A model/system wait is not an approval. A persisted active control
            // without its live process-local executor is not proof after restart.
            let executing = row.run_id.as_deref().is_some_and(crate::chat_run_executor_alive)
                && crate::session_executor_view(&row.session_id).is_some_and(|view| {
                    view.lock().is_ok_and(|v| matches!(*v, TurnView::Running { .. }))
                });
            item.sidebar_receipt = row.receipt(at, executing);
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[tokio::test]
        async fn sidebar_receipts_are_bound_to_turn_and_owner() {
            let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
            sqlx::raw_sql("CREATE TABLE sessions(id TEXT); INSERT INTO sessions VALUES('s');
            CREATE TABLE messages(id TEXT,session_id TEXT,role TEXT,seq INTEGER);
            INSERT INTO messages VALUES('old','s','user',1),('r','s','user',2);
            CREATE TABLE chat_turn_state(session_id TEXT,root_turn_id TEXT,status TEXT);
            INSERT INTO chat_turn_state VALUES('s','old','interrupted'),('s','r','running');
            CREATE TABLE objectives(id TEXT,session_id TEXT,revision INTEGER,root_turn_id TEXT,status TEXT);
            INSERT INTO objectives VALUES('o','s',2,'r','active');
            CREATE TABLE chat_run_controls(session_id TEXT,root_turn_id TEXT,status TEXT,run_instance_id TEXT,created_at INTEGER);
            INSERT INTO chat_run_controls VALUES('s','r','active','run',1);
            CREATE TABLE permission_intents(session_id TEXT,objective_id TEXT,objective_revision INTEGER,status TEXT,expires_at INTEGER);
            INSERT INTO permission_intents VALUES('s','o',1,'pending',999);
            CREATE TABLE session_liveness_leases(session_id TEXT,root_turn_id TEXT,status TEXT,owner_kind TEXT,deadline_at INTEGER,channel_alive INTEGER);
            INSERT INTO session_liveness_leases VALUES('s','r','active','model',100,1);")
                .execute(&db).await.unwrap();
            let read = || sqlx::query_as::<_, Evidence>(QUERY).bind("[\"s\"]").fetch_one(&db);
            let row = read().await.unwrap();
            assert_eq!(row.run_id.as_deref(), Some("run"));
            assert_eq!(row.receipt(90, true).unwrap().state, "running");
            assert!(read().await.unwrap().receipt(100, true).is_none());
            assert!(read().await.unwrap().receipt(90, false).is_none());
            sqlx::query("UPDATE session_liveness_leases SET root_turn_id='old'").execute(&db).await.unwrap();
            assert!(read().await.unwrap().receipt(90, true).is_none());
            sqlx::query("UPDATE permission_intents SET objective_revision=2").execute(&db).await.unwrap();
            assert_eq!(read().await.unwrap().receipt(90, true).unwrap().state, "waiting_user");
            assert!(read().await.unwrap().receipt(999, true).is_none());
            sqlx::query("UPDATE chat_turn_state SET status='interrupted' WHERE root_turn_id='r'").execute(&db).await.unwrap();
            assert_eq!(read().await.unwrap().receipt(90, false).unwrap().state, "interrupted");
            sqlx::query("UPDATE chat_turn_state SET status='completed'").execute(&db).await.unwrap();
            assert!(read().await.unwrap().receipt(90, true).is_none());
        }
    }
}

/// M130: structured session switch, never inferred from message text.
#[tauri::command]
pub async fn update_session_delivery_authorized(
    state: State<'_, AppState>, session_id: String, authorized: bool,
) -> Result<(), AppError> {
    let db = state.db.read().await.clone();
    persist_session_delivery_authorized(&db, &session_id, authorized).await
}

async fn persist_session_delivery_authorized(db: &sqlx::SqlitePool, session_id: &str, authorized: bool) -> Result<(), AppError> {
    let mut tx = db.begin().await?;
    let result = sqlx::query("UPDATE sessions SET delivery_authorized=?, delivery_ceiling=CASE WHEN ? THEN delivery_ceiling ELSE NULL END WHERE id=?")
        .bind(authorized as i64).bind(authorized).bind(session_id).execute(&mut *tx).await?;
    if result.rows_affected() != 1 {
        return Err(AppError::Other("Unknown session".into()));
    }
    if authorized {
        sqlx::query("DELETE FROM delivery_stop_fences WHERE session_id=?")
            .bind(session_id).execute(&mut *tx).await?;
        let revocations_exist: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='thin_delivery_revocations')")
            .fetch_one(&mut *tx).await?;
        if revocations_exist {
            sqlx::query("DELETE FROM thin_delivery_revocations WHERE session_id=?")
                .bind(session_id).execute(&mut *tx).await?;
        }
        // Do not treat the old PR label state as evidence against the new grant.
        sqlx::query("UPDATE thin_delivery_refs SET ceiling='pr_only' WHERE session_id=? AND ceiling LIKE 'revoked:%'")
            .bind(session_id).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(())
}

#[tauri::command]
pub async fn get_session_release_urgency(state: State<'_, AppState>, session_id: String) -> Result<String, AppError> {
    let db = state.db.read().await.clone();
    Ok(sqlx::query_scalar("SELECT release_urgency FROM sessions WHERE id=?")
        .bind(session_id).fetch_one(&db).await?)
}

/// Persist the user-owned session release policy (shared GUI/dispatch entry).
#[tauri::command]
pub async fn update_session_release_urgency(
    state: State<'_, AppState>, session_id: String, urgency: String,
) -> Result<(), AppError> {
    if !matches!(urgency.as_str(), "default" | "immediate" | "hold") {
        return Err(AppError::Other("Unsupported release urgency".into()));
    }
    let db = state.db.read().await.clone();
    let changed = sqlx::query("UPDATE sessions SET release_urgency=? WHERE id=?")
        .bind(&urgency).bind(&session_id).execute(&db).await?;
    if changed.rows_affected() != 1 { return Err(AppError::Other("Unknown session".into())); }
    Ok(())
}

fn validate_model_policy(policy: &str) -> Result<(), AppError> {
    if matches!(policy, "fixed" | "prefer" | "auto") {
        Ok(())
    } else {
        Err(AppError::Other(format!(
            "Unsupported model policy '{policy}'"
        )))
    }
}

fn validate_permission_mode(mode: &str) -> Result<(), AppError> {
    if matches!(mode, "safe" | "standard" | "trusted") {
        Ok(())
    } else {
        Err(AppError::Other(format!(
            "Unsupported permission mode '{mode}'"
        )))
    }
}

fn new_session_model_policy(settings: &crate::config::Settings) -> &str {
    match settings.default_model_policy.as_str() {
        "fixed" | "prefer" | "auto" => settings.default_model_policy.as_str(),
        _ => "prefer",
    }
}

fn resolve_new_session_model(
    settings: &crate::config::Settings,
    requested_model: &str,
) -> Option<String> {
    settings.resolve_model_for_endpoint(&settings.default_endpoint, requested_model)
}

#[cfg(test)]
pub(super) async fn materialize_session_and_first_message(
    pool: &sqlx::SqlitePool, draft_id: &str, mode: &str, cwd: &str, endpoint_id: &str,
    model_id: &str, model_policy: &str, first_message_id: &str, first_message: &str, now: i64,
) -> Result<Session, AppError> {
    materialize_with_reuse(pool, draft_id, mode, cwd, endpoint_id, model_id, model_policy,
        first_message_id, first_message, now).await.map(|(session, _)| session)
}

async fn materialize_with_reuse(
    pool: &sqlx::SqlitePool,
    draft_id: &str,
    mode: &str,
    cwd: &str,
    endpoint_id: &str,
    model_id: &str,
    model_policy: &str,
    first_message_id: &str,
    first_message: &str,
    now: i64,
) -> Result<(Session, bool), AppError> {
    if let Some(existing) = sqlx::query_as::<_, Session>("SELECT * FROM sessions WHERE id = ?")
        .bind(draft_id)
        .fetch_optional(pool)
        .await?
    {
        let persisted = sqlx::query_as::<_, (String, String, String, String)>(
            "SELECT id, session_id, role, content FROM messages WHERE id = ?",
        )
        .bind(first_message_id)
        .fetch_optional(pool)
        .await?;
        if persisted
            == Some((
                first_message_id.to_string(),
                draft_id.to_string(),
                "user".to_string(),
                first_message.to_string(),
            ))
        {
            return Ok((existing, true));
        }
        return Err(AppError::Other(
            "DRAFT_MATERIALIZATION_IDENTITY_MISMATCH: existing session does not contain the exact first user message"
                .into(),
        ));
    }

    let generated = crate::session_title::dispatch_title(draft_id, first_message);
    let source = if generated.is_some() { crate::session_title::TITLE_SOURCE_GENERATED } else { TITLE_SOURCE_PLACEHOLDER };
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO sessions
         (id, title, title_source, cwd, endpoint_id, model_id, model_policy, created_at, updated_at, kind, delivery_mode)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'thin')",
    )
    .bind(draft_id)
    .bind(generated.as_deref().unwrap_or(PLACEHOLDER_TITLE))
    .bind(source)
    .bind(cwd)
    .bind(endpoint_id)
    .bind(model_id)
    .bind(model_policy)
    .bind(now)
    .bind(now)
    .bind(mode)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO messages (id, session_id, role, content, created_at)
         VALUES (?, ?, 'user', ?, ?)",
    )
    .bind(first_message_id)
    .bind(draft_id)
    .bind(first_message)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let session = sqlx::query_as::<_, Session>("SELECT * FROM sessions WHERE id = ?")
        .bind(draft_id)
        .fetch_one(pool)
        .await?;
    Ok((session, false))
}

#[cfg(test)]
pub(super) async fn m310b_materialize_authorized_dispatch(pool: &sqlx::SqlitePool, message: &str) -> (String, String) {
    let (session, root) = dispatch_identity("synthetic-m310b-dispatch");
    materialize_session_and_first_message(pool, &session, "project", "/synthetic", "model", "model", "fixed", &root, message, chrono::Utc::now().timestamp_millis()).await.unwrap();
    persist_session_delivery_authorized(pool, &session, true).await.unwrap();
    (session, root)
}

#[cfg(test)]
#[tokio::test]
async fn m312_structured_dispatch_authorization_clears_previous_revocation() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite:{}", dir.path().join("m312.db").display());
    let db = crate::storage::db::connect_startup(&url).await.unwrap();
    let (session, _) = m310b_materialize_authorized_dispatch(&db, "synthetic original request").await;
    sqlx::query("CREATE TABLE IF NOT EXISTS thin_delivery_revocations(session_id TEXT PRIMARY KEY, pr_number INTEGER NOT NULL, revoked_at INTEGER NOT NULL, kind TEXT NOT NULL)").execute(&db).await.unwrap();
    sqlx::query("INSERT INTO thin_delivery_revocations VALUES (?,42,1,'armed_removed')").bind(&session).execute(&db).await.unwrap();
    sqlx::query("INSERT INTO thin_delivery_refs VALUES (?,'synthetic',42,'revoked:through_merge')").bind(&session).execute(&db).await.unwrap();
    persist_session_delivery_authorized(&db, &session, false).await.unwrap();

    persist_session_delivery_authorized(&db, &session, true).await.unwrap();

    assert!(crate::agent::fetch_session_delivery_authorized(&db, &session).await);
    let revoked: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM thin_delivery_revocations WHERE session_id=?").bind(&session).fetch_one(&db).await.unwrap();
    assert_eq!(revoked, 0);
    let ceiling: String = sqlx::query_scalar("SELECT ceiling FROM thin_delivery_refs WHERE session_id=?").bind(&session).fetch_one(&db).await.unwrap();
    assert!(!ceiling.starts_with("revoked:"));
}

pub(super) fn dispatch_identity(client_request_id: &str) -> (String, String) {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("codefactory-dispatch:{client_request_id}").as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let seed = &hex[..32];
    (format!("{}-{}-4{}-8{}-{}", &seed[..8], &seed[8..12], &seed[13..16], &seed[17..20], &seed[20..32]),
     format!("{}-{}-4{}-8{}-{}", &hex[32..40], &hex[40..44], &hex[45..48], &hex[49..52], &hex[52..64]))
}

/// M200/R3: a dispatch idempotency key names ONE durable session and first
/// message. Deterministic IDs make a repeated request reuse the same rows,
/// and the exact-content check in `materialize_session_and_first_message`
/// refuses a key reused for different work instead of silently deduplicating.
#[tauri::command]
pub async fn materialize_dispatch_session(
    client_request_id: String,
    cwd: Option<String>,
    model_id: String,
    first_message: String,
    subscription_only: Option<bool>,
    state: State<'_, AppState>,
) -> Result<(Session, String, bool), AppError> {
    if client_request_id.trim().is_empty() || first_message.trim().is_empty() {
        return Err(AppError::Other("client_request_id and first message must not be empty".into()));
    }
    let (draft_id, first_message_id) = dispatch_identity(&client_request_id);
    if subscription_only == Some(true) {
        if !model_id.is_empty() {
            return Err(AppError::Other("CF-DOT-001: model override forbidden".into()));
        }
        let cwd = cwd.filter(|p| !p.trim().is_empty() && std::path::Path::new(p).is_dir())
            .ok_or_else(|| AppError::Other("CF-DOT-001: project directory does not exist".into()))?;
        let settings = state.settings.read().await;
        let endpoint = settings.endpoints.get("chatgpt")
            .filter(|e| e.api_style == crate::config::settings::ApiStyle::Chatgpt && e.base_url == crate::codex_auth::CHATGPT_BASE_URL)
            .ok_or_else(|| AppError::Other("CF-DOT-001: ChatGPT login endpoint unavailable".into()))?;
        let model = endpoint.active_model.clone().filter(|m| !m.trim().is_empty())
            .ok_or_else(|| AppError::Other("CF-DOT-001: no active subscription model".into()))?;
        drop(settings);
        let pool = state.db.read().await;
        let id = format!("{}{draft_id}", crate::agent::dispatch_subscription_policy::SESSION_PREFIX);
        let (session, reused) = materialize_with_reuse(&pool, &id, "project", &cwd, "chatgpt", &model, "fixed", &first_message_id, &first_message, Utc::now().timestamp_millis()).await?;
        if session.cwd != cwd || session.endpoint_id.as_deref() != Some("chatgpt") || session.model_policy != "fixed" {
            return Err(AppError::Other("CF-DOT-001: existing request does not match the pinned session".into()));
        }
        return Ok((session, first_message_id, reused));
    }
    let (session, reused) = materialize_draft_with_reuse(draft_id, cwd, model_id, first_message_id.clone(), first_message, state).await?;
    Ok((session, first_message_id, reused))
}

/// Turn a frontend draft into a real session on its first message.
///
/// A draft has exactly ONE dimension the user controls: does it have a project
/// directory or not. `cwd = Some(dir)` → a project session that works inside
/// that directory; `cwd = None` → a standalone task with its own scratch dir.
/// There is no separate "quick task" species the user has to choose up front —
/// `kind` is *derived* here, never asked for.
#[tauri::command]
pub async fn materialize_draft_session(
    draft_id: String,
    cwd: Option<String>,
    model_id: String,
    first_message_id: String,
    first_message: String,
    state: State<'_, AppState>,
) -> Result<Session, AppError> {
    materialize_draft_with_reuse(draft_id, cwd, model_id, first_message_id, first_message, state)
        .await.map(|(session, _)| session)
}

async fn materialize_draft_with_reuse(
    draft_id: String, cwd: Option<String>, model_id: String, first_message_id: String,
    first_message: String, state: State<'_, AppState>,
) -> Result<(Session, bool), AppError> {
    if crate::agent::dispatch_subscription_policy::is_pinned(&draft_id) {
        return Err(AppError::Other("Reserved dispatch session identity".into()));
    }
    if first_message.trim().is_empty() {
        return Err(AppError::Other("First message cannot be empty".into()));
    }
    Uuid::parse_str(&first_message_id)
        .map_err(|_| AppError::Other("First message identity must be a valid UUID".into()))?;

    let settings = state.settings.read().await.clone();
    let resolved_model = resolve_new_session_model(&settings, &model_id).ok_or_else(|| {
        AppError::Other(format!(
            "No model configured for endpoint '{}'. Please choose a model in the picker.",
            settings.default_endpoint
        ))
    })?;

    let project_cwd = cwd.filter(|value| !value.trim().is_empty());
    let (kind, resolved_cwd) = match project_cwd {
        Some(path) => {
            let path_buf = std::path::PathBuf::from(&path);
            if !path_buf.is_dir() {
                return Err(AppError::Other(format!(
                    "Project directory does not exist: {path}"
                )));
            }
            ("project", path)
        }
        None => {
            let home = dirs::home_dir()
                .ok_or_else(|| AppError::Other("home dir not resolvable".into()))?;
            let scratch_dir = home.join(".codefactory").join("quick").join(&draft_id);
            std::fs::create_dir_all(&scratch_dir).map_err(|error| {
                AppError::Other(format!("create standalone-task dir failed: {error}"))
            })?;
            ("quick", scratch_dir.to_string_lossy().to_string())
        }
    };

    let pool = state.db.read().await;
    materialize_with_reuse(
        &pool,
        &draft_id,
        kind,
        &resolved_cwd,
        &settings.default_endpoint,
        &resolved_model,
        new_session_model_policy(&settings),
        &first_message_id,
        &first_message,
        Utc::now().timestamp_millis(),
    )
    .await
}

/// Every session the user owns, newest first — project-scoped and standalone
/// alike. The two used to be fetched separately (`list_sessions` +
/// `list_quick_sessions`) and re-merged in the frontend, which is what made
/// "quick task" look like a different species of thing. It isn't: the sidebar
/// groups by project directory, so one ordered list is all it needs.
///
/// Subagent-spawned children stay excluded — those are machinery, not sessions
/// the user opened.
pub(super) const LIST_SESSIONS_SQL: &str = "SELECT session.*,
                CASE WHEN running.session_id IS NULL THEN 0 ELSE 1 END AS is_running
         FROM sessions session
         LEFT JOIN (
             SELECT DISTINCT objective.session_id
             FROM objectives objective
             WHERE objective.root_turn_id IS NOT NULL
               AND objective.status='active'
         ) running ON running.session_id=session.id
         WHERE (session.parent_session_id IS NULL OR session.kind='pm_worker')
           AND session.kind NOT IN ('project_pm','project_pm_archived')
         ORDER BY session.updated_at DESC LIMIT 200";

async fn load_session_list(pool: &sqlx::SqlitePool) -> sqlx::Result<Vec<SessionListItem>> {
    let rows = sqlx::query_as::<_, SessionListItem>(LIST_SESSIONS_SQL).fetch_all(pool).await?;
    let pending: Vec<_> = rows.iter().map(|r| &r.session)
        .filter(|s| crate::agent::dispatch_subscription_policy::is_pinned(&s.id)
            && matches!(s.title_source.as_str(), "placeholder" | "fallback"))
        .map(|s| s.id.as_str()).collect();
    if !pending.is_empty() && crate::session_title::repair_visible(pool, &pending).await.unwrap_or(false) {
        return sqlx::query_as::<_, SessionListItem>(LIST_SESSIONS_SQL).fetch_all(pool).await;
    }
    Ok(rows)
}

#[tauri::command]
pub async fn list_sessions(state: State<'_, AppState>) -> Result<Vec<SessionListItem>, AppError> {
    // Match `is_chat_running`: a foreground run may exist briefly before (or
    // while settling after) its durable objective projection. Snapshot the
    // in-memory owners without holding their lock across the SQLite query.
    let foreground_running = state
        .chat_cancels
        .lock()
        .await
        .keys()
        .cloned()
        .collect::<HashSet<_>>();
    let pool = state.db.read().await;
    let mut sessions = load_session_list(&pool).await?;
    for session in &mut sessions {
        if crate::agent::thin::is_thin(&pool, &session.session.id).await {
            let derived = crate::agent::thin_derive::refresh(&pool, &session.session.id).await?;
            session.is_running = derived.state == crate::agent::thin_state::SessionState::Running;
        } else if foreground_running.contains(&session.session.id) {
            session.is_running = true;
        }
    }
    sidebar::attach(&pool, &mut sessions).await?;
    Ok(sessions)
}

/// Set (or clear, with `None`) a session's per-session reasoning-effort
/// override. The agent reads this and falls back to the global default.
/// Intentionally does NOT bump `updated_at`: changing the effort is a settings
/// tweak, not activity, so it shouldn't resurface the session to the top of the
/// quick-session switcher (which orders by updated_at).
#[tauri::command]
pub async fn update_session_permission_mode(
    session_id: String,
    mode: String,
    state: State<'_, AppState>,
) -> Result<Session, AppError> {
    validate_permission_mode(&mode)?;
    let pool = state.db.read().await;
    let previous: Option<String> =
        sqlx::query_scalar("SELECT permission_mode FROM sessions WHERE id = ?")
            .bind(&session_id)
            .fetch_optional(&*pool)
            .await?;
    let Some(previous) = previous else {
        return Err(AppError::Other(format!("Unknown session '{session_id}'")));
    };
    // 权限变化是真实活动:必须抬高 updated_at,否则会话不会回到最近列表顶部,
    // 用户刚做的这个决定在界面上看起来像没发生。(U7 相关)
    sqlx::query(
        "UPDATE sessions
            SET permission_mode = ?,
                updated_at = CAST(strftime('%s','now') AS INTEGER) * 1000
          WHERE id = ?",
    )
    .bind(&mode)
    .bind(&session_id)
    .execute(&*pool)
    .await?;
    // 审计事件:切权限只改一列,但它是安全边界的移动,必须可追溯。
    let detail = serde_json::json!({ "from": previous, "to": mode }).to_string();
    if let Err(error) = sqlx::query(
        "INSERT INTO session_audit_events (id, session_id, kind, actor, detail_json, created_at)
         VALUES (?, ?, 'permission_mode_changed', 'user', ?, CAST(strftime('%s','now') AS INTEGER) * 1000)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(&session_id)
    .bind(&detail)
    .execute(&*pool)
    .await
    {
        // 审计写入失败不能把用户的权限设置回滚,但必须留下痕迹。
        tracing::warn!("permission audit event not recorded for {session_id}: {error}");
    }
    let session = sqlx::query_as::<_, Session>("SELECT * FROM sessions WHERE id = ?")
        .bind(&session_id)
        .fetch_one(&*pool)
        .await?;
    Ok(session)
}

#[tauri::command]
pub async fn update_session_reasoning_effort(
    session_id: String,
    effort: Option<String>,
    state: State<'_, AppState>,
) -> Result<Session, AppError> {
    let pool = state.db.read().await;
    sqlx::query("UPDATE sessions SET reasoning_effort = ? WHERE id = ?")
        .bind(&effort)
        .bind(&session_id)
        .execute(&*pool)
        .await?;
    let session = sqlx::query_as::<_, Session>("SELECT * FROM sessions WHERE id = ?")
        .bind(&session_id)
        .fetch_one(&*pool)
        .await?;
    Ok(session)
}

#[tauri::command]
pub async fn create_session(
    title: String,
    cwd: String,
    model_id: String,
    state: State<'_, AppState>,
) -> Result<Session, AppError> {
    let settings = state.settings.read().await.clone();
    let resolved_model = resolve_new_session_model(&settings, &model_id).ok_or_else(|| {
        AppError::Other(format!(
            "No model configured for endpoint '{}'. Please choose a model in the picker.",
            settings.default_endpoint
        ))
    })?;
    if resolved_model != model_id {
        tracing::warn!(
            "create_session: repaired requested model '{}' to endpoint '{}' active model '{}'",
            model_id,
            settings.default_endpoint,
            resolved_model
        );
    }

    let pool = state.db.read().await;
    let id = Uuid::new_v4().to_string();
    let now = Utc::now().timestamp_millis();
    // Keep the command argument for bridge compatibility, but all newly
    // created sessions follow the same placeholder -> semantic title flow.
    drop(title);

    sqlx::query(
        "INSERT INTO sessions
         (id, title, title_source, cwd, endpoint_id, model_id, model_policy, created_at, updated_at, delivery_mode)
         VALUES (?,?,?,?,?,?,?,?,?,'thin')",
    )
    .bind(&id)
    .bind(PLACEHOLDER_TITLE)
    .bind(TITLE_SOURCE_PLACEHOLDER)
    .bind(&cwd)
    .bind(&settings.default_endpoint)
    .bind(&resolved_model)
    .bind(new_session_model_policy(&settings))
    .bind(now)
    .bind(now)
    .execute(&*pool)
    .await?;

    let session = sqlx::query_as::<_, Session>("SELECT * FROM sessions WHERE id = ?")
        .bind(&id)
        .fetch_one(&*pool)
        .await?;
    Ok(session)
}

#[tauri::command]
pub async fn get_session(
    session_id: String,
    state: State<'_, AppState>,
) -> Result<Session, AppError> {
    let pool = state.db.read().await;
    let session = sqlx::query_as::<_, Session>("SELECT * FROM sessions WHERE id = ?")
        .bind(&session_id)
        .fetch_one(&*pool)
        .await?;
    Ok(session)
}

#[tauri::command]
pub async fn find_session(
    session_id: String,
    state: State<'_, AppState>,
) -> Result<Option<Session>, AppError> {
    let pool = state.db.read().await;
    let session = sqlx::query_as::<_, Session>("SELECT * FROM sessions WHERE id = ?")
        .bind(&session_id)
        .fetch_optional(&*pool)
        .await?;
    Ok(session)
}

#[tauri::command]
pub async fn delete_session(
    session_id: String,
    state: State<'_, AppState>,
) -> Result<(), AppError> {
    crate::tools::browser_session::close_all_for_owner_session(&session_id).await;
    let pool = state.db.read().await;
    sqlx::query("DELETE FROM sessions WHERE id = ?")
        .bind(&session_id)
        .execute(&*pool)
        .await?;
    Ok(())
}

#[tauri::command]
pub async fn update_session_model(
    session_id: String,
    model_id: String,
    state: State<'_, AppState>,
) -> Result<Session, AppError> {
    if crate::agent::dispatch_subscription_policy::is_pinned(&session_id) {
        return Err(AppError::Other("CF-DOT-001: subscription dispatch route is fixed".into()));
    }
    let pool = state.db.read().await;
    let now = Utc::now().timestamp_millis();
    sqlx::query("UPDATE sessions SET model_id = ?, updated_at = ? WHERE id = ?")
        .bind(&model_id)
        .bind(now)
        .bind(&session_id)
        .execute(&*pool)
        .await?;

    let session = sqlx::query_as::<_, Session>("SELECT * FROM sessions WHERE id = ?")
        .bind(&session_id)
        .fetch_one(&*pool)
        .await?;

    Ok(session)
}

#[tauri::command]
pub async fn update_session_model_config(
    session_id: String,
    endpoint_id: String,
    model_id: String,
    policy: String,
    state: State<'_, AppState>,
) -> Result<Session, AppError> {
    if crate::agent::dispatch_subscription_policy::is_pinned(&session_id) {
        return Err(AppError::Other("CF-DOT-001: subscription dispatch route is fixed".into()));
    }
    validate_model_policy(&policy)?;
    let settings = state.settings.read().await;
    let endpoint = settings
        .endpoints
        .get(&endpoint_id)
        .ok_or_else(|| AppError::Other(format!("Unknown endpoint: {endpoint_id}")))?;
    let model_valid = endpoint.active_model.as_deref() == Some(model_id.as_str())
        || endpoint
            .custom_models
            .iter()
            .any(|model| model.id == model_id);
    if !model_valid {
        return Err(AppError::Other(format!(
            "Model '{model_id}' is not configured for endpoint '{endpoint_id}'"
        )));
    }
    if !crate::agent::usage_windows::session_ignores_windows(&session_id) {
        if crate::agent::usage_windows::effective_rule(&settings, &endpoint_id, &model_id).is_some_and(|rule| !rule.evaluate(crate::agent::usage_windows::now_ms()).available) {
            return Err(AppError::Other("OUTSIDE_USAGE_WINDOW: 当前模型不在允许时段；可选择本会话忽略时段限制，或换模型".into()));
        }
    }
    drop(settings);

    let pool = state.db.read().await;
    let mut tx = crate::storage::db::begin_write(&pool).await?;
    sqlx::query(
        "UPDATE sessions
         SET endpoint_id = ?, model_id = ?, model_policy = ?, updated_at = ?
         WHERE id = ?",
    )
    .bind(&endpoint_id)
    .bind(&model_id)
    .bind(&policy)
    .bind(Utc::now().timestamp_millis())
    .bind(&session_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query("INSERT INTO messages (id,session_id,role,content,completion_state,created_at) VALUES (?,?,'system',?,'turn_notice',?)")
        .bind(format!("manual-model-switch:{}", uuid::Uuid::new_v4()))
        .bind(&session_id)
        .bind(format!("用户手动选择模型：{endpoint_id} / {model_id}"))
        .bind(Utc::now().timestamp_millis())
        .execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(
        sqlx::query_as::<_, Session>("SELECT * FROM sessions WHERE id = ?")
            .bind(&session_id)
            .fetch_one(&*pool)
            .await?,
    )
}

/// Explicit endpoint-scoped model setter. Used by the ModelPicker when the
/// user picks a model without an active session, and by Settings when the
/// user changes their default per-endpoint.
#[tauri::command]
pub async fn set_endpoint_active_model(
    endpoint_name: String,
    model_id: String,
    state: State<'_, AppState>,
) -> Result<(), AppError> {
    let mut settings = state.settings.write().await;
    if settings.set_active_model(&endpoint_name, &model_id) {
        crate::config::settings::save(&settings)?;
    }
    Ok(())
}

/// Read the active model for a given endpoint. Used by the frontend to
/// auto-update the picker when the user switches endpoints.
#[tauri::command]
pub async fn get_endpoint_active_model(
    endpoint_name: String,
    state: State<'_, AppState>,
) -> Result<String, AppError> {
    let settings = state.settings.read().await;
    Ok(settings.active_model_for(&endpoint_name))
}

#[tauri::command]
pub async fn update_session_title(
    session_id: String,
    title: String,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Session, AppError> {
    let pool = state.db.read().await;
    let now = Utc::now().timestamp_millis();
    sqlx::query("UPDATE sessions SET title = ?, title_source = ?, updated_at = ? WHERE id = ?")
        .bind(&title)
        .bind(TITLE_SOURCE_MANUAL)
        .bind(now)
        .bind(&session_id)
        .execute(&*pool)
        .await?;

    let session = sqlx::query_as::<_, Session>("SELECT * FROM sessions WHERE id = ?")
        .bind(&session_id)
        .fetch_one(&*pool)
        .await?;
    app.emit(SESSION_TITLE_UPDATED_EVENT, &session).ok();
    Ok(session)
}

const DEFAULT_MESSAGE_PAGE_USER_TURNS: i64 = 8;
const MAX_MESSAGE_PAGE_USER_TURNS: i64 = 32;
const MAX_MESSAGE_PAGE_ROWS: i64 = 400;
const MAX_MESSAGE_PAGE_SERIALIZED_BYTES: usize = 2 * 1024 * 1024;
const MAX_MESSAGE_FIELD_BYTES: usize = 128 * 1024;
const PAYLOAD_OMITTED: &str = "[older tool output omitted from this history page]";

#[derive(Debug, Clone, Serialize)]
pub struct MessagePage {
    pub messages: Vec<Message>,
    pub plans: Vec<TurnPlanSnapshot>,
    pub turn_states: Vec<TurnActivitySnapshot>,
    pub has_more: bool,
    pub next_before_rowid: Option<i64>,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct TurnActivitySnapshot {
    pub root_turn_id: String,
    pub revision: i64,
    pub phase: String,
    pub status: String,
    pub recent_activity_kind: String,
    pub recent_activity_label: String,
    pub waiting_reason: Option<String>,
    pub updated_at: i64,
    pub terminal_reason: Option<String>,
    pub turn_settled_at: Option<i64>,
    pub stream_closed_at: Option<i64>,
    pub terminal_revision: Option<i64>,
    pub objective_id: Option<String>,
    pub objective_status: Option<String>,
    pub is_current_objective_turn: bool,
    pub recovery_owner: Option<String>,
    pub next_observation_at: Option<i64>,
    pub last_progress_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TurnPlanSnapshot {
    pub root_turn_id: String,
    pub revision: i64,
    pub steps: Vec<codefactory_agent_loop::types::PlanStepEvent>,
    pub explanation: Option<String>,
    pub waiting_reason: Option<String>,
    pub next_action_owner: codefactory_agent_loop::types::NextActionOwner,
    pub change_reason: Option<String>,
    pub waiting_history: Vec<String>,
    pub change_history: Vec<String>,
    pub created_at: i64,
}

#[derive(sqlx::FromRow)]
struct TurnPlanSnapshotRow {
    root_turn_id: String,
    revision: i64,
    plan_json: String,
    explanation: Option<String>,
    waiting_reason: Option<String>,
    next_action_owner: String,
    change_reason: Option<String>,
    created_at: i64,
}

#[derive(sqlx::FromRow)]
struct MessagePageRow {
    page_rowid: i64,
    id: String,
    session_id: String,
    role: String,
    content: String,
    endpoint_id: Option<String>,
    model_id: Option<String>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    tool_calls: Option<String>,
    reasoning_content: Option<String>,
    completion_state: Option<String>,
    created_at: i64,
    /// MEM-A：分页读出的消息也要带排序身份/版本，否则回执在本路径上退回 None。
    seq: Option<i64>,
    revision: i64,
}

impl MessagePageRow {
    fn into_parts(self) -> (i64, Message) {
        (
            self.page_rowid,
            Message {
                id: self.id,
                session_id: self.session_id,
                role: self.role,
                content: self.content,
                endpoint_id: self.endpoint_id,
                model_id: self.model_id,
                input_tokens: self.input_tokens,
                output_tokens: self.output_tokens,
                tool_calls: self.tool_calls,
                reasoning_content: self.reasoning_content,
                completion_state: self.completion_state,
                created_at: self.created_at,
                seq: self.seq,
                revision: self.revision,
            },
        )
    }
}

pub(crate) async fn load_message_page(
    pool: &sqlx::SqlitePool,
    session_id: &str,
    before_rowid: Option<i64>,
    user_turn_limit: i64,
) -> Result<MessagePage, sqlx::Error> {
    // Freeze the newest-page upper bound before any later await. Other
    // CodeFactory processes may share this SQLite file; using i64::MAX would
    // allow rows appended between the boundary query and final SELECT to leak
    // into this page and exceed the 400-row contract.
    let upper_rowid = match before_rowid {
        Some(cursor) => cursor,
        None => sqlx::query_scalar::<_, Option<i64>>(
            "SELECT MAX(rowid) FROM messages WHERE session_id = ?",
        )
        .bind(session_id)
        .fetch_one(pool)
        .await?
        .and_then(|rowid| rowid.checked_add(1))
        .unwrap_or(i64::MAX),
    };
    load_message_page_below(pool, session_id, upper_rowid, user_turn_limit).await
}

async fn load_message_page_below(
    pool: &sqlx::SqlitePool,
    session_id: &str,
    upper_rowid: i64,
    user_turn_limit: i64,
) -> Result<MessagePage, sqlx::Error> {
    let turn_limit = user_turn_limit.clamp(1, MAX_MESSAGE_PAGE_USER_TURNS);

    // A persisted completion-gate instruction may use role=user, but it is not
    // a user-authored turn. Page only on real user messages so tool replay and
    // completion recovery rows stay attached to their owning turn.
    let turn_boundary = sqlx::query_scalar::<_, i64>(
        "SELECT rowid
         FROM messages
         WHERE session_id = ?
           AND rowid < ?
           AND role = 'user'
           AND (completion_state IS NULL OR completion_state = '')
         ORDER BY rowid DESC
         LIMIT 1 OFFSET ?",
    )
    .bind(session_id)
    .bind(upper_rowid)
    .bind(turn_limit - 1)
    .fetch_optional(pool)
    .await?;
    let earliest_rowid = sqlx::query_scalar::<_, Option<i64>>(
        "SELECT MIN(rowid)
         FROM messages
         WHERE session_id = ? AND rowid < ?",
    )
    .bind(session_id)
    .bind(upper_rowid)
    .fetch_one(pool)
    .await?;
    let page_start = turn_boundary.or(earliest_rowid);

    let Some(page_start) = page_start else {
        return Ok(MessagePage {
            messages: Vec::new(),
            plans: Vec::new(),
            turn_states: Vec::new(),
            has_more: false,
            next_before_rowid: None,
            truncated: false,
        });
    };

    // A single tool-heavy turn can itself contain thousands of rows. The
    // user-turn boundary preserves normal ownership semantics, while this
    // second hard budget guarantees that no legacy or pathological session
    // can cross the Tauri bridge unbounded. Loading the next page reconnects
    // any declaration/replay pair split by this emergency row boundary.
    let bounded_start = sqlx::query_scalar::<_, Option<i64>>(
        "SELECT MIN(rowid) FROM (
            SELECT rowid
            FROM messages
            WHERE session_id = ? AND rowid >= ? AND rowid < ?
            ORDER BY rowid DESC
            LIMIT ?
         )",
    )
    .bind(session_id)
    .bind(page_start)
    .bind(upper_rowid)
    .bind(MAX_MESSAGE_PAGE_ROWS)
    .fetch_one(pool)
    .await?
    .unwrap_or(page_start);
    let truncated = bounded_start > page_start;

    // Fetch cursor metadata and DTO fields in one SQLite statement. Separate
    // SELECTs can observe different snapshots when another CodeFactory
    // process writes the shared database between awaits.
    let rows = sqlx::query_as::<_, MessagePageRow>(
        "SELECT m.rowid AS page_rowid,
                m.id, m.session_id, m.role, m.content, m.endpoint_id, m.model_id, m.input_tokens,
                m.output_tokens, m.tool_calls, m.reasoning_content,
                CASE
                    WHEN EXISTS (
                        SELECT 1 FROM gate_events g
                        WHERE g.message_id = m.id AND g.kind = 'rejected_candidate'
                    ) THEN 'rejected_candidate'
                    ELSE m.completion_state
                END AS completion_state,
                m.created_at, m.seq, m.revision
         FROM messages m
         WHERE m.session_id = ? AND m.rowid >= ? AND m.rowid < ?
         ORDER BY m.rowid ASC",
    )
    .bind(session_id)
    .bind(bounded_start)
    .bind(upper_rowid)
    .fetch_all(pool)
    .await?;
    let (mut rowids, mut messages): (Vec<_>, Vec<_>) =
        rows.into_iter().map(MessagePageRow::into_parts).unzip();
    let field_truncated = bound_message_page_fields(&mut messages);
    let mut effective_start = bounded_start;
    let has_more = sqlx::query_scalar::<_, i64>(
        "SELECT EXISTS(
            SELECT 1 FROM messages
            WHERE session_id = ? AND rowid < ?
         )",
    )
    .bind(session_id)
    .bind(bounded_start)
    .fetch_one(pool)
    .await?
        != 0;
    let plans = load_latest_turn_plans(pool, session_id, &messages).await?;
    let turn_states = load_turn_activity_states(pool, session_id, &messages).await?;

    let mut page = MessagePage {
        messages,
        plans,
        turn_states,
        has_more,
        next_before_rowid: has_more.then_some(effective_start),
        truncated: truncated || field_truncated,
    };

    // Enforce the bridge contract against the exact serialized DTO, not a
    // content-only estimate. If several individually valid rows exceed the
    // page budget, move the oldest rows behind the next cursor instead of
    // destroying their contents; the next "load older" request can retrieve
    // them intact.
    while page.messages.len() > 1
        && serde_json::to_vec(&page)
            .map(|bytes| bytes.len() > MAX_MESSAGE_PAGE_SERIALIZED_BYTES)
            .unwrap_or(true)
    {
        page.messages.remove(0);
        rowids.remove(0);
        effective_start = rowids[0];
        page.has_more = true;
        page.next_before_rowid = Some(effective_start);
        page.truncated = true;
    }
    let retained_root_turns = page
        .messages
        .iter()
        .filter(|message| {
            message.role == "user"
                && message
                    .completion_state
                    .as_deref()
                    .unwrap_or_default()
                    .is_empty()
        })
        .map(|message| message.id.as_str())
        .collect::<HashSet<_>>();
    page.plans
        .retain(|plan| retained_root_turns.contains(plan.root_turn_id.as_str()));
    page.turn_states
        .retain(|state| retained_root_turns.contains(state.root_turn_id.as_str()));

    // A single row is field-bounded above, so normal app-authored metadata
    // leaves ample room. Keep a debug assertion and a release-safe fallback
    // for a corrupt database containing megabyte-sized metadata fields.
    if serde_json::to_vec(&page)
        .map(|bytes| bytes.len() > MAX_MESSAGE_PAGE_SERIALIZED_BYTES)
        .unwrap_or(true)
    {
        if let Some(message) = page.messages.first_mut() {
            message.id = truncate_utf8(&message.id, 4 * 1024);
            message.session_id = truncate_utf8(&message.session_id, 4 * 1024);
            message.role = truncate_utf8(&message.role, 128);
            message.model_id = message
                .model_id
                .take()
                .map(|value| truncate_utf8(&value, 4 * 1024));
            message.completion_state = message
                .completion_state
                .take()
                .map(|value| truncate_utf8(&value, 4 * 1024));
            page.truncated = true;
        }
    }
    debug_assert!(
        serde_json::to_vec(&page)
            .map(|bytes| bytes.len() <= MAX_MESSAGE_PAGE_SERIALIZED_BYTES)
            .unwrap_or(false),
        "MessagePage must stay within the Tauri bridge payload budget"
    );
    Ok(page)
}

async fn load_turn_activity_states(
    pool: &sqlx::SqlitePool,
    session_id: &str,
    messages: &[Message],
) -> Result<Vec<TurnActivitySnapshot>, sqlx::Error> {
    let roots = messages
        .iter()
        .filter(|message| {
            message.role == "user"
                && message
                    .completion_state
                    .as_deref()
                    .unwrap_or_default()
                    .is_empty()
        })
        .map(|message| message.id.as_str())
        .collect::<HashSet<_>>();
    if roots.is_empty() {
        return Ok(Vec::new());
    }

    let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
        "SELECT turn.root_turn_id, turn.revision, turn.phase, turn.status,
                turn.recent_activity_kind, turn.recent_activity_label,
                turn.waiting_reason, turn.updated_at, turn.terminal_reason,
                turn.turn_settled_at, turn.stream_closed_at, turn.terminal_revision,
                turn.objective_id AS objective_id,
                objective.status AS objective_status,
                CASE WHEN turn.root_turn_id=COALESCE(objective.resume_cursor, objective.root_turn_id)
                     THEN 1 ELSE 0 END AS is_current_objective_turn,
                objective.recovery_owner AS recovery_owner,
                objective.next_observation_at AS next_observation_at,
                objective.last_progress_at AS last_progress_at
         FROM chat_turn_state AS turn
         LEFT JOIN objectives AS objective ON objective.id = turn.objective_id
         WHERE turn.session_id = ",
    );
    query.push_bind(session_id);
    query.push(" AND turn.root_turn_id IN (");
    {
        let mut roots_query = query.separated(", ");
        for root in &roots {
            roots_query.push_bind(*root);
        }
    }
    query.push(") ORDER BY turn.updated_at ASC");
    match query
        .build_query_as::<TurnActivitySnapshot>()
        .fetch_all(pool)
        .await
    {
        Ok(mut states) => {
            if crate::agent::thin::is_thin(pool, session_id).await {
                let derived = crate::agent::thin_derive::refresh(pool, session_id).await?;
                if let Some(turn) = states.iter_mut().filter(|turn| turn.is_current_objective_turn).max_by_key(|turn| turn.updated_at) {
                    use crate::agent::thin_state::SessionState;
                    let (phase, status) = match derived.state {
                        SessionState::Running => ("working", "active"),
                        SessionState::WaitingWake | SessionState::WaitingUser => ("waiting", "waiting"),
                        SessionState::Ended if turn.status == "failed" && turn.terminal_revision.is_some()
                            && derived.failure_signature.as_deref() == Some("pr_observation_failed") =>
                            ("finalizing", "failed"),
                        SessionState::Ended => ("finalizing", "completed"),
                    };
                    turn.phase = phase.into();
                    turn.status = status.into();
                    turn.recent_activity_kind = format!("thin_{}", derived.state.as_str());
                    turn.recent_activity_label = derived.question.clone().or(derived.reason.clone()).unwrap_or_else(|| derived.state.as_str().into());
                    turn.waiting_reason = derived.question.or(derived.waiting_for);
                    turn.terminal_reason = if derived.state == SessionState::Ended { derived.reason } else { None };
                }
            }
            Ok(states)
        },
        Err(error) if error.to_string().contains("no such table: chat_turn_state") => {
            // Read-only compatibility for legacy/minimal databases. Normal app
            // startup creates the additive table before serving commands, but
            // history must remain readable even if a copied database has not
            // run the newest migration yet.
            Ok(Vec::new())
        }
        Err(error)
            if error.to_string().contains("no such table: objectives")
                || error
                    .to_string()
                    .contains("no such column: turn.objective_id")
                || error
                    .to_string()
                    .contains("no such column: objective.resume_cursor")
                || error
                    .to_string()
                    .contains("no such column: objective.root_turn_id")
                || error
                    .to_string()
                    .contains("no such column: turn.turn_settled_at")
                || error
                    .to_string()
                    .contains("no such column: turn.stream_closed_at")
                || error
                    .to_string()
                    .contains("no such column: turn.terminal_revision") =>
        {
            // A copied pre-objective database must remain readable. App startup
            // installs the additive objective schema before normal commands,
            // but history import and focused tests can legitimately encounter
            // the older turn projection alone.
            let mut legacy = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                "SELECT root_turn_id, revision, phase, status,
                        recent_activity_kind, recent_activity_label,
                        waiting_reason, updated_at, terminal_reason,
                        NULL AS turn_settled_at, NULL AS stream_closed_at,
                        NULL AS terminal_revision,
                        NULL AS objective_id, NULL AS objective_status,
                        0 AS is_current_objective_turn,
                        NULL AS recovery_owner, NULL AS next_observation_at,
                        NULL AS last_progress_at
                 FROM chat_turn_state
                 WHERE session_id = ",
            );
            legacy.push_bind(session_id);
            legacy.push(" AND root_turn_id IN (");
            {
                let mut roots_query = legacy.separated(", ");
                for root in &roots {
                    roots_query.push_bind(*root);
                }
            }
            legacy.push(") ORDER BY updated_at ASC");
            legacy
                .build_query_as::<TurnActivitySnapshot>()
                .fetch_all(pool)
                .await
        }
        Err(error) => Err(error),
    }
}

async fn load_latest_turn_plans(
    pool: &sqlx::SqlitePool,
    session_id: &str,
    messages: &[Message],
) -> Result<Vec<TurnPlanSnapshot>, sqlx::Error> {
    let roots = messages
        .iter()
        .filter(|message| {
            message.role == "user"
                && message
                    .completion_state
                    .as_deref()
                    .unwrap_or_default()
                    .is_empty()
        })
        .map(|message| message.id.as_str())
        .collect::<HashSet<_>>();
    if roots.is_empty() {
        return Ok(Vec::new());
    }

    // A page contains at most 32 real user turns. Keep only the latest 21
    // revisions for each root: one current snapshot plus enough bounded rows
    // to recover ten distinct wait reasons and ten plan-change reasons. Filter
    // by the page's roots before ranking so an old page remains recoverable
    // even after thousands of newer plan events in the same session.
    let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
        "SELECT root_turn_id, revision, plan_json, explanation,
                waiting_reason, next_action_owner, change_reason, created_at
         FROM (
             SELECT root_turn_id, revision, plan_json, explanation,
                    waiting_reason, next_action_owner, change_reason, created_at,
                    ROW_NUMBER() OVER (
                        PARTITION BY root_turn_id
                        ORDER BY revision DESC, created_at DESC
                    ) AS plan_row_number
             FROM chat_plan_events
             WHERE session_id = ",
    );
    query.push_bind(session_id);
    query.push(" AND root_turn_id IN (");
    {
        let mut roots_query = query.separated(", ");
        for root in &roots {
            roots_query.push_bind(*root);
        }
    }
    query.push(
        ")
         )
         WHERE plan_row_number <= 21
         ORDER BY root_turn_id, revision DESC, created_at DESC",
    );
    let rows = query
        .build_query_as::<TurnPlanSnapshotRow>()
        .fetch_all(pool)
        .await?;
    let mut latest = std::collections::HashMap::new();
    let mut waiting_history: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    let mut change_history: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    for row in rows {
        if !roots.contains(row.root_turn_id.as_str()) {
            continue;
        }
        if let Some(reason) = row
            .waiting_reason
            .as_deref()
            .filter(|reason| !reason.trim().is_empty())
        {
            let history = waiting_history.entry(row.root_turn_id.clone()).or_default();
            if !history.iter().any(|existing| existing == reason) && history.len() < 10 {
                history.push(reason.to_string());
            }
        }
        if let Some(reason) = row
            .change_reason
            .as_deref()
            .filter(|reason| !reason.trim().is_empty())
        {
            let history = change_history.entry(row.root_turn_id.clone()).or_default();
            if !history.iter().any(|existing| existing == reason) && history.len() < 10 {
                history.push(reason.to_string());
            }
        }
        if latest.contains_key(&row.root_turn_id) {
            continue;
        }
        let Ok(steps) = serde_json::from_str::<Vec<codefactory_agent_loop::types::PlanStepEvent>>(
            &row.plan_json,
        ) else {
            continue;
        };
        if !(2..=8).contains(&steps.len()) {
            continue;
        }
        latest.insert(
            row.root_turn_id.clone(),
            TurnPlanSnapshot {
                root_turn_id: row.root_turn_id,
                revision: row.revision,
                steps,
                explanation: row.explanation,
                waiting_reason: row.waiting_reason,
                next_action_owner: codefactory_agent_loop::types::NextActionOwner::from_persisted(
                    &row.next_action_owner,
                ),
                change_reason: row.change_reason,
                waiting_history: Vec::new(),
                change_history: Vec::new(),
                created_at: row.created_at,
            },
        );
    }
    let mut plans = latest
        .into_values()
        .map(|mut plan| {
            plan.waiting_history = waiting_history
                .remove(&plan.root_turn_id)
                .unwrap_or_default()
                .into_iter()
                .rev()
                .collect();
            plan.change_history = change_history
                .remove(&plan.root_turn_id)
                .unwrap_or_default()
                .into_iter()
                .rev()
                .collect();
            plan
        })
        .collect::<Vec<_>>();
    plans.sort_by_key(|plan| plan.created_at);
    Ok(plans)
}

fn truncate_utf8(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_string();
    }
    if max_bytes <= PAYLOAD_OMITTED.len() {
        return PAYLOAD_OMITTED[..max_bytes.min(PAYLOAD_OMITTED.len())].to_string();
    }
    let mut end = max_bytes - PAYLOAD_OMITTED.len();
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{}", &value[..end], PAYLOAD_OMITTED)
}

fn bound_replay_content(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_string();
    }
    if let Ok(serde_json::Value::Object(mut replay)) =
        serde_json::from_str::<serde_json::Value>(value)
    {
        replay.insert(
            "content".into(),
            serde_json::Value::String(PAYLOAD_OMITTED.into()),
        );
        if let Some(tool_call_id) = replay
            .get("tool_call_id")
            .and_then(|field| field.as_str())
            .map(|value| truncate_utf8(value, 4 * 1024))
        {
            replay.insert(
                "tool_call_id".into(),
                serde_json::Value::String(tool_call_id),
            );
        }
        let bounded = serde_json::Value::Object(replay);
        if let Ok(serialized) = serde_json::to_string(&bounded) {
            if serialized.len() <= max_bytes {
                return serialized;
            }
        }
    }
    serde_json::json!({
        "content": PAYLOAD_OMITTED,
        "status": "error"
    })
    .to_string()
}

fn bound_message_page_fields(messages: &mut [Message]) -> bool {
    let mut truncated = false;

    // reasoning_content is provider replay state and has never been consumed
    // by the chat UI, so it must not cross the bridge at all.
    for message in messages.iter_mut() {
        message.reasoning_content = None;

        if let Some(tool_calls) = message.tool_calls.as_mut() {
            if tool_calls.len() > MAX_MESSAGE_FIELD_BYTES {
                *tool_calls = "[]".into();
                truncated = true;
            }
        }

        if message.content.len() > MAX_MESSAGE_FIELD_BYTES {
            message.content = if message.role == "tool" {
                bound_replay_content(&message.content, MAX_MESSAGE_FIELD_BYTES)
            } else {
                truncate_utf8(&message.content, MAX_MESSAGE_FIELD_BYTES)
            };
            truncated = true;
        }
    }

    truncated
}

#[tauri::command]
pub async fn get_message_page(
    session_id: String,
    before_rowid: Option<i64>,
    user_turn_limit: Option<i64>,
    state: State<'_, AppState>,
) -> Result<MessagePage, AppError> {
    let pool = state.db.read().await;
    Ok(load_message_page(
        &pool,
        &session_id,
        before_rowid,
        user_turn_limit.unwrap_or(DEFAULT_MESSAGE_PAGE_USER_TURNS),
    )
    .await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn materialization_atomically_persists_one_session_and_one_first_message() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("open db");
        create_materialization_schema(&pool).await;

        let session = materialize_session_and_first_message(
            &pool,
            "draft-1",
            "quick",
            "/tmp/quick/draft-1",
            "deepseek",
            "deepseek-v4",
            "prefer",
            "019f9bd3-e868-7c5a-94a8-74d551ea8d63",
            "第一条真实消息",
            123,
        )
        .await
        .expect("materialize");

        assert_eq!(session.id, "draft-1");
        assert_eq!(session.kind, "quick");
        assert_eq!(session.title_source, TITLE_SOURCE_PLACEHOLDER);
        assert_eq!(
            session.title, "新会话",
            "草稿物化不能把首条用户消息直接复制成会话标题"
        );
        let session_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions")
            .fetch_one(&pool)
            .await
            .unwrap();
        let message_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(session_count, 1);
        assert_eq!(message_count, 1);
        let persisted_id: String = sqlx::query_scalar("SELECT id FROM messages")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(persisted_id, "019f9bd3-e868-7c5a-94a8-74d551ea8d63");
    }

    #[tokio::test]
    async fn materialization_rolls_back_session_when_first_message_insert_fails() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("open db");
        create_materialization_schema(&pool).await;
        sqlx::query(
            "CREATE TRIGGER reject_first_message
             BEFORE INSERT ON messages
             WHEN NEW.content = 'reject'
             BEGIN SELECT RAISE(ABORT, 'message rejected'); END",
        )
        .execute(&pool)
        .await
        .unwrap();

        let result = materialize_session_and_first_message(
            &pool,
            "draft-rollback",
            "quick",
            "/tmp/quick/draft-rollback",
            "deepseek",
            "model",
            "prefer",
            "019f9bd3-e868-7c5a-94a8-74d551ea8d64",
            "reject",
            123,
        )
        .await;

        assert!(result.is_err());
        let session_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE id = 'draft-rollback'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            session_count, 0,
            "failed first-message write must roll back the session row"
        );
    }

    #[tokio::test]
    async fn materialization_is_idempotent_for_the_same_draft_id() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("open db");
        create_materialization_schema(&pool).await;

        for _ in 0..2 {
            materialize_session_and_first_message(
                &pool,
                "draft-1",
                "project",
                "/tmp/project",
                "deepseek",
                "model",
                "prefer",
                "019f9bd3-e868-7c5a-94a8-74d551ea8d65",
                "只保存一次",
                123,
            )
            .await
            .expect("idempotent materialize");
        }

        let message_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE session_id = 'draft-1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(message_count, 1);
    }

    #[tokio::test]
    async fn materialization_fails_closed_when_existing_session_identity_mismatches() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("open db");
        create_materialization_schema(&pool).await;

        materialize_session_and_first_message(
            &pool,
            "draft-1",
            "project",
            "/tmp/project",
            "deepseek",
            "model",
            "prefer",
            "019f9bd3-e868-7c5a-94a8-74d551ea8d66",
            "原始首消息",
            123,
        )
        .await
        .expect("first materialization");

        let wrong_content = materialize_session_and_first_message(
            &pool,
            "draft-1",
            "project",
            "/tmp/project",
            "deepseek",
            "model",
            "prefer",
            "019f9bd3-e868-7c5a-94a8-74d551ea8d66",
            "被替换的内容",
            124,
        )
        .await;
        assert!(wrong_content.is_err(), "content mismatch must fail closed");

        let wrong_id = materialize_session_and_first_message(
            &pool,
            "draft-1",
            "project",
            "/tmp/project",
            "deepseek",
            "model",
            "prefer",
            "019f9bd3-e868-7c5a-94a8-74d551ea8d67",
            "原始首消息",
            124,
        )
        .await;
        assert!(wrong_id.is_err(), "message id mismatch must fail closed");

        let rows: Vec<(String, String, String, String)> = sqlx::query_as(
            "SELECT id, session_id, role, content FROM messages WHERE session_id='draft-1'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![(
                "019f9bd3-e868-7c5a-94a8-74d551ea8d66".into(),
                "draft-1".into(),
                "user".into(),
                "原始首消息".into(),
            )]
        );
    }

    #[tokio::test]
    async fn dot043_dispatch_titles_survive_failed_turn_and_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("synthetic.db");
        let path = path.to_str().unwrap();
        let pool = crate::storage::db::connect(path).await.unwrap();
        let prefix = crate::agent::dispatch_subscription_policy::SESSION_PREFIX;
        let topics = ["登录", "支付", "搜索", "缓存", "上传", "下载", "权限", "数据库", "会话", "通知", "路由", "构建", "部署"];
        let mut initial = std::collections::HashSet::new();
        for (i, topic) in topics.iter().enumerate() {
            let id = format!("{prefix}{i}");
            let prompt = format!("请修复{topic}超时问题 /Users/private/file token=secret123");
            let s = materialize_session_and_first_message(&pool, &id, "project", "/synthetic", "chatgpt", "model", "fixed", &format!("m{i}"), &prompt, 123).await.unwrap();
            initial.insert(s.title);
            let source = match i { 0 => "manual", 1 => "generated", 2 => "placeholder", _ => "fallback" };
            sqlx::query("UPDATE sessions SET title='kept', title_source=? WHERE id=?")
                .bind(source).bind(id).execute(&pool).await.unwrap();
        }
        pool.close().await;
        let db = crate::storage::db::connect_startup(path).await.unwrap();
        for (i, topic) in topics.iter().enumerate() {
            let (title, source, time): (String,String,i64) = sqlx::query_as("SELECT title,title_source,updated_at FROM sessions WHERE id=?")
                .bind(format!("{prefix}{i}")).fetch_one(&db).await.unwrap();
            assert_eq!(time, 123);
            if i < 2 { assert_eq!(title, "kept"); continue; }
            assert_eq!(source, "generated");
            assert!(title.contains(topic) && title.contains("超时"));
            assert!(!title.contains(['/', '=']) && !title.contains("secret") && !title.contains("请修复"));
            assert!(initial.contains(&title));
        }
        assert_eq!(initial.len(), 13);
    }

    #[tokio::test]
    async fn dot043_task_headings_ignore_ids_and_sensitive_fragments() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        create_materialization_schema(&pool).await;
        let mut titles = HashSet::new();
        for (i, (prompt, expected)) in [
            ("CF-DOT-999A｜修复会话中断", "会话中断"),
            ("CF-DOT-999B 原单续接 授权回执核验", "授权回执"),
            ("CF-DOT-999A｜修复会话自动命名失效", "命名"),
            ("修复同步 /tmp/private token=syntheticSecret 故障", "同步"),
            ("CF-DOT-999A｜继续", ""),
            ("好的", ""),
        ].iter().enumerate() {
            let id = format!("{}{i}", crate::agent::dispatch_subscription_policy::SESSION_PREFIX);
            let s = materialize_session_and_first_message(&pool, &id, "project", "/synthetic", "chatgpt", "model", "fixed", &format!("m{i}"), prompt, 123).await.unwrap();
            if expected.is_empty() {
                assert_eq!(s.title, PLACEHOLDER_TITLE);
            } else {
                assert!(s.title.contains(*expected));
                assert!(s.title.chars().all(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)));
                assert!(titles.insert(s.title));
            }
        }
    }

    #[test]
    fn dot043_semantic_sentences() {
        let id = format!("{}test", crate::agent::dispatch_subscription_policy::SESSION_PREFIX);
        for (input, expected) in [
            ("原单继续。先核最新主线。修复数字人闲聊误派开发", "数字人闲聊误派开发任务修复"),
            ("原任务续接，请查明假转圈", "虚假加载状态排查"),
            ("审查 Windows WebView2 缩放", "Windows 内嵌浏览器 缩放 审查"),
            ("Investigate session timeout", "session timeout"),
            ("Review network latency /tmp/private", "network latency"),
            ("修复下载进度先到百分百再归零", "下载进度提前完成后归零修复"),
            ("任务工作区执行。核对主线。排查上传进度回退", "上传进度回退排查"),
            ("CF-DOT-999A｜检查支付回执丢失。禁止改动工作区", "支付回执丢失检查"),
        ] {
            let title = crate::session_title::dispatch_title(&id, input).expect("missing semantic title");
            assert!(expected.split_whitespace().all(|term| title.to_lowercase().contains(&term.to_lowercase())));
            assert!(!title.contains(['/', '=']) && !title.contains("private") && !title.contains("CF-DOT"));
            assert_eq!(crate::session_title::normalize_generated_title(&title, input).as_deref(), Some(title.as_str()));
        }
    }

    #[tokio::test]
    async fn dot043_first_list_after_interruption() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("restart.db");
        let path = file.to_str().unwrap();
        let db = crate::storage::db::connect(path).await.unwrap();
        let prefix = crate::agent::dispatch_subscription_policy::SESSION_PREFIX;
        for i in 0..39 {
            let id = format!("{prefix}{i:02}");
            materialize_session_and_first_message(&db, &id, "project", "/synthetic", "chatgpt", "model", "fixed", &format!("msg{i}"), "排查上传进度回退", i+1).await.unwrap();
        }
        sqlx::query("UPDATE sessions SET title='old',title_source='fallback'").execute(&db).await.unwrap();
        db.close().await;
        let db = crate::storage::db::connect_startup(path).await.unwrap();
        assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM sessions WHERE title='old'").fetch_one(&db).await.unwrap(),23);
        db.close().await;
        let db = crate::storage::db::connect_startup(path).await.unwrap();
        assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM sessions WHERE title='old'").fetch_one(&db).await.unwrap(),7);
        let list = load_session_list(&db).await.unwrap();
        assert_eq!(list.len(),39);
        for (i,row) in list.iter().enumerate() {
            assert_eq!(row.session.id,format!("{prefix}{:02}",38-i));
            assert_eq!(row.session.title,"上传进度回退排查");
            assert_eq!(row.session.title_source,"generated");
        }
        db.close().await;
        let db = crate::storage::db::connect_startup(path).await.unwrap();
        assert_eq!(sqlx::query_scalar::<_,String>("SELECT cursor FROM dispatch_title_repair WHERE version=1").fetch_one(&db).await.unwrap(),"");
    }

    async fn create_materialization_schema(pool: &sqlx::SqlitePool) {
        sqlx::query(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                title_source TEXT NOT NULL DEFAULT 'legacy',
                cwd TEXT NOT NULL,
                endpoint_id TEXT,
                model_id TEXT NOT NULL,
                model_policy TEXT NOT NULL DEFAULT 'fixed',
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                total_input_tokens INTEGER NOT NULL DEFAULT 0,
                total_output_tokens INTEGER NOT NULL DEFAULT 0,
                parent_session_id TEXT,
                kind TEXT NOT NULL DEFAULT 'project',
                delivery_mode TEXT NOT NULL DEFAULT 'legacy' CHECK (delivery_mode IN ('thin','legacy')),
                reasoning_effort TEXT
            )",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE messages (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                role TEXT NOT NULL,
                content TEXT NOT NULL,
                endpoint_id TEXT,
                model_id TEXT,
                input_tokens INTEGER,
                output_tokens INTEGER,
                tool_calls TEXT,
                reasoning_content TEXT,
                completion_state TEXT,
                seq INTEGER,
                revision INTEGER NOT NULL DEFAULT 1,
                created_at INTEGER NOT NULL,
                FOREIGN KEY(session_id) REFERENCES sessions(id) ON DELETE CASCADE
            )",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE gate_events (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                kind TEXT NOT NULL,
                content TEXT NOT NULL,
                message_id TEXT,
                created_at INTEGER NOT NULL
            )",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE chat_plan_events (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                root_turn_id TEXT NOT NULL,
                revision INTEGER NOT NULL,
                plan_json TEXT NOT NULL,
                explanation TEXT,
                waiting_reason TEXT,
                next_action_owner TEXT NOT NULL DEFAULT 'system',
                change_reason TEXT,
                created_at INTEGER NOT NULL,
                UNIQUE(root_turn_id, revision)
            )",
        )
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn message_page_projects_unified_objective_state_into_turn_activity() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("open db");
        create_materialization_schema(&pool).await;
        sqlx::query(
            "CREATE TABLE objectives (
                id TEXT PRIMARY KEY,
                status TEXT NOT NULL,
                root_turn_id TEXT,
                resume_cursor TEXT,
                recovery_owner TEXT,
                next_observation_at INTEGER,
                last_progress_at INTEGER
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE chat_turn_state (
                root_turn_id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                revision INTEGER NOT NULL,
                phase TEXT NOT NULL,
                status TEXT NOT NULL,
                recent_activity_kind TEXT NOT NULL,
                recent_activity_label TEXT NOT NULL,
                waiting_reason TEXT,
                updated_at INTEGER NOT NULL,
                terminal_reason TEXT,
                turn_settled_at INTEGER,
                stream_closed_at INTEGER,
                terminal_revision INTEGER,
                objective_id TEXT
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO sessions (
                id, title, cwd, model_id, created_at, updated_at,
                total_input_tokens, total_output_tokens, kind
             ) VALUES ('objective-session', 'objective', '/tmp', 'model', 1, 1, 0, 0, 'project')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO messages (id, session_id, role, content, created_at)
             VALUES
               ('objective-root-old', 'objective-session', 'user', '完成并发布', 1),
               ('objective-root-current', 'objective-session', 'user', '继续收尾', 2)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO objectives (
                id, status, root_turn_id, resume_cursor, recovery_owner,
                next_observation_at, last_progress_at
             ) VALUES (
                'objective-1', 'waiting_system', 'objective-root-old',
                'objective-root-current', 'objective-supervisor', 42000, 41000
             )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO chat_turn_state (
                root_turn_id, session_id, revision, phase, status,
                recent_activity_kind, recent_activity_label, waiting_reason,
                updated_at, terminal_reason, turn_settled_at, stream_closed_at,
                terminal_revision, objective_id
             ) VALUES
               (
                 'objective-root-old', 'objective-session', 7, 'recovering', 'active',
                 'remediation', '已切换备用 route', '等待退避', 41500, NULL,
                 NULL, NULL, NULL, 'objective-1'
               ),
               (
                 'objective-root-current', 'objective-session', 9, 'waiting', 'waiting_system',
                 'technical_recovery_exhausted', '系统已登记故障',
                 'technical_recovery_exhausted', 43000,
                 'technical_recovery_exhausted', 42500, 42500, 9, 'objective-1'
               )",
        )
        .execute(&pool)
        .await
        .unwrap();

        let page = load_message_page(&pool, "objective-session", None, 8)
            .await
            .expect("load objective projection");
        assert_eq!(page.turn_states.len(), 2);
        let old = &page.turn_states[0];
        let state = &page.turn_states[1];
        assert!(!old.is_current_objective_turn);
        assert_eq!(old.turn_settled_at, None);
        assert!(state.is_current_objective_turn);
        assert_eq!(state.objective_id.as_deref(), Some("objective-1"));
        assert_eq!(state.objective_status.as_deref(), Some("waiting_system"));
        assert_eq!(
            state.recovery_owner.as_deref(),
            Some("objective-supervisor")
        );
        assert_eq!(state.next_observation_at, Some(42000));
        assert_eq!(state.last_progress_at, Some(41000));
        assert_eq!(state.turn_settled_at, Some(42500));
        assert_eq!(state.stream_closed_at, Some(42500));
        assert_eq!(state.terminal_revision, Some(9));
    }

    #[tokio::test]
    async fn message_page_preserves_legacy_turn_activity_without_objective_schema() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("open db");
        create_materialization_schema(&pool).await;
        sqlx::query(
            "CREATE TABLE chat_turn_state (
                root_turn_id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                revision INTEGER NOT NULL,
                phase TEXT NOT NULL,
                status TEXT NOT NULL,
                recent_activity_kind TEXT NOT NULL,
                recent_activity_label TEXT NOT NULL,
                waiting_reason TEXT,
                updated_at INTEGER NOT NULL,
                terminal_reason TEXT
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO sessions (
                id, title, cwd, model_id, created_at, updated_at,
                total_input_tokens, total_output_tokens, kind
             ) VALUES ('legacy-session', 'legacy', '/tmp', 'model', 1, 1, 0, 0, 'project')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO messages (id, session_id, role, content, created_at)
             VALUES ('legacy-root', 'legacy-session', 'user', '继续', 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO chat_turn_state (
                root_turn_id, session_id, revision, phase, status,
                recent_activity_kind, recent_activity_label, waiting_reason,
                updated_at, terminal_reason
             ) VALUES (
                'legacy-root', 'legacy-session', 3, 'working', 'active',
                'tool', '执行命令', NULL, 4, NULL
             )",
        )
        .execute(&pool)
        .await
        .unwrap();

        let page = load_message_page(&pool, "legacy-session", None, 8)
            .await
            .expect("legacy activity remains readable");
        assert_eq!(page.turn_states.len(), 1);
        let state = &page.turn_states[0];
        assert_eq!(state.recent_activity_label, "执行命令");
        assert!(state.objective_id.is_none());
        assert!(state.objective_status.is_none());
        assert!(state.recovery_owner.is_none());
        assert!(state.next_observation_at.is_none());
        assert!(state.last_progress_at.is_none());
    }

    #[tokio::test]
    async fn message_page_marks_gate_rejected_assistant_drafts_for_ui_filtering() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("open db");
        create_materialization_schema(&pool).await;
        sqlx::query(
            "INSERT INTO sessions (
                id, title, cwd, model_id, created_at, updated_at,
                total_input_tokens, total_output_tokens, kind
             ) VALUES ('dup', 'dup', '/tmp', 'model', 1, 1, 0, 0, 'project')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO messages (id, session_id, role, content, created_at)
             VALUES ('u1', 'dup', 'user', 'fix it', 1),
                    ('draft-final', 'dup', 'assistant', '已修复并发布：**v1.69.1**。', 2),
                    ('real-final', 'dup', 'assistant', '补充验证已通过。', 3)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO gate_events (id, session_id, kind, content, message_id, created_at)
             VALUES ('g1', 'dup', 'rejected_candidate', '', 'draft-final', 4)",
        )
        .execute(&pool)
        .await
        .unwrap();

        let page = load_message_page(&pool, "dup", None, 8)
            .await
            .expect("load page");
        let draft = page
            .messages
            .iter()
            .find(|message| message.id == "draft-final")
            .expect("draft-final row");
        assert_eq!(
            draft.completion_state.as_deref(),
            Some("rejected_candidate"),
            "UI can now filter withdrawn final summaries instead of rendering duplicate completed claims",
        );
        let real = page
            .messages
            .iter()
            .find(|message| message.id == "real-final")
            .expect("real-final row");
        assert!(real.completion_state.is_none());
    }

    #[tokio::test]
    async fn message_history_is_bounded_by_real_user_turn_and_cursor_stable() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("open db");
        create_materialization_schema(&pool).await;
        sqlx::query(
            "INSERT INTO sessions (
                id, title, cwd, model_id, created_at, updated_at,
                total_input_tokens, total_output_tokens, kind
             ) VALUES ('long', 'long', '/tmp', 'model', 1, 1, 0, 0, 'project')",
        )
        .execute(&pool)
        .await
        .unwrap();

        for turn in 0..12 {
            for (suffix, role, completion_state) in [
                ("user", "user", None),
                ("tool-declaration", "assistant", None),
                ("tool-replay", "tool", None),
                ("final", "assistant", None),
                ("gate", "user", Some("gate_warning")),
            ] {
                sqlx::query(
                    "INSERT INTO messages (
                        id, session_id, role, content, model_id, input_tokens,
                        output_tokens, tool_calls, reasoning_content,
                        completion_state, created_at
                     ) VALUES (?, 'long', ?, ?, NULL, NULL, NULL, NULL, NULL, ?, 1000)",
                )
                .bind(format!("{turn}-{suffix}"))
                .bind(role)
                .bind(format!("turn-{turn}-{suffix}"))
                .bind(completion_state)
                .execute(&pool)
                .await
                .unwrap();
            }
        }

        let newest = load_message_page(&pool, "long", None, 3)
            .await
            .expect("newest page");
        assert!(newest.has_more);
        assert!(newest.next_before_rowid.is_some());
        assert_eq!(newest.messages.first().unwrap().id, "9-user");
        assert_eq!(newest.messages.last().unwrap().id, "11-gate");
        assert_eq!(newest.messages.len(), 15);

        let older = load_message_page(&pool, "long", newest.next_before_rowid, 3)
            .await
            .expect("older page");
        assert_eq!(older.messages.first().unwrap().id, "6-user");
        assert_eq!(older.messages.last().unwrap().id, "8-gate");
        assert_eq!(older.messages.len(), 15);

        let newest_ids = newest
            .messages
            .iter()
            .map(|message| message.id.as_str())
            .collect::<std::collections::HashSet<_>>();
        assert!(
            older
                .messages
                .iter()
                .all(|message| !newest_ids.contains(message.id.as_str())),
            "cursor pages must not overlap even when every created_at is identical",
        );
    }

    #[tokio::test]
    async fn message_page_restores_latest_plan_with_bounded_wait_history() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("open db");
        create_materialization_schema(&pool).await;
        sqlx::query(
            "INSERT INTO sessions (
                id, title, cwd, model_id, created_at, updated_at,
                total_input_tokens, total_output_tokens, kind
             ) VALUES ('plan-session', 'plan', '/tmp', 'model', 1, 1, 0, 0, 'project')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO messages (id, session_id, role, content, created_at)
             VALUES ('root-plan', 'plan-session', 'user', 'run', 1),
                    ('final-plan', 'plan-session', 'assistant', 'done', 5)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let steps = |status: &str| {
            serde_json::json!([
                {
                    "id": "inspect",
                    "title": "确认",
                    "kind": "analysis",
                    "status": status,
                    "external_job_id": null
                },
                {
                    "id": "verify",
                    "title": "验证",
                    "kind": "verification",
                    "status": if status == "completed" { "completed" } else { "pending" },
                    "external_job_id": null
                }
            ])
            .to_string()
        };
        for (revision, status, waiting_reason, next_action_owner) in [
            (1_i64, "in_progress", None, "system"),
            (2_i64, "in_progress", Some("等待 CI"), "external"),
            (3_i64, "completed", Some("等待 required checks"), "external"),
        ] {
            sqlx::query(
                "INSERT INTO chat_plan_events (
                    id, session_id, root_turn_id, revision, plan_json,
                    waiting_reason, next_action_owner, created_at
                 ) VALUES (?, 'plan-session', 'root-plan', ?, ?, ?, ?, ?)",
            )
            .bind(format!("event-{revision}"))
            .bind(revision)
            .bind(steps(status))
            .bind(waiting_reason)
            .bind(next_action_owner)
            .bind(revision)
            .execute(&pool)
            .await
            .unwrap();
        }

        let page = load_message_page(&pool, "plan-session", None, 8)
            .await
            .expect("load page");
        assert_eq!(page.plans.len(), 1);
        assert_eq!(page.plans[0].revision, 3);
        assert_eq!(
            page.plans[0].waiting_history,
            vec!["等待 CI", "等待 required checks"]
        );
        assert_eq!(
            page.plans[0].next_action_owner,
            codefactory_agent_loop::types::NextActionOwner::External,
        );
        assert!(serde_json::to_vec(&page).unwrap().len() <= MAX_MESSAGE_PAGE_SERIALIZED_BYTES);
    }

    #[tokio::test]
    async fn message_page_restores_plan_even_after_many_newer_events() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("open db");
        create_materialization_schema(&pool).await;
        sqlx::query(
            "INSERT INTO sessions (
                id, title, cwd, model_id, created_at, updated_at,
                total_input_tokens, total_output_tokens, kind
             ) VALUES ('old-plan-session', 'plan', '/tmp', 'model', 1, 1, 0, 0, 'project')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO messages (id, session_id, role, content, created_at)
             VALUES ('old-root', 'old-plan-session', 'user', 'run', 1),
                    ('old-final', 'old-plan-session', 'assistant', 'done', 2)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let steps = serde_json::json!([
            {
                "id": "inspect",
                "title": "确认",
                "kind": "analysis",
                "status": "completed",
                "external_job_id": null
            },
            {
                "id": "verify",
                "title": "验证",
                "kind": "verification",
                "status": "completed",
                "external_job_id": null
            }
        ])
        .to_string();
        sqlx::query(
            "INSERT INTO chat_plan_events (
                id, session_id, root_turn_id, revision, plan_json, created_at
             ) VALUES ('old-event', 'old-plan-session', 'old-root', 1, ?, 3)",
        )
        .bind(&steps)
        .execute(&pool)
        .await
        .unwrap();
        for revision in 1_i64..=600 {
            sqlx::query(
                "INSERT INTO chat_plan_events (
                    id, session_id, root_turn_id, revision, plan_json, created_at
                 ) VALUES (?, 'old-plan-session', 'newer-root', ?, ?, ?)",
            )
            .bind(format!("newer-event-{revision}"))
            .bind(revision)
            .bind(&steps)
            .bind(10 + revision)
            .execute(&pool)
            .await
            .unwrap();
        }

        let page = load_message_page(&pool, "old-plan-session", None, 8)
            .await
            .expect("load page");
        assert_eq!(page.plans.len(), 1);
        assert_eq!(page.plans[0].root_turn_id, "old-root");
    }

    #[tokio::test]
    async fn a_single_pathological_turn_is_hard_bounded_by_raw_rows() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("open db");
        create_materialization_schema(&pool).await;
        sqlx::query(
            "INSERT INTO sessions (
                id, title, cwd, model_id, created_at, updated_at,
                total_input_tokens, total_output_tokens, kind
             ) VALUES ('huge', 'huge', '/tmp', 'model', 1, 1, 0, 0, 'project')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO messages (id, session_id, role, content, created_at)
             VALUES ('huge-user', 'huge', 'user', 'start', 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        for index in 0..1_000 {
            sqlx::query(
                "INSERT INTO messages (id, session_id, role, content, created_at)
                 VALUES (?, 'huge', 'tool', ?, 1)",
            )
            .bind(format!("tool-{index}"))
            .bind(
                serde_json::json!({
                    "tool_call_id": format!("call-{index}"),
                    "content": format!("result-{index}"),
                    "status": "done"
                })
                .to_string(),
            )
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO messages (id, session_id, role, content, created_at)
             VALUES ('huge-final', 'huge', 'assistant', ?, 1)",
        )
        .bind("x".repeat(3 * 1024 * 1024))
        .execute(&pool)
        .await
        .unwrap();

        let mut cursor = None;
        let mut previous_cursor = i64::MAX;
        let mut all_ids = std::collections::HashSet::new();
        let mut page_count = 0;
        loop {
            let page = load_message_page(&pool, "huge", cursor, 8)
                .await
                .expect("bounded giant-turn page");
            page_count += 1;
            assert!(page.messages.len() <= MAX_MESSAGE_PAGE_ROWS as usize);
            assert!(serde_json::to_vec(&page).unwrap().len() <= MAX_MESSAGE_PAGE_SERIALIZED_BYTES);
            for message in &page.messages {
                assert!(
                    all_ids.insert(message.id.clone()),
                    "cursor pages must never overlap",
                );
                if message.role == "tool" {
                    serde_json::from_str::<serde_json::Value>(&message.content)
                        .expect("tool replay remains valid JSON");
                }
            }
            if page_count == 1 {
                assert!(page.truncated);
                assert_eq!(page.messages.last().unwrap().id, "huge-final");
                assert!(page.messages.last().unwrap().content.len() <= MAX_MESSAGE_FIELD_BYTES);
            }
            if !page.has_more {
                assert!(page.next_before_rowid.is_none());
                break;
            }
            let next = page.next_before_rowid.expect("has_more cursor");
            assert!(next < previous_cursor, "cursor must strictly decrease");
            previous_cursor = next;
            cursor = Some(next);
        }
        assert_eq!(page_count, 3);
        assert_eq!(all_ids.len(), 1_002);
        assert!(all_ids.contains("huge-user"));
        assert!(all_ids.contains("huge-final"));
    }

    #[tokio::test]
    async fn newest_page_freezes_its_upper_rowid_before_concurrent_appends() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("open db");
        create_materialization_schema(&pool).await;
        sqlx::query(
            "INSERT INTO sessions (
                id, title, cwd, model_id, created_at, updated_at,
                total_input_tokens, total_output_tokens, kind
             ) VALUES ('concurrent', 'concurrent', '/tmp', 'model', 1, 1, 0, 0, 'project')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO messages (id, session_id, role, content, created_at)
             VALUES ('concurrent-user', 'concurrent', 'user', 'start', 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        for index in 0..398 {
            sqlx::query(
                "INSERT INTO messages (id, session_id, role, content, created_at)
                 VALUES (?, 'concurrent', 'tool', '{}', 1)",
            )
            .bind(format!("before-{index}"))
            .execute(&pool)
            .await
            .unwrap();
        }
        let fixed_upper = sqlx::query_scalar::<_, i64>(
            "SELECT MAX(rowid) + 1 FROM messages WHERE session_id = 'concurrent'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();

        for index in 0..20 {
            sqlx::query(
                "INSERT INTO messages (id, session_id, role, content, created_at)
                 VALUES (?, 'concurrent', 'tool', '{}', 1)",
            )
            .bind(format!("late-{index}"))
            .execute(&pool)
            .await
            .unwrap();
        }

        let frozen = load_message_page_below(&pool, "concurrent", fixed_upper, 8)
            .await
            .expect("frozen snapshot page");
        assert_eq!(frozen.messages.len(), 399);
        assert!(frozen
            .messages
            .iter()
            .all(|message| !message.id.starts_with("late-")));

        let refreshed = load_message_page(&pool, "concurrent", None, 8)
            .await
            .expect("new request sees appended rows");
        assert_eq!(refreshed.messages.len(), MAX_MESSAGE_PAGE_ROWS as usize);
        assert!(refreshed
            .messages
            .iter()
            .any(|message| message.id == "late-19"));
    }

    #[tokio::test]
    async fn oversized_tool_fields_stay_valid_and_the_full_page_is_under_two_mib() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("open db");
        create_materialization_schema(&pool).await;
        sqlx::query(
            "INSERT INTO sessions (
                id, title, cwd, model_id, created_at, updated_at,
                total_input_tokens, total_output_tokens, kind
             ) VALUES ('payload', 'payload', '/tmp', 'model', 1, 1, 0, 0, 'project')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO messages (id, session_id, role, content, created_at)
             VALUES ('payload-user', 'payload', 'user', 'start', 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let huge_args = "参".repeat(MAX_MESSAGE_FIELD_BYTES);
        let tool_calls = serde_json::json!([{
            "id": "call-huge",
            "type": "function",
            "function": { "name": "bash", "arguments": huge_args }
        }])
        .to_string();
        sqlx::query(
            "INSERT INTO messages (
                id, session_id, role, content, tool_calls, reasoning_content, created_at
             ) VALUES ('payload-declaration', 'payload', 'assistant', '', ?, ?, 2)",
        )
        .bind(tool_calls)
        .bind("private reasoning".repeat(100_000))
        .execute(&pool)
        .await
        .unwrap();
        let replay = serde_json::json!({
            "tool_call_id": "call-huge",
            "content": "x".repeat(MAX_MESSAGE_FIELD_BYTES * 2),
            "status": "done"
        })
        .to_string();
        sqlx::query(
            "INSERT INTO messages (id, session_id, role, content, created_at)
             VALUES ('payload-replay', 'payload', 'tool', ?, 3)",
        )
        .bind(replay)
        .execute(&pool)
        .await
        .unwrap();

        let page = load_message_page(&pool, "payload", None, 8)
            .await
            .expect("bounded payload page");
        assert!(page.truncated);
        assert!(page
            .messages
            .iter()
            .all(|message| message.reasoning_content.is_none()));
        assert_eq!(page.messages[1].tool_calls.as_deref(), Some("[]"));
        let replay: serde_json::Value =
            serde_json::from_str(&page.messages[2].content).expect("valid replay JSON");
        assert_eq!(replay["tool_call_id"], "call-huge");
        assert_eq!(replay["content"], PAYLOAD_OMITTED);
        assert!(serde_json::to_vec(&page).unwrap().len() <= MAX_MESSAGE_PAGE_SERIALIZED_BYTES);
        let multilingual = "你".repeat(MAX_MESSAGE_FIELD_BYTES);
        let preview = truncate_utf8(&multilingual, MAX_MESSAGE_FIELD_BYTES);
        assert!(preview.len() <= MAX_MESSAGE_FIELD_BYTES);
        assert!(preview.is_char_boundary(preview.len()));
        for non_object in [
            serde_json::to_string(&vec!["x".repeat(MAX_MESSAGE_FIELD_BYTES)]).unwrap(),
            serde_json::to_string(&"x".repeat(MAX_MESSAGE_FIELD_BYTES)).unwrap(),
        ] {
            let bounded = bound_replay_content(&non_object, MAX_MESSAGE_FIELD_BYTES);
            let parsed: serde_json::Value =
                serde_json::from_str(&bounded).expect("fallback remains valid JSON");
            assert!(parsed.is_object());
            assert_eq!(parsed["content"], PAYLOAD_OMITTED);
        }
    }

    #[test]
    fn new_session_model_falls_back_to_the_active_model_for_the_current_endpoint() {
        let mut settings = crate::config::Settings::default();
        settings.default_endpoint = "deepseek".into();
        settings.endpoints.insert(
            "deepseek".into(),
            crate::config::settings::Endpoint {
                base_url: "https://api.deepseek.com".into(),
                key_ref: Some("codefactory.endpoint.deepseek".into()),
                api_style: crate::config::settings::ApiStyle::Openai,
                custom_models: vec![],
                active_model: Some("deepseek-v4-pro".into()),
            },
        );

        let resolved = resolve_new_session_model(&settings, "anthropic/claude-opus-4-7");

        assert_eq!(resolved.as_deref(), Some("deepseek-v4-pro"));
    }
}

/// M151：导出单个会话「为什么卡住」的全部事实依据（脱敏，不含消息正文）。
#[tauri::command]
pub async fn session_diagnostics(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<crate::agent::objective_diagnostics::SessionDiagnostics, AppError> {
    let db = state.db.read().await.clone();
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "unknown".into());
    crate::agent::objective_diagnostics::collect(
        &db,
        session_id.trim(),
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        shell.as_str(),
    )
    .await
    .map_err(|error| AppError::Other(format!("会话诊断生成失败：{error}")))
}

/// M151：把没有活执行者的会话拉回可用状态；有活执行者时拒绝。
#[tauri::command]
pub async fn reset_session_state(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<crate::agent::objective_diagnostics::ResetOutcome, AppError> {
    let db = state.db.read().await.clone();
    crate::agent::objective_diagnostics::reset_session_state(&db, session_id.trim())
        .await
        .map_err(|error| AppError::Other(format!("会话状态重置失败：{error}")))
}

#[cfg(test)]
mod m200_tests {
    use super::*;

    #[test]
    fn m200_dispatch_identity_is_stable_valid_uuid_and_key_scoped() {
        let (session, message) = dispatch_identity("synthetic-key");
        assert_eq!((session.clone(), message.clone()), dispatch_identity("synthetic-key"));
        assert_ne!(session, dispatch_identity("other-key").0);
        assert!(Uuid::parse_str(&session).is_ok() && Uuid::parse_str(&message).is_ok());
        assert_ne!(session, message);
    }

    #[tokio::test]
    async fn m200_repeated_key_reuses_one_session_and_one_message_and_rejects_reuse_for_other_work() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1)
            .connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql("CREATE TABLE sessions (id TEXT PRIMARY KEY, title TEXT NOT NULL, title_source TEXT NOT NULL DEFAULT 'legacy', cwd TEXT NOT NULL, endpoint_id TEXT, model_id TEXT NOT NULL, model_policy TEXT NOT NULL DEFAULT 'fixed', created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, total_input_tokens INTEGER NOT NULL DEFAULT 0, total_output_tokens INTEGER NOT NULL DEFAULT 0, parent_session_id TEXT, kind TEXT NOT NULL DEFAULT 'project', delivery_mode TEXT NOT NULL DEFAULT 'legacy', reasoning_effort TEXT);
            CREATE TABLE messages (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, role TEXT NOT NULL, content TEXT NOT NULL, created_at INTEGER NOT NULL);")
            .execute(&pool).await.unwrap();
        let (session, message) = dispatch_identity("synthetic-key");
        let first = materialize_session_and_first_message(&pool, &session, "project", "/synthetic", "model", "model", "fixed", &message, "synthetic task", 1).await.unwrap();
        let again = materialize_session_and_first_message(&pool, &session, "project", "/synthetic", "model", "model", "fixed", &message, "synthetic task", 2).await.unwrap();
        assert_eq!(first.id, again.id);
        let counts: (i64, i64) = sqlx::query_as("SELECT (SELECT COUNT(*) FROM sessions), (SELECT COUNT(*) FROM messages)").fetch_one(&pool).await.unwrap();
        assert_eq!(counts, (1, 1), "a retry must not duplicate the session or its first message");
        let mismatch = materialize_session_and_first_message(&pool, &session, "project", "/synthetic", "model", "model", "fixed", &message, "different task", 3).await;
        assert!(mismatch.is_err(), "one key must not silently deduplicate unrelated work");
    }
}
