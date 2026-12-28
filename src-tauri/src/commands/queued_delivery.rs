// SPDX-License-Identifier: Apache-2.0
//! M236: durable queue for sends that arrive while a turn is already running.
//!
//! ## Why this exists
//!
//! `dispatch send` with `mode: "queue"` used to answer `status: "queued"`
//! while only writing into `runtime[sessionId].queue` — an in-memory array in
//! the renderer. Nothing was persisted and nothing but the *same* renderer
//! observing a `turn_settled` event for that session ever drained it. On the
//! 2026-11-05 incident the turn ended through a scheduled wake-up path, that
//! drain never fired, and the message disappeared with no error anywhere.
//!
//! The queue is now a row set in the app database:
//!
//! * `queued`     — accepted, must be delivered
//! * `delivering` — handed to the renderer, delivery not yet confirmed
//! * `delivered`  — the message started a real turn
//! * `failed`     — terminal, with a human-readable reason
//!
//! Claiming is atomic (`UPDATE ... WHERE status='queued'`), so two drains can
//! race without delivering twice, and a restart re-reads the same rows instead
//! of losing them. `root_turn_id` is minted at enqueue time, which keeps the
//! exact-once identity of the message across process restarts.

use serde::Serialize;
use sqlx::{Row, SqlitePool};
use tauri::{command, State};

use crate::errors::AppError;
use crate::AppState;

/// Same cap the UI enforces, applied server-side so the durable queue cannot
/// grow without bound when a caller enqueues in a loop.
pub const QUEUED_DISPATCH_MAX: i64 = 5;

/// A `delivering` row older than this is treated as an interrupted hand-off and
/// returned to `queued` instead of being stranded.
pub const DELIVERING_STALE_MS: i64 = 300_000;

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct QueuedDispatchMessage {
    pub id: String,
    pub session_id: String,
    pub content: String,
    pub client_message_id: String,
    pub root_turn_id: String,
    pub status: String,
    pub attempts: i64,
    pub created_at: i64,
    pub updated_at: i64,
    pub delivered_at: Option<i64>,
    pub failure_reason: Option<String>,
    /// 1-based position inside the pending queue; `None` once terminal.
    pub position: Option<i64>,
}

pub async fn ensure_schema(db: &SqlitePool) -> Result<(), AppError> {
    // The client-message index is created last, after the legacy rows are
    // backfilled. Once it exists, queue observers need only a read snapshot.
    let ready: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='index' AND tbl_name='queued_dispatch_messages' AND name='idx_queued_dispatch_client_message')")
        .fetch_one(db).await?;
    if ready { return Ok(()); }
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS queued_dispatch_messages (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            content TEXT NOT NULL,
            root_turn_id TEXT NOT NULL,
            status TEXT NOT NULL,
            attempts INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            delivered_at INTEGER,
            failure_reason TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_queued_dispatch_pending
            ON queued_dispatch_messages(session_id, status, created_at);",
    )
    .execute(db)
    .await?;
    let _ = sqlx::query(
        "ALTER TABLE queued_dispatch_messages ADD COLUMN client_message_id TEXT",
    )
    .execute(db)
    .await;
    // Pre-client queues can contain repeated roots. Prefer an existing
    // explicit key to a backfill, including after a partial old migration.
    // Disambiguate storage keys only. Never invent new turn identities.
    sqlx::query(
        "WITH ranked AS (
            SELECT rowid AS rid, ROW_NUMBER() OVER (
                PARTITION BY session_id, COALESCE(NULLIF(client_message_id,''), root_turn_id)
                ORDER BY CASE WHEN client_message_id IS NULL OR client_message_id='' THEN 2
                              WHEN client_message_id=root_turn_id THEN 1 ELSE 0 END, rowid
            ) AS ordinal FROM queued_dispatch_messages
         )
         UPDATE queued_dispatch_messages
         SET client_message_id = CASE WHEN root_turn_id='' OR rowid IN (SELECT rid FROM ranked WHERE ordinal>1)
             THEN 'legacy:' || lower(hex(randomblob(16))) ELSE root_turn_id END
         WHERE client_message_id IS NULL OR client_message_id=''
            OR (client_message_id=root_turn_id AND rowid IN (SELECT rid FROM ranked WHERE ordinal>1))",
    )
    .execute(db)
    .await?;
    sqlx::raw_sql(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_queued_dispatch_client_message
            ON queued_dispatch_messages(session_id, client_message_id);",
    )
    .execute(db)
    .await?;
    Ok(())
}

fn row_to_message(row: &sqlx::sqlite::SqliteRow, position: Option<i64>) -> QueuedDispatchMessage {
    QueuedDispatchMessage {
        id: row.get("id"),
        session_id: row.get("session_id"),
        content: row.get("content"),
        client_message_id: row.get("client_message_id"),
        root_turn_id: row.get("root_turn_id"),
        status: row.get("status"),
        attempts: row.get("attempts"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
        delivered_at: row.get::<Option<i64>, _>("delivered_at"),
        failure_reason: row.get::<Option<String>, _>("failure_reason"),
        position,
    }
}

// A retry may have a different client key. Honor accepted turns and explicit
// PM stops for this root only. Other failures and normal completion do not
// prevent a follow-up.
async fn terminal_for_root(
    tx: &mut sqlx::SqliteConnection,
    session_id: &str,
    root: &str,
) -> Result<Option<QueuedDispatchMessage>, AppError> {
    let row = sqlx::query(
        "SELECT * FROM queued_dispatch_messages
         WHERE session_id=? AND root_turn_id=? AND
            (status='delivered' OR (status='failed' AND failure_reason='blocked'
             AND (client_message_id GLOB 'pm-start:*' OR client_message_id GLOB 'pm-message:*')))
         ORDER BY (status='delivered') DESC, rowid LIMIT 1",
    )
    .bind(session_id)
    .bind(root)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else { return Ok(None) };
    let receipt = row_to_message(&row, None);
    if receipt.status == "failed" {
        let worker: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=? AND kind='pm_worker')",
        )
        .bind(session_id)
        .fetch_one(tx)
        .await?;
        if !worker { return Ok(None); }
    }
    Ok(Some(receipt))
}

/// Persist a message that must be delivered after the running turn.
///
/// Returns only after the row is committed, so a `queued` answer from
/// `dispatch send` is a durability promise rather than a memory promise.
pub async fn enqueue(
    db: &SqlitePool,
    session_id: &str,
    content: &str,
    client_message_id: &str,
    root_turn_id: Option<&str>,
) -> Result<QueuedDispatchMessage, AppError> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return Err(AppError::Other("queued message cannot be empty".into()));
    }
    if client_message_id.trim().is_empty() {
        return Err(AppError::Other("queued client message id cannot be empty".into()));
    }
    ensure_schema(db).await?;
    let mut tx = crate::storage::db::begin_write(db).await?;
    let message = enqueue_in(&mut tx, session_id, trimmed, client_message_id, root_turn_id).await?;
    tx.commit().await?;
    Ok(message)
}

pub(super) async fn enqueue_in(
    mut tx: &mut sqlx::SqliteConnection,
    session_id: &str,
    trimmed: &str,
    client_message_id: &str,
    root_turn_id: Option<&str>,
) -> Result<QueuedDispatchMessage, AppError> {
    if root_turn_id.is_some_and(|root| root.trim().is_empty()) {
        return Err(AppError::Other("queued message has no root turn id".into()));
    }
    if trimmed.is_empty() || client_message_id.trim().is_empty() {
        return Err(AppError::Other("queued message or key cannot be empty".into()));
    }
    if let Some(row) = sqlx::query(
        "SELECT * FROM queued_dispatch_messages WHERE session_id=? AND client_message_id=?",
    )
    .bind(session_id)
    .bind(client_message_id)
    .fetch_optional(&mut *tx)
    .await?
    {
        let existing = row_to_message(&row, None);
        // Internal event producers can replay a stable key with regenerated
        // text; keep the first receipt. An explicit root binds exact input.
        if root_turn_id.is_some_and(|root| root != existing.root_turn_id || existing.content != trimmed) {
            return Err(AppError::Other("queued message identity/content mismatch".into()));
        }
        return Ok(existing);
    }
    if let Some(root) = root_turn_id {
        if let Some(receipt) = terminal_for_root(tx, session_id, root).await? {
            if receipt.status == "failed" {
                return Err(AppError::Other("stopped worker dispatch".into()));
            }
            if receipt.content != trimmed {
                return Err(AppError::Other("queued message identity/content mismatch".into()));
            }
            return Ok(receipt);
        }
    }
    let pending: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM queued_dispatch_messages \
         WHERE session_id=? AND status IN ('queued','delivering')",
    )
    .bind(session_id)
    .fetch_one(&mut *tx)
    .await?;
    if pending >= QUEUED_DISPATCH_MAX {
        return Err(AppError::Other(QUEUE_FULL.to_string()));
    }
    let id = uuid::Uuid::new_v4().to_string();
    let root_turn_id = root_turn_id
        .map(str::to_string)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let at = now_ms();
    sqlx::query(
        "INSERT INTO queued_dispatch_messages \
         (id, session_id, content, client_message_id, root_turn_id, status, attempts, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, 'queued', 0, ?, ?)",
    )
    .bind(&id)
    .bind(session_id)
    .bind(trimmed)
    .bind(client_message_id)
    .bind(&root_turn_id)
    .bind(at)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    Ok(QueuedDispatchMessage {
        id,
        session_id: session_id.to_string(),
        content: trimmed.to_string(),
        client_message_id: client_message_id.to_string(),
        root_turn_id,
        status: "queued".into(),
        attempts: 0,
        created_at: at,
        updated_at: at,
        delivered_at: None,
        failure_reason: None,
        position: Some(pending + 1),
    })
}

pub async fn pending(
    db: &SqlitePool,
    session_id: &str,
) -> Result<Vec<QueuedDispatchMessage>, AppError> {
    ensure_schema(db).await?;
    let rows = sqlx::query(
        "SELECT * FROM queued_dispatch_messages \
         WHERE session_id=? AND status IN ('queued','delivering') ORDER BY created_at, rowid",
    )
    .bind(session_id)
    .fetch_all(db)
    .await?;
    Ok(rows
        .iter()
        .enumerate()
        .map(|(index, row)| row_to_message(row, Some(index as i64 + 1)))
        .collect())
}

/// Take the oldest pending message for this session, or `None` when there is
/// nothing to deliver. Stale hand-offs are returned to `queued` first so a
/// crashed renderer cannot strand a message in `delivering` forever.
pub async fn claim_next(
    db: &SqlitePool,
    session_id: &str,
) -> Result<Option<QueuedDispatchMessage>, AppError> {
    claim_next_inner(db, session_id, false).await
}

pub(crate) async fn claim_next_background(
    db: &SqlitePool,
    session_id: &str,
) -> Result<Option<QueuedDispatchMessage>, AppError> {
    claim_next_inner(db, session_id, true).await
}

async fn claim_next_inner(
    db: &SqlitePool,
    session_id: &str,
    exclusive: bool,
) -> Result<Option<QueuedDispatchMessage>, AppError> {
    ensure_schema(db).await?;
    // Keep stale recovery, duplicate settlement and the next claim on the
    // same snapshot as the writer that admits a turn.
    let mut tx = crate::storage::db::begin_write(db).await?;
    let at = now_ms();
    sqlx::query(
        "UPDATE queued_dispatch_messages SET status='queued', updated_at=? \
         WHERE session_id=? AND status='delivering' AND updated_at<?",
    )
    .bind(at)
    .bind(session_id)
    .bind(at - DELIVERING_STALE_MS)
    .execute(&mut *tx)
    .await?;

    let row = loop {
        let row = sqlx::query(
            "SELECT * FROM queued_dispatch_messages \
             WHERE session_id=? AND status='queued' ORDER BY created_at, rowid LIMIT 1",
        )
        .bind(session_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            tx.commit().await?;
            return Ok(None);
        };
        // Admission would mint a new id for a blank root, losing the original
        // claim. Never replay it or borrow a receipt from another blank row.
        let root: &str = row.get("root_turn_id");
        let (reason, delivered_at) = if root.trim().is_empty() {
            (Some("queued message has no root turn id"), None)
        } else {
            let Some(receipt) = terminal_for_root(&mut tx, session_id, root).await? else {
                break row;
            };
            if receipt.status == "failed" {
                (Some("blocked"), None)
            } else if receipt.content != row.get::<&str, _>("content") {
                (Some("queued message identity/content mismatch"), None)
            } else {
                (None, receipt.delivered_at)
            }
        };
        sqlx::query(
            "UPDATE queued_dispatch_messages
             SET status=?, delivered_at=?, failure_reason=?, updated_at=?
             WHERE id=? AND status='queued'",
        )
        .bind(if reason.is_none() { "delivered" } else { "failed" })
        .bind(delivered_at)
        .bind(reason)
        .bind(at)
        .bind(row.get::<&str, _>("id"))
        .execute(&mut *tx)
        .await?;
    };
    let id: String = row.get("id");
    let claimed = sqlx::query(
        "UPDATE queued_dispatch_messages \
         SET status='delivering', attempts=attempts+1, updated_at=? WHERE id=? AND status='queued'\
         AND (NOT ? OR NOT EXISTS (SELECT 1 FROM queued_dispatch_messages WHERE session_id=? AND status='delivering'))",
    )
    .bind(at)
    .bind(&id)
    .bind(exclusive)
    .bind(session_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    if claimed.rows_affected() != 1 {
        // Another drain won the race; the caller will be woken by its own turn.
        return Ok(None);
    }
    let mut message = row_to_message(&row, None);
    message.status = "delivering".into();
    message.attempts += 1;
    message.updated_at = at;
    Ok(Some(message))
}

pub async fn mark_delivered(
    db: &SqlitePool,
    session_id: &str,
    id: &str,
) -> Result<QueuedDispatchMessage, AppError> {
    ensure_schema(db).await?;
    let at = now_ms();
    let updated = sqlx::query(
        "UPDATE queued_dispatch_messages \
         SET status='delivered', delivered_at=?, updated_at=?, failure_reason=NULL \
         WHERE id=? AND session_id=? AND status IN ('queued','delivering')",
    )
    .bind(at)
    .bind(at)
    .bind(id)
    .bind(session_id)
    .execute(db)
    .await?;
    if updated.rows_affected() == 0 {
        // Idempotent: already delivered (or already failed) is not an error.
        return status_of(db, session_id, id)
            .await?
            .ok_or_else(|| AppError::Other(format!("queued message {id} does not exist")));
    }
    status_of(db, session_id, id)
        .await?
        .ok_or_else(|| AppError::Other(format!("queued message {id} does not exist")))
}

pub async fn mark_failed(
    db: &SqlitePool,
    session_id: &str,
    id: &str,
    reason: &str,
) -> Result<QueuedDispatchMessage, AppError> {
    ensure_schema(db).await?;
    let at = now_ms();
    sqlx::query(
        "UPDATE queued_dispatch_messages \
         SET status='failed', failure_reason=?, updated_at=? \
         WHERE id=? AND session_id=? AND status IN ('queued','delivering')",
    )
    .bind(reason)
    .bind(at)
    .bind(id)
    .bind(session_id)
    .execute(db)
    .await?;
    status_of(db, session_id, id)
        .await?
        .ok_or_else(|| AppError::Other(format!("queued message {id} does not exist")))
}

/// R4/R6: a session that ended (stopped by the user, or cancelled) must not
/// leave messages silently parked. They become visible terminal failures.
pub async fn fail_pending(
    db: &SqlitePool,
    session_id: &str,
    reason: &str,
) -> Result<Vec<QueuedDispatchMessage>, AppError> {
    ensure_schema(db).await?;
    let rows = pending(db, session_id).await?;
    for row in &rows {
        mark_failed(db, session_id, &row.id, reason).await?;
    }
    Ok(rows)
}

pub async fn status_of(
    db: &SqlitePool,
    session_id: &str,
    id: &str,
) -> Result<Option<QueuedDispatchMessage>, AppError> {
    ensure_schema(db).await?;
    let row = sqlx::query("SELECT * FROM queued_dispatch_messages WHERE id=? AND session_id=?")
        .bind(id)
        .bind(session_id)
        .fetch_optional(db)
        .await?;
    let Some(row) = row else { return Ok(None) };
    let status: String = row.get("status");
    let position = if status == "queued" || status == "delivering" {
        let created_at: i64 = row.get("created_at");
        let ahead: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM queued_dispatch_messages \
             WHERE session_id=? AND status IN ('queued','delivering')
               AND (created_at, rowid) < (?, (SELECT rowid FROM queued_dispatch_messages WHERE id=?))",
        )
        .bind(session_id)
        .bind(created_at)
        .bind(id)
        .fetch_one(db)
        .await?;
        Some(ahead + 1)
    } else {
        None
    };
    Ok(Some(row_to_message(&row, position)))
}

/// Sessions that still owe a delivery — used on app start so a restart (T3)
/// resumes instead of forgetting.
pub async fn sessions_with_pending(db: &SqlitePool) -> Result<Vec<String>, AppError> {
    ensure_schema(db).await?;
    let rows = sqlx::query(
        "SELECT DISTINCT session_id FROM queued_dispatch_messages \
         WHERE status IN ('queued','delivering')",
    )
    .fetch_all(db)
    .await?;
    Ok(rows.iter().map(|row| row.get("session_id")).collect())
}

/// R3: does this session owe a *fresh* user message? A scheduled wake-up must
/// give way to it instead of talking over the user. Stale rows (older than
/// `window_ms`) stop blocking so a message nobody could deliver never freezes
/// the wake-up schedule forever.
pub async fn has_fresh_pending(
    db: &SqlitePool,
    session_id: &str,
    now_ms: i64,
    window_ms: i64,
) -> bool {
    if ensure_schema(db).await.is_err() {
        return false;
    }
    let fresh: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM queued_dispatch_messages \
         WHERE session_id=? AND status IN ('queued','delivering') AND created_at>=?",
    )
    .bind(session_id)
    .bind(now_ms.saturating_sub(window_ms))
    .fetch_one(db)
    .await
    .unwrap_or(0);
    fresh > 0
}

pub(crate) async fn restore_interrupted_claims(db: &SqlitePool) -> Result<(), AppError> {
    ensure_schema(db).await?;
    sqlx::query("UPDATE queued_dispatch_messages SET status='queued' WHERE status='delivering'")
        .execute(db).await?;
    Ok(())
}

pub(crate) async fn release_claim(db: &SqlitePool, row: &QueuedDispatchMessage) -> Result<(), AppError> {
    sqlx::query("UPDATE queued_dispatch_messages SET status='queued' WHERE id=? AND status='delivering' AND attempts=?")
        .bind(&row.id).bind(row.attempts).execute(db).await?;
    Ok(())
}

pub const QUEUE_FULL: &str = "queue is full";

#[command]
pub async fn enqueue_queued_dispatch_message(
    session_id: String,
    content: String,
    client_message_id: String,
    root_turn_id: Option<String>,
    state: State<'_, AppState>,
) -> Result<QueuedDispatchMessage, AppError> {
    let db = state.db.read().await.clone();
    enqueue(&db, &session_id, &content, &client_message_id, root_turn_id.as_deref()).await
}

#[command]
pub async fn list_queued_dispatch_messages(
    session_id: String,
    state: State<'_, AppState>,
) -> Result<Vec<QueuedDispatchMessage>, AppError> {
    let db = state.db.read().await.clone();
    pending(&db, &session_id).await
}

pub async fn history(
    db: &SqlitePool,
    session_id: Option<&str>,
) -> Result<Vec<QueuedDispatchMessage>, AppError> {
    ensure_schema(db).await?;
    let rows = if let Some(session_id) = session_id {
        sqlx::query(
            "SELECT * FROM queued_dispatch_messages WHERE session_id=? ORDER BY created_at, rowid",
        )
        .bind(session_id)
        .fetch_all(db)
        .await?
    } else {
        sqlx::query("SELECT * FROM queued_dispatch_messages ORDER BY created_at, rowid")
            .fetch_all(db)
            .await?
    };
    Ok(rows.iter().map(|row| row_to_message(row, None)).collect())
}

#[command]
pub async fn list_queued_dispatch_message_history(
    session_id: Option<String>,
    state: State<'_, AppState>,
) -> Result<Vec<QueuedDispatchMessage>, AppError> {
    let db = state.db.read().await.clone();
    history(&db, session_id.as_deref()).await
}

// The renderer can resume a session between a background claim and turn
// admission. Both consumers must honor the same in-flight handoff.
pub(super) async fn claim_next_for_renderer(
    db: &SqlitePool,
    session_id: &str,
) -> Result<Option<QueuedDispatchMessage>, AppError> {
    claim_next_background(db, session_id).await
}

#[command]
pub async fn claim_next_queued_dispatch_message(
    session_id: String,
    state: State<'_, AppState>,
) -> Result<Option<QueuedDispatchMessage>, AppError> {
    let db = state.db.read().await.clone();
    claim_next_for_renderer(&db, &session_id).await
}

// A renderer can wake up after another consumer reclaimed this same row.
// Its original attempt must still own any write, including a failed send.
async fn finish_renderer_claim(
    db: &SqlitePool,
    session_id: &str,
    id: &str,
    attempts: i64,
    failure: Option<&str>,
) -> Result<QueuedDispatchMessage, AppError> {
    let row = status_of(db, session_id, id).await?
        .ok_or_else(|| AppError::Other(format!("queued message {id} does not exist")))?;
    if row.status == "delivered" {
        return Ok(row);
    }
    let expired = || AppError::Other("queued dispatch claim expired".into());
    if row.status != "delivering" || attempts < 1 || attempts != row.attempts {
        return Err(expired());
    }
    let Some(reason) = failure else {
        // Admission persists delivery. An uncommitted turn may only give
        // its own claim back, with a second check in the UPDATE.
        release_claim(db, &row).await?;
        return Err(AppError::Other("queued message has no committed turn; retrying delivery".into()));
    };
    let updated = sqlx::query(
        "UPDATE queued_dispatch_messages SET status='failed', failure_reason=?, updated_at=?
         WHERE session_id=? AND id=? AND status='delivering' AND attempts=? RETURNING *",
    )
    .bind(reason)
    .bind(now_ms())
    .bind(session_id)
    .bind(id)
    .bind(attempts)
    .fetch_optional(db)
    .await?
    .ok_or_else(expired)?;
    Ok(row_to_message(&updated, None))
}

#[command]
pub async fn mark_queued_dispatch_message_delivered(
    session_id: String,
    id: String,
    attempts: i64,
    state: State<'_, AppState>,
) -> Result<QueuedDispatchMessage, AppError> {
    let db = state.db.read().await.clone();
    finish_renderer_claim(&db, &session_id, &id, attempts, None).await
}

// Only a renderer that never reached send_message may give the claim back.
// Match the attempt in the write itself, since a stop or a new owner can win.
async fn fail_renderer_claim(
    db: &SqlitePool,
    session_id: &str,
    id: &str,
    attempts: i64,
    reason: &str,
    before_send: bool,
) -> Result<QueuedDispatchMessage, AppError> {
    if !before_send {
        return finish_renderer_claim(db, session_id, id, attempts, Some(reason)).await;
    }
    let row = sqlx::query(
        "UPDATE queued_dispatch_messages SET status='queued', updated_at=?
         WHERE session_id=? AND id=? AND status='delivering' AND attempts=? AND attempts>0
         RETURNING *",
    )
    .bind(now_ms())
    .bind(session_id)
    .bind(id)
    .bind(attempts)
    .fetch_optional(db)
    .await?
    .ok_or_else(|| AppError::Other("queued dispatch claim expired".into()))?;
    Ok(row_to_message(&row, None))
}

#[command]
pub async fn mark_queued_dispatch_message_failed(
    session_id: String,
    id: String,
    attempts: i64,
    reason: String,
    before_send: Option<bool>,
    state: State<'_, AppState>,
) -> Result<QueuedDispatchMessage, AppError> {
    let db = state.db.read().await.clone();
    fail_renderer_claim(
        &db, &session_id, &id, attempts, &reason, before_send.unwrap_or(false),
    ).await
}

/// R4/T5: a session that ended keeps no invisible backlog.
#[command]
pub async fn fail_pending_queued_dispatch_messages(
    session_id: String,
    reason: String,
    state: State<'_, AppState>,
) -> Result<Vec<QueuedDispatchMessage>, AppError> {
    let db = state.db.read().await.clone();
    fail_pending(&db, &session_id, &reason).await
}

/// R5: read-only delivery status for one message accepted by `dispatch send`.
#[command]
pub async fn dispatch_message_status(
    session_id: String,
    message_id: String,
    state: State<'_, AppState>,
) -> Result<Option<QueuedDispatchMessage>, AppError> {
    let db = state.db.read().await.clone();
    status_of(&db, &session_id, &message_id).await
}

#[command]
pub async fn list_sessions_with_queued_dispatch_messages(
    state: State<'_, AppState>,
) -> Result<Vec<String>, AppError> {
    let db = state.db.read().await.clone();
    sessions_with_pending(&db).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;

    async fn temp_db(dir: &std::path::Path) -> SqlitePool {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join("queued.sqlite");
        SqlitePoolOptions::new()
            .max_connections(1)
            .connect(&format!("sqlite:{}?mode=rwc", path.display()))
            .await
            .unwrap()
    }

    async fn check_late_renderer_receipt(failed: bool) {
        let dir = tempfile::tempdir().unwrap();
        let renderer = temp_db(dir.path()).await;
        let background = temp_db(dir.path()).await;
        enqueue(&renderer, "s", "only once", "client", Some("root"))
            .await
            .unwrap();
        let old = claim_next(&renderer, "s").await.unwrap().unwrap();
        sqlx::query("UPDATE queued_dispatch_messages SET updated_at=? WHERE id=?")
            .bind(now_ms() - DELIVERING_STALE_MS - 1)
            .bind(&old.id)
            .execute(&background)
            .await
            .unwrap();
        let current = claim_next_background(&background, "s")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(old.id, current.id);
        assert_eq!(current.attempts, old.attempts + 1);
        let late = failed.then_some("old listener failed");
        let receipt = finish_renderer_claim(&renderer, "s", &old.id, old.attempts, late).await;
        let after = status_of(&background, "s", &current.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            after.status, "delivering",
            "late callback changed the new claim"
        );
        assert_eq!(after, QueuedDispatchMessage { position: Some(1), ..current.clone() });
        assert!(receipt.is_err());
        assert!(claim_next_background(&background, "s")
            .await
            .unwrap()
            .is_none());

        if failed {
            let failed = finish_renderer_claim(
                &background,
                "s",
                &current.id,
                current.attempts,
                Some("current failure"),
            )
            .await
            .unwrap();
            assert_eq!(failed.status, "failed");
            assert_eq!(failed.failure_reason.as_deref(), Some("current failure"));
        } else {
            // A missing commit may release its own attempt, never a successor.
            assert!(
                finish_renderer_claim(&background, "s", &current.id, current.attempts, None)
                    .await
                    .is_err()
            );
            let retry = claim_next_background(&background, "s")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(retry.attempts, current.attempts + 1);
            let delivered = mark_delivered(&background, "s", &retry.id).await.unwrap();
            assert_eq!(
                finish_renderer_claim(&renderer, "s", &old.id, old.attempts, None)
                    .await
                    .unwrap(),
                delivered
            );
            let _ =
                finish_renderer_claim(&renderer, "s", &old.id, old.attempts, Some("late failure"))
                    .await;
            assert_eq!(
                status_of(&renderer, "s", &old.id).await.unwrap().unwrap(),
                delivered
            );
        }
    }

    #[tokio::test]
    async fn dot048b_before_send_disconnect_requeues_only_the_current_claim() {
        let dir = tempfile::tempdir().unwrap();
        let db = temp_db(dir.path()).await;
        let peer = temp_db(dir.path()).await;
        let row = enqueue(&db, "s", "result", "pm-transition:job:done", None).await.unwrap();
        let original = claim_next_for_renderer(&db, "s").await.unwrap().unwrap();
        let release = || fail_renderer_claim(&db, "s", &row.id, original.attempts, "closed", true);
        assert!(fail_renderer_claim(&db, "other", &row.id, 1, "closed", true).await.is_err());
        assert!(fail_renderer_claim(&db, "s", &row.id, 0, "closed", true).await.is_err());
        assert_eq!(release().await.unwrap().status, "queued");
        let (a, b) = tokio::join!(claim_next_for_renderer(&db, "s"), claim_next_background(&peer, "s"));
        let owners: Vec<_> = [a.unwrap(), b.unwrap()].into_iter().flatten().collect();
        assert_eq!(owners.len(), 1);
        assert_eq!(owners[0].root_turn_id, row.root_turn_id);
        assert_eq!(owners[0].attempts, original.attempts + 1);
        assert!(release().await.is_err());
        assert_eq!(status_of(&peer, "s", &row.id).await.unwrap().unwrap().status, "delivering");
        fail_pending(&peer, "s", "operator stop").await.unwrap();
        assert!(fail_renderer_claim(&db, "s", &row.id, owners[0].attempts, "closed", true).await.is_err());
        assert!(claim_next_background(&peer, "s").await.unwrap().is_none());
        let stopped = status_of(&peer, "s", &row.id).await.unwrap().unwrap();
        assert_eq!(stopped.status, "failed");
        assert_eq!(stopped.failure_reason.as_deref(), Some("operator stop"));
    }

    #[tokio::test]
    async fn dot048b_after_send_failure_is_not_retryable_even_with_the_same_reason() {
        let dir = tempfile::tempdir().unwrap();
        let db = temp_db(dir.path()).await;
        enqueue(&db, "s", "result", "client", None).await.unwrap();
        let row = claim_next_for_renderer(&db, "s").await.unwrap().unwrap();
        let failed = fail_renderer_claim(&db, "s", &row.id, row.attempts, "closed", false).await.unwrap();
        assert_eq!(failed.status, "failed");
        assert!(claim_next_background(&db, "s").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn dot048b_stale_renderer_confirmation_preserves_new_claim() {
        check_late_renderer_receipt(false).await;
    }

    #[tokio::test]
    async fn dot048b_stale_renderer_failure_preserves_new_claim() {
        check_late_renderer_receipt(true).await;
    }

    #[tokio::test]
    async fn dot048b_blank_pre_client_rows_cannot_block_queue_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let db = temp_db(dir.path()).await;
        sqlx::raw_sql("CREATE TABLE queued_dispatch_messages (
            id TEXT PRIMARY KEY, session_id TEXT NOT NULL, content TEXT NOT NULL,
            root_turn_id TEXT NOT NULL, status TEXT NOT NULL, attempts INTEGER NOT NULL,
            created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, delivered_at INTEGER,
            failure_reason TEXT);").execute(&db).await.unwrap();
        for (i, root) in ["", "", "\u{3000}", "\u{3000}", "valid", "valid"].iter().enumerate() {
            sqlx::query("INSERT INTO queued_dispatch_messages VALUES (?, 's', 'text', ?, 'queued', 0, 1, 1, NULL, NULL)")
                .bind(i.to_string()).bind(*root).execute(&db).await.unwrap();
        }
        ensure_schema(&db).await.unwrap();
        let good = claim_next_background(&db, "s").await.unwrap().unwrap();
        assert_eq!(good.client_message_id, "valid");
        assert_eq!(good.id, "4");
        mark_delivered(&db, "s", &good.id).await.unwrap();
        assert!(claim_next_background(&db, "s").await.unwrap().is_none());
        let rows = history(&db, Some("s")).await.unwrap();
        assert_eq!(rows.len(), 6);
        assert_eq!(rows.iter().filter(|r| r.status == "failed").count(), 4);
        assert_eq!(rows.iter().filter(|r| r.status == "delivered").count(), 2);
    }

    #[tokio::test]
    async fn dot048b_backfill_never_takes_an_existing_client_key() {
        let dir = tempfile::tempdir().unwrap();
        let db = temp_db(dir.path()).await;
        ensure_schema(&db).await.unwrap();
        sqlx::query("DROP INDEX idx_queued_dispatch_client_message").execute(&db).await.unwrap();
        for (s, root, first) in [("a","A",true), ("b","A",false), ("c","B",true), ("d","B",false)] {
            for keyed in [first, !first] {
                sqlx::query("INSERT INTO queued_dispatch_messages
                    (id, session_id, content, root_turn_id, client_message_id, status, attempts, created_at, updated_at)
                    VALUES (?, ?, 'same', ?, ?, 'queued', 0, 1, 1)")
                    .bind(format!("{s}-{keyed}")).bind(s).bind(if keyed { root } else { "A" })
                    .bind(keyed.then_some("A")).execute(&db).await.unwrap();
            }
        }
        ensure_schema(&db).await.unwrap();
        for s in ["a", "b", "c", "d"] {
            let kept = enqueue(&db, s, "same", "A", None).await.unwrap();
            assert_eq!(kept.id, format!("{s}-true"));
            assert_eq!(history(&db, Some(s)).await.unwrap().len(), 2);
        }
    }

    #[tokio::test]
    async fn dot048b_blank_explicit_roots_cannot_enter_the_queue() {
        let dir = tempfile::tempdir().unwrap();
        let db = temp_db(dir.path()).await;
        for root in ["", " \t\n", "\u{3000}"] {
            assert!(enqueue(&db, "s", "one", "client", Some(root)).await.is_err());
        }
        assert!(history(&db, Some("s")).await.unwrap().is_empty());
        let fresh = enqueue(&db, "s", "one", "client", None).await.unwrap();
        assert!(!fresh.root_turn_id.trim().is_empty());
        assert_eq!(enqueue(&db, "s", "one", "client", None).await.unwrap().id, fresh.id);
    }

    #[tokio::test]
    async fn dot048b_blank_legacy_roots_never_inherit_delivery_or_hold_the_head() {
        for background in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let db = temp_db(dir.path()).await;
            let accepted = enqueue(&db, "s", "same", "done", None).await.unwrap();
            mark_delivered(&db, "s", &accepted.id).await.unwrap();
            let stale = enqueue(&db, "s", "same", "stale", None).await.unwrap();
            let invalid = enqueue(&db, "s", "other", "copy", None).await.unwrap();
            let next = enqueue(&db, "s", "same", "new", None).await.unwrap();
            sqlx::raw_sql("UPDATE queued_dispatch_messages SET root_turn_id='' WHERE client_message_id IN ('stale','done');
                UPDATE queued_dispatch_messages SET status='delivering', updated_at=0 WHERE client_message_id='stale';
                UPDATE queued_dispatch_messages SET root_turn_id='　' WHERE client_message_id='copy';")
                .execute(&db).await.unwrap();
            db.close().await;
            let db = temp_db(dir.path()).await;
            let claimed = if background { claim_next_background(&db, "s").await } else { claim_next(&db, "s").await };
            assert_eq!(claimed.unwrap().unwrap().id, next.id);
            for broken in [&stale, &invalid] {
                let row = status_of(&db, "s", &broken.id).await.unwrap().unwrap();
                assert_eq!(row.status, "failed");
                assert!(row.delivered_at.is_none());
                assert_eq!(row.failure_reason.as_deref(), Some("queued message has no root turn id"));
            }
            assert_eq!(status_of(&db, "s", &accepted.id).await.unwrap().unwrap().status, "delivered");
        }
    }

    #[tokio::test]
    async fn m336_initialized_queue_read_needs_no_writer() {
        let dir = tempfile::tempdir().unwrap();
        let db = temp_db(dir.path()).await;
        ensure_schema(&db).await.unwrap();
        let other = temp_db(dir.path()).await;
        let _writer = other.begin_with("BEGIN IMMEDIATE").await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), pending(&db, "session")).await.expect("reading an initialized queue must not compete for SQLite's writer").unwrap();
    }

    #[tokio::test]
    async fn enqueue_persists_and_restart_keeps_message() {
        let dir = std::env::temp_dir().join(format!("m236-{}", uuid::Uuid::new_v4()));
        let db = temp_db(&dir).await;
        let queued = enqueue(&db, "s1", " 不要合并 ", "client-1", Some("root-1"))
            .await
            .unwrap();
        assert_eq!(queued.status, "queued");
        assert_eq!(queued.content, "不要合并");
        assert_eq!(queued.position, Some(1));
        db.close().await;

        // T3: a fresh pool on the same file is a restart.
        let reopened = temp_db(&dir).await;
        let pending_rows = pending(&reopened, "s1").await.unwrap();
        assert_eq!(pending_rows.len(), 1);
        assert_eq!(pending_rows[0].root_turn_id, "root-1");
        assert_eq!(sessions_with_pending(&reopened).await.unwrap(), vec!["s1".to_string()]);

        let claimed = claim_next(&reopened, "s1").await.unwrap().unwrap();
        assert_eq!(claimed.id, queued.id);
        assert_eq!(claimed.status, "delivering");
        assert_eq!(claimed.attempts, 1);
        mark_delivered(&reopened, "s1", &claimed.id).await.unwrap();

        // Exactly once: nothing is left to deliver after the confirmation.
        assert!(claim_next(&reopened, "s1").await.unwrap().is_none());
        assert!(pending(&reopened, "s1").await.unwrap().is_empty());
        let status = status_of(&reopened, "s1", &queued.id).await.unwrap().unwrap();
        assert_eq!(status.status, "delivered");
        assert!(status.delivered_at.is_some());
        assert_eq!(status.position, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn dot048b_renderer_and_background_cannot_overtake_an_unfinished_handoff() {
        for renderer_first in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let bg = temp_db(dir.path()).await;
            let ui = temp_db(dir.path()).await;
            let first = enqueue(&bg, "s", "one", "a", None).await.unwrap();
            let next = enqueue(&bg, "s", "two", "b", None).await.unwrap();
            let other = enqueue(&bg, "other", "parallel", "c", None).await.unwrap();

            let held = if renderer_first {
                claim_next_for_renderer(&ui, "s").await
            } else {
                claim_next_background(&bg, "s").await
            }
            .unwrap()
            .unwrap();
            assert_eq!(held.id, first.id);
            assert!(claim_next_for_renderer(&ui, "s").await.unwrap().is_none());
            assert!(claim_next_background(&bg, "s").await.unwrap().is_none());
            assert_eq!(
                claim_next_for_renderer(&ui, "other")
                    .await
                    .unwrap()
                    .unwrap()
                    .id,
                other.id
            );
            assert_eq!(
                status_of(&bg, "s", &next.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .attempts,
                0
            );

            // A transient busy response returns the original head to the queue.
            release_claim(&bg, &held).await.unwrap();
            let retry = claim_next_for_renderer(&ui, "s").await.unwrap().unwrap();
            assert_eq!((&retry.id, retry.attempts), (&first.id, 2));
            mark_delivered(&ui, "s", &retry.id).await.unwrap();
            let ready = if renderer_first {
                claim_next_background(&bg, "s").await
            } else {
                claim_next_for_renderer(&ui, "s").await
            }
            .unwrap()
            .unwrap();
            assert_eq!((ready.id, ready.attempts), (next.id, 1));
        }
    }

    #[tokio::test]
    async fn claim_is_fifo_and_never_double_claims() {
        let dir = std::env::temp_dir().join(format!("m236-{}", uuid::Uuid::new_v4()));
        let db = temp_db(&dir).await;
        let first = enqueue(&db, "s1", "one", "client-1", None).await.unwrap();
        let second = enqueue(&db, "s1", "two", "client-2", None).await.unwrap();
        let claimed = claim_next(&db, "s1").await.unwrap().unwrap();
        assert_eq!(claimed.id, first.id);
        // A second drain in the same state must not hand the same row over again.
        let next = claim_next(&db, "s1").await.unwrap().unwrap();
        assert_eq!(next.id, second.id);
        assert!(claim_next(&db, "s1").await.unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn queue_is_capped_and_failure_is_visible() {
        let dir = std::env::temp_dir().join(format!("m236-{}", uuid::Uuid::new_v4()));
        let db = temp_db(&dir).await;
        for index in 0..QUEUED_DISPATCH_MAX {
            enqueue(&db, "s1", &format!("msg-{index}"), &format!("client-{index}"), None).await.unwrap();
        }
        let full = enqueue(&db, "s1", "overflow", "client-overflow", None).await;
        assert!(full.is_err());

        let failed = fail_pending(&db, "s1", "session was stopped before delivery")
            .await
            .unwrap();
        assert_eq!(failed.len() as i64, QUEUED_DISPATCH_MAX);
        let rows = pending(&db, "s1").await.unwrap();
        assert!(rows.is_empty());
        let status = status_of(&db, "s1", &failed[0].id).await.unwrap().unwrap();
        assert_eq!(status.status, "failed");
        assert!(status.failure_reason.unwrap().contains("stopped"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_fresh_queued_message_outranks_a_wake_but_a_stale_one_does_not() {
        let dir = std::env::temp_dir().join(format!("m236-{}", uuid::Uuid::new_v4()));
        let db = temp_db(&dir).await;
        let queued = enqueue(&db, "s1", "先听我的", "client-wake", None).await.unwrap();
        let now = now_ms();
        assert!(has_fresh_pending(&db, "s1", now, DELIVERING_STALE_MS * 2).await);
        assert!(!has_fresh_pending(&db, "s1", queued.created_at + DELIVERING_STALE_MS * 4, DELIVERING_STALE_MS * 2).await);
        assert!(!has_fresh_pending(&db, "other", now, DELIVERING_STALE_MS * 2).await);
        mark_delivered(&db, "s1", &queued.id).await.unwrap();
        assert!(!has_fresh_pending(&db, "s1", now, DELIVERING_STALE_MS * 2).await);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn client_message_id_is_idempotent_and_history_keeps_failures() {
        let dir = std::env::temp_dir().join(format!("m291-{}", uuid::Uuid::new_v4()));
        let db = temp_db(&dir).await;
        let first = enqueue(&db, "s1", "one", "client-same", Some("root-1"))
            .await
            .unwrap();
        let duplicate = enqueue(&db, "s1", "one", "client-same", Some("root-1"))
            .await
            .unwrap();
        assert_eq!(duplicate.id, first.id);
        assert_eq!(pending(&db, "s1").await.unwrap().len(), 1);
        fail_pending(&db, "s1", "session deleted").await.unwrap();
        let rows = history(&db, Some("s1")).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, "failed");
        assert_eq!(rows[0].client_message_id, "client-same");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn dot048b_late_replay_reuses_the_receipt_even_at_capacity() {
        let dir = tempfile::tempdir().unwrap();
        let db = temp_db(dir.path()).await;
        let original = enqueue(&db, "s", "one", "first", Some("root")).await.unwrap();
        let accepted = mark_delivered(&db, "s", &original.id).await.unwrap();
        let other = enqueue(&db, "other", "one", "second", Some("root")).await.unwrap();
        assert_eq!(other.status, "queued");
        for n in 0..QUEUED_DISPATCH_MAX {
            enqueue(&db, "s", "one", &format!("new-{n}"), Some(&format!("next-{n}"))).await.unwrap();
        }
        let late = enqueue(&db, "s", " one ", "second", Some("root")).await.unwrap();
        assert_eq!(late.id, accepted.id);
        assert_eq!(late.delivered_at, accepted.delivered_at);
        assert_eq!(late.status, "delivered");
        assert_eq!(claim_next_background(&db, "s").await.unwrap().unwrap().root_turn_id, "next-0");
    }

    #[tokio::test]
    async fn dot048b_conflicting_replay_cannot_claim_a_delivered_root() {
        let dir = tempfile::tempdir().unwrap();
        let db = temp_db(dir.path()).await;
        let accepted = enqueue(&db, "s", "one", "first", Some("root")).await.unwrap();
        mark_delivered(&db, "s", &accepted.id).await.unwrap();
        let result = enqueue(&db, "s", "changed", "other", Some("root")).await;
        assert!(result.is_err(), "another input cannot reuse the accepted root");
        assert!(pending(&db, "s").await.unwrap().is_empty());
        let next = enqueue(&db, "s", "one", "other", Some("next")).await.unwrap();
        assert_eq!(next.status, "queued");
    }

    #[tokio::test]
    async fn dot048b_old_replays_cannot_strand_a_worker_result_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let db = temp_db(dir.path()).await;
        let first = enqueue(&db, "s", "one", "a", Some("root")).await.unwrap();
        let delivered = mark_delivered(&db, "s", &first.id).await.unwrap();
        // Reproduce rows left by an older build, independent of new enqueue validation.
        for (id, text) in [("copy", "one"), ("conflict", "two")] {
            sqlx::query("INSERT INTO queued_dispatch_messages
                (id, session_id, content, client_message_id, root_turn_id, status, created_at, updated_at)
                VALUES (?, 's', ?, ?, 'root', 'queued', 1, 1)")
                .bind(id).bind(text).bind(id).execute(&db).await.unwrap();
        }
        let next = enqueue(&db, "s", "one", "pm-result:later", None).await.unwrap();
        db.close().await;
        let reopened = temp_db(dir.path()).await;
        let row = claim_next_background(&reopened, "s").await.unwrap().unwrap();
        assert_eq!(row.id, next.id, "replayed root blocks the next result");
        let copy = status_of(&reopened, "s", "copy").await.unwrap().unwrap();
        let conflict = status_of(&reopened, "s", "conflict").await.unwrap().unwrap();
        assert_eq!(copy.status, "delivered");
        assert_eq!(copy.delivered_at, delivered.delivered_at);
        assert_eq!(copy.attempts, 0);
        assert_eq!(conflict.status, "failed");
        assert!(conflict.failure_reason.is_some());
        assert!(conflict.delivered_at.is_none());
        assert!(claim_next(&reopened, "s").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn dot048b_only_explicitly_stopped_worker_roots_retire_late_messages() {
        let dir = tempfile::tempdir().unwrap();
        let db = temp_db(dir.path()).await;
        sqlx::raw_sql("CREATE TABLE sessions (id TEXT PRIMARY KEY, kind TEXT);
            INSERT INTO sessions VALUES ('worker', 'pm_worker'), ('other', 'normal');")
            .execute(&db).await.unwrap();
        for (session, client, reason, stopped) in [
            ("worker", "pm-start:one", "blocked", true),
            ("worker", "pm-message:two", "blocked", true),
            ("worker", "manual", "blocked", false),
            ("worker", "pm-message:three", "transport", false),
            ("other", "pm-start:one", "blocked", false),
        ] {
            let original = enqueue(&db, session, "message", client, None).await.unwrap();
            mark_failed(&db, session, &original.id, reason).await.unwrap();
            let late = enqueue(&db, session, "message", &format!("retry:{client}"), Some(&original.root_turn_id)).await;
            if stopped {
                assert!(late.is_err(), "an explicit stop must fence this root");
                sqlx::query("INSERT INTO queued_dispatch_messages
                    (id, session_id, content, client_message_id, root_turn_id, status, created_at, updated_at)
                    VALUES (?, ?, 'message', ?, ?, 'queued', 1, 1)")
                    .bind(client).bind(session).bind(client.to_owned() + ":legacy").bind(&original.root_turn_id)
                    .execute(&db).await.unwrap();
                let next = enqueue(&db, session, "message", &format!("next:{client}"), None).await.unwrap();
                let claimed = claim_next_background(&db, session).await.unwrap().unwrap();
                assert_eq!(claimed.id, next.id);
                let old = status_of(&db, session, client).await.unwrap().unwrap();
                assert_eq!(old.status, "failed");
                assert_eq!(old.attempts, 0);
                assert_eq!(old.failure_reason.as_deref(), Some("blocked"));
                mark_delivered(&db, session, &claimed.id).await.unwrap();
            } else {
                let claimed = claim_next(&db, session).await.unwrap().unwrap();
                assert_eq!(claimed.id, late.unwrap().id);
                mark_delivered(&db, session, &claimed.id).await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn stale_handoff_returns_to_queue() {
        let dir = std::env::temp_dir().join(format!("m236-{}", uuid::Uuid::new_v4()));
        let db = temp_db(&dir).await;
        let queued = enqueue(&db, "s1", "retry me", "client-retry", None).await.unwrap();
        claim_next(&db, "s1").await.unwrap().unwrap();
        sqlx::query("UPDATE queued_dispatch_messages SET updated_at=? WHERE id=?")
            .bind(now_ms() - DELIVERING_STALE_MS - 1_000)
            .bind(&queued.id)
            .execute(&db)
            .await
            .unwrap();
        let reclaimed = claim_next(&db, "s1").await.unwrap().unwrap();
        assert_eq!(reclaimed.id, queued.id);
        assert_eq!(reclaimed.attempts, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
