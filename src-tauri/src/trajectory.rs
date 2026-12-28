// SPDX-License-Identifier: Apache-2.0

use chrono::Utc;
use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::Value;
use sqlx::SqlitePool;

use crate::agent::persistence::{check_tool_owner, ToolWrite};
use crate::errors::AppError;
use crate::openrouter::types::ToolCall;

const MAX_ARGUMENT_CHARS: usize = 8_000;
pub(crate) const MAX_RESULT_CHARS: usize = 4_000;
const MAX_ERROR_CHARS: usize = 1_000;

static SENSITIVE_TEXT_PATTERNS: Lazy<Vec<Regex>> = Lazy::new(|| {
    vec![
        Regex::new(r"(?is)-----BEGIN [^-]*PRIVATE KEY-----.*?-----END [^-]*PRIVATE KEY-----")
            .expect("private key regex"),
        Regex::new(r"(?i)(bearer\s+)[A-Za-z0-9._~+/=-]{6,}").expect("bearer regex"),
        Regex::new(r"\b(?:sk-[A-Za-z0-9_-]{6,}|gh[pousr]_[A-Za-z0-9_]{6,})\b")
            .expect("token regex"),
        Regex::new(
            r#"(?i)(["']?(?:api[_-]?key|access[_-]?token|refresh[_-]?token|token|password|passwd|secret|authorization|cookie|credential)["']?\s*[:=]\s*["']?)[^\s,;'"`&\\}]+"#,
        )
        .expect("assignment secret regex"),
        Regex::new(r"(?i)(://[^:/\s]+:)[^@/\s]+@").expect("url userinfo regex"),
    ]
});

pub(crate) fn trace_record_id(session_id: &str, provider_tool_call_id: &str) -> String {
    format!("{session_id}:{provider_tool_call_id}")
}

fn sensitive_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase().replace('-', "_");
    [
        "api_key",
        "access_token",
        "refresh_token",
        "token",
        "password",
        "passwd",
        "secret",
        "authorization",
        "cookie",
        "credential",
    ]
    .iter()
    .any(|needle| key == *needle || key.ends_with(&format!("_{needle}")))
}

fn redact_json_with_limit(value: &Value, max_string_chars: usize) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| {
                    let value = if sensitive_key(key) {
                        Value::String("<redacted>".into())
                    } else {
                        redact_json_with_limit(value, max_string_chars)
                    };
                    (key.clone(), value)
                })
                .collect(),
        ),
        Value::Array(values) => Value::Array(
            values
                .iter()
                .map(|value| redact_json_with_limit(value, max_string_chars))
                .collect(),
        ),
        Value::String(text) => Value::String(redact_text(text, max_string_chars)),
        other => other.clone(),
    }
}

pub(crate) fn redact_json(value: &Value) -> Value {
    redact_json_with_limit(value, MAX_ARGUMENT_CHARS)
}

pub(crate) fn redact_text(text: &str, max_chars: usize) -> String {
    let mut out = text.to_string();
    for pattern in SENSITIVE_TEXT_PATTERNS.iter() {
        out = pattern
            .replace_all(&out, |captures: &regex::Captures<'_>| {
                if captures.len() > 1 {
                    format!(
                        "{}<redacted>",
                        captures.get(1).map(|m| m.as_str()).unwrap_or("")
                    )
                } else {
                    "<redacted>".to_string()
                }
            })
            .into_owned();
    }
    if max_chars == usize::MAX || out.chars().count() <= max_chars {
        out
    } else {
        format!(
            "{}…<truncated>",
            out.chars().take(max_chars).collect::<String>()
        )
    }
}

pub(crate) fn redact_tool_calls_for_storage(tool_calls: &[ToolCall]) -> serde_json::Result<String> {
    let mut redacted = tool_calls.to_vec();
    for tool_call in &mut redacted {
        tool_call.function.arguments =
            match serde_json::from_str::<Value>(&tool_call.function.arguments) {
                Ok(arguments) => {
                    serde_json::to_string(&redact_json_with_limit(&arguments, usize::MAX))?
                }
                Err(_) => redact_text(&tool_call.function.arguments, usize::MAX),
            };
    }
    serde_json::to_string(&redacted)
}

pub(crate) fn redact_tool_result_for_storage(result: &str) -> String {
    redact_derived_message_for_storage(result)
}

pub(crate) fn redact_derived_message_for_storage(message: &str) -> String {
    match serde_json::from_str::<Value>(message) {
        Ok(value) => serde_json::to_string(&redact_json_with_limit(&value, usize::MAX))
            .unwrap_or_else(|_| redact_text(message, usize::MAX)),
        Err(_) => redact_text(message, usize::MAX),
    }
}

pub(crate) fn redacted_arguments(arguments: &Value) -> String {
    let serialized = serde_json::to_string(&redact_json(arguments)).unwrap_or_else(|_| "{}".into());
    if serialized.chars().count() <= MAX_ARGUMENT_CHARS {
        serialized
    } else {
        serde_json::json!({
            "truncated_preview": redact_text(&serialized, MAX_ARGUMENT_CHARS),
        })
        .to_string()
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn record_tool_call_started(
    pool: &SqlitePool,
    session_id: &str,
    message_id: &str,
    provider_tool_call_id: &str,
    tool_name: &str,
    arguments: &Value,
) -> Result<(), AppError> {
    record_bound_start(pool, session_id, message_id, provider_tool_call_id, tool_name, arguments, None).await.map(|_| ())
}

pub(crate) async fn record_bound_start(
    pool: &SqlitePool, session_id: &str, message_id: &str, provider_tool_call_id: &str,
    tool_name: &str, arguments: &Value, metadata: Option<String>,
) -> Result<bool, AppError> {
    let id = trace_record_id(session_id, provider_tool_call_id);
    let mut tx = crate::storage::db::begin_write(pool).await?;
    check_tool_owner(&mut tx, session_id, &id, ToolWrite::Declare(message_id)).await?;
    let bound = metadata.is_some();
    let inserted = sqlx::query(
        "INSERT OR IGNORE INTO tool_calls \
         (id, message_id, tool_name, arguments, status, created_at, metadata) \
         VALUES (?, ?, ?, ?, 'pending', ?, ?)",
    )
    .bind(id)
    .bind(message_id)
    .bind(tool_name)
    .bind(redacted_arguments(arguments))
    .bind(Utc::now().timestamp_millis())
    .bind(metadata)
    .execute(&mut *tx)
    .await?;
    if bound && inserted.rows_affected() != 1 {
        return Err(AppError::Other("tool declaration already belongs to another attempt".into()));
    }
    tx.commit().await?;
    Ok(inserted.rows_affected() == 1)
}

#[allow(clippy::too_many_arguments)]
#[cfg(test)]
pub(crate) async fn record_tool_call_finished(
    pool: &SqlitePool,
    session_id: &str,
    provider_tool_call_id: &str,
    status: &str,
    result: Option<&str>,
    error: Option<&str>,
    duration_ms: i64,
) -> Result<(), AppError> {
    if !matches!(
        status,
        "done" | "waiting" | "blocked" | "error" | "denied" | "cancelled"
    ) {
        return Err(AppError::Other(format!(
            "unsupported normalized tool-call status: {status}"
        )));
    }
    let id = trace_record_id(session_id, provider_tool_call_id);
    let result = result.map(|text| redact_text(text, MAX_RESULT_CHARS));
    let error = error.map(|text| redact_text(text, MAX_ERROR_CHARS));
    let updated = sqlx::query(
        "UPDATE tool_calls SET result = ?, status = ?, error = ?, duration_ms = ?, metadata=CASE WHEN json_valid(metadata) THEN json_remove(metadata,'$.native_process_exit') ELSE metadata END WHERE id = ?",
    )
    .bind(result)
    .bind(status)
    .bind(error)
    .bind(duration_ms.max(0))
    .bind(&id)
    .execute(pool)
    .await?;
    if updated.rows_affected() != 1 {
        return Err(AppError::Other(format!(
            "normalized tool call missing for completion: {id}"
        )));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn record_terminal_tool_outcome(
    pool: &SqlitePool,
    session_id: &str,
    provider_tool_call_id: &str,
    status: &str,
    result: Option<&str>,
    error: Option<&str>,
    duration_ms: i64,
) -> Result<(), AppError> {
    record_terminal_tool_receipt(
        pool, session_id, provider_tool_call_id, status, result, error, duration_ms, None,
    ).await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn record_terminal_tool_receipt(
    pool: &SqlitePool,
    session_id: &str,
    provider_tool_call_id: &str,
    status: &str,
    result: Option<&str>,
    error: Option<&str>,
    duration_ms: i64,
    metadata: Option<&Value>,
) -> Result<(), AppError> {
    if !matches!(
        status,
        "done" | "waiting" | "blocked" | "error" | "denied" | "cancelled"
    ) {
        return Err(AppError::Other(format!(
            "unsupported normalized tool-call status: {status}"
        )));
    }

    let mut transaction = crate::storage::db::begin_write(pool).await?;
    let trace_id = trace_record_id(session_id, provider_tool_call_id);
    check_tool_owner(&mut transaction, session_id, &trace_id, ToolWrite::Receipt).await?;
    // Match the replay envelope even when JSON redaction changes formatting or
    // removes fields. Bind the entire sanitized result, including the hidden tail.
    let replay_text = redact_tool_result_for_storage(result.or(error).unwrap_or(""));
    let redacted_result = result.map(|text| {
        redact_text(
            if status == "done" { &replay_text } else { text },
            MAX_RESULT_CHARS,
        )
    });
    let replay_sha256 = (status == "done" && result.is_some()).then(|| {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(replay_text.as_bytes()))
    });
    let redacted_error = error.map(|text| redact_text(text, MAX_ERROR_CHARS));
    let updated = sqlx::query(
        "UPDATE tool_calls SET result = ?, status = ?, error = ?, duration_ms = ?, metadata=CASE
            WHEN NOT json_valid(metadata) THEN metadata
            WHEN json_type(metadata, '$.write_owner')='object' AND ? IS NOT NULL
            THEN json_set(json_remove(metadata,'$.native_process_exit'), '$.write_owner.replay_sha256', ?)
            ELSE json_remove(metadata,'$.native_process_exit','$.write_owner.replay_sha256')
         END WHERE id = ?",
    )
    .bind(redacted_result)
    .bind(status)
    .bind(redacted_error)
    .bind(duration_ms.max(0))
    .bind(&replay_sha256)
    .bind(&replay_sha256)
    .bind(&trace_id)
    .execute(&mut *transaction)
    .await?;
    if updated.rows_affected() != 1 {
        return Err(AppError::Other(format!(
            "normalized tool call missing for completion: {trace_id}"
        )));
    }

    // Provider replay requires one tool-result message for every declared
    // tool call, including permission denials, hook cancellations, and
    // dispatch failures. Use a stable id and update its content together with
    // the normalized row so a terminal-state retry cannot leave stale replay.
    let replay_message_id = format!("{trace_id}:result");
    let content = serde_json::json!({
        "tool_call_id": provider_tool_call_id,
        "content": replay_text,
        "status": status,
    })
    .to_string();
    sqlx::query(
        "INSERT INTO messages (id, session_id, role, content, created_at) \
         VALUES (?, ?, 'tool', ?, ?) \
         ON CONFLICT(id) DO UPDATE SET \
             session_id = excluded.session_id, role = 'tool', content = excluded.content",
    )
    .bind(replay_message_id)
    .bind(session_id)
    .bind(content)
    .bind(Utc::now().timestamp_millis())
    .execute(&mut *transaction)
    .await?;
    // A restart may consume a done result immediately. The proof of the
    // original bytes and the replay marker must be visible at that same point.
    if let Some(metadata) = metadata {
        write_tool_metadata(&mut transaction, &trace_id, metadata).await?;
    }
    transaction.commit().await?;
    Ok(())
}

pub(crate) async fn record_tool_call_metadata(
    pool: &SqlitePool,
    session_id: &str,
    provider_tool_call_id: &str,
    metadata: &Value,
) -> Result<(), AppError> {
    let id = trace_record_id(session_id, provider_tool_call_id);
    let mut transaction = crate::storage::db::begin_write(pool).await?;
    check_tool_owner(&mut transaction, session_id, &id, ToolWrite::Receipt).await?;
    write_tool_metadata(&mut transaction, &id, metadata).await?;
    transaction.commit().await?;
    Ok(())
}

// The caller holds the write transaction and has checked the tool attempt.
async fn write_tool_metadata(
    transaction: &mut sqlx::SqliteConnection,
    id: &str,
    metadata: &Value,
) -> Result<(), AppError> {
    let mut redacted = redact_json(metadata);
    if let Some(fields) = redacted.as_object_mut() {
        fields.remove("native_process_exit");
        fields.remove("write_owner");
        fields.remove("execution_started_at_ms");
    }
    let serialized = serde_json::to_string(&redacted)
        .map_err(|error| AppError::Other(format!("serialize tool metadata: {error}")))?;
    let compact_metadata = if serialized.chars().count() <= MAX_RESULT_CHARS {
        serialized
    } else {
        let bounded = redact_json_with_limit(metadata, 256);
        let mut compact = serde_json::Map::new();
        if let Value::Object(fields) = bounded {
            for key in [
                "status",
                "stage",
                "code",
                "recoverable",
                "next_action",
                "requested_ceiling",
                "effective_ceiling",
                "reached_state",
                "capability_gap",
            ] {
                if let Some(value) = fields.get(key) {
                    compact.insert(key.into(), value.clone());
                }
            }
        }
        compact.insert("truncated".into(), Value::Bool(true));
        Value::Object(compact).to_string()
    };
    let exit = metadata.get("native_process_exit").filter(|exit| {
        exit.get("code").and_then(Value::as_i64).is_some_and(|code| (1..=255).contains(&code))
            && exit.get("duration_ms").and_then(Value::as_u64).is_some()
            && matches!(exit.get("risk").and_then(Value::as_str), Some("low" | "medium" | "high"))
    }).map(|exit| serde_json::json!({
        "trace_id": id, "code": exit["code"], "risk": exit["risk"], "duration_ms": exit["duration_ms"],
        "unreceipted_root": exit.get("unreceipted_root").and_then(Value::as_str)
    }).to_string());
    // json_set on a scalar would silently discard the internal binding.
    let object_metadata = if compact_metadata.starts_with('{') { &compact_metadata[..] } else { "{}" };
    let updated = sqlx::query("UPDATE tool_calls SET metadata = CASE \
        WHEN json_type(metadata, '$.write_owner')='object' AND json_extract(metadata, '$.execution_started_at_ms') IS NOT NULL \
        THEN json_set(?, '$.execution_started_at_ms', json_extract(metadata, '$.execution_started_at_ms'), '$.write_owner', json_extract(metadata, '$.write_owner')) \
        WHEN json_type(metadata, '$.write_owner')='object' THEN json_set(?, '$.write_owner', json_extract(metadata, '$.write_owner')) \
        WHEN json_extract(metadata, '$.execution_started_at_ms') IS NOT NULL \
        THEN json_set(?, '$.execution_started_at_ms', json_extract(metadata, '$.execution_started_at_ms')) \
        ELSE ? END WHERE id = ?")
        .bind(object_metadata)
        .bind(object_metadata)
        .bind(object_metadata)
        .bind(&compact_metadata)
        .bind(id)
        .execute(&mut *transaction)
        .await?;
    if let Some(exit) = exit {
        sqlx::query("UPDATE tool_calls SET metadata=json_set(metadata,'$.native_process_exit',json(?))
            WHERE id=? AND tool_name='bash' AND status='error' AND duration_ms>=0")
            .bind(exit).bind(id).execute(&mut *transaction).await?;
    }
    if updated.rows_affected() != 1 {
        return Err(AppError::Other(format!(
            "normalized tool call missing for metadata: {id}"
        )));
    }
    // Keep the provider-replay message self-contained. On restart the desktop
    // rebuilds history from `messages`, not from an in-memory ToolOutput, so a
    // typed command-repair obligation must travel with the exact tool result.
    let replay_message_id = format!("{id}:result");
    if let Some(content) = sqlx::query_scalar::<_, String>(
        "SELECT content FROM messages WHERE id = ?",
    )
    .bind(&replay_message_id)
    .fetch_optional(&mut *transaction)
    .await?
    {
        if let Ok(mut envelope) = serde_json::from_str::<Value>(&content) {
            if let Some(fields) = envelope.as_object_mut() {
                let replay_metadata = serde_json::from_str::<Value>(&compact_metadata)
                    .unwrap_or_else(|_| Value::Object(Default::default()));
                fields.insert("metadata".into(), replay_metadata);
                sqlx::query("UPDATE messages SET content = ? WHERE id = ?")
                    .bind(envelope.to_string())
                    .bind(&replay_message_id)
                    .execute(&mut *transaction)
                    .await?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::openrouter::types::{FunctionCall, ToolCall};
    use serde_json::json;
    use sqlx::{sqlite::SqlitePoolOptions, Row};

    async fn test_pool() -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE tool_calls (
                id TEXT PRIMARY KEY,
                message_id TEXT NOT NULL,
                tool_name TEXT NOT NULL,
                arguments TEXT NOT NULL DEFAULT '{}',
                result TEXT,
                metadata TEXT,
                status TEXT NOT NULL DEFAULT 'pending',
                error TEXT,
                duration_ms INTEGER,
                created_at INTEGER NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    #[tokio::test]
    async fn m231_real_tool_receipt_waits_for_writer_without_replaying_effect() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::storage::db::connect(&format!("sqlite://{}?mode=rwc", dir.path().join("receipts.db").display())).await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at) VALUES ('m231','synthetic','/synthetic','model',1,1)").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('m231-message','m231','assistant','',1)").execute(&db).await.unwrap();
        record_tool_call_started(&db, "m231", "m231-message", "call", "bash", &json!({"command":"synthetic effect"})).await.unwrap();
        let effects = std::sync::atomic::AtomicUsize::new(0);
        effects.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let holder = db.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let writer = db.clone();
        let task = tokio::spawn(async move {
            record_terminal_tool_outcome(&writer, "m231", "call", "done", Some("synthetic effect committed"), None, 10).await
        });
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert!(!task.is_finished(), "result persistence must wait for the external writer");
        holder.commit().await.unwrap();
        task.await.unwrap().unwrap();
        assert_eq!(effects.load(std::sync::atomic::Ordering::SeqCst), 1);
        let row: (String, String) = sqlx::query_as("SELECT status,result FROM tool_calls WHERE id='m231:call'").fetch_one(&db).await.unwrap();
        assert_eq!(row, ("done".into(), "synthetic effect committed".into()));
        let replay: String = sqlx::query_scalar("SELECT content FROM messages WHERE id='m231:call:result'").fetch_one(&db).await.unwrap();
        assert_eq!(serde_json::from_str::<Value>(&replay).unwrap()["content"], "synthetic effect committed");
        assert!(!replay.contains("database is locked"));
        db.close().await;
    }

    #[tokio::test]
    async fn done_preview_and_owner_digest_match_the_stored_redacted_result() {
        use sha2::{Digest, Sha256};
        let dir = tempfile::tempdir().unwrap();
        let db = crate::storage::db::connect(&format!(
            "sqlite://{}?mode=rwc",
            dir.path().join("receipt.db").display()
        ))
        .await
        .unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at) VALUES ('s','synthetic','/synthetic','model',1,1)").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('m','s','assistant','',1)").execute(&db).await.unwrap();
        let owner = json!({"write_owner":{"run":"r","attempt":"a"},"execution_started_at_ms":7});
        record_bound_start(
            &db,
            "s",
            "m",
            "c",
            "bash",
            &json!({}),
            Some(owner.to_string()),
        )
        .await
        .unwrap();
        let mut previous = None;
        for tail in ["first", "second"] {
            let body = format!("{}{tail}", "文".repeat(MAX_RESULT_CHARS));
            let result = json!({"auth":{"private_token":"synthetic marker"},"body":body});
            let pretty = serde_json::to_string_pretty(&result).unwrap();
            record_terminal_tool_outcome(&db, "s", "c", "done", Some(&pretty), None, 1)
                .await
                .unwrap();
            record_tool_call_metadata(
                &db,
                "s",
                "c",
                &json!({"write_owner":{"replay_sha256":"fake"}}),
            )
            .await
            .unwrap();
            let (preview, metadata, envelope): (String, String, String) = sqlx::query_as(
                "SELECT t.result,t.metadata,m.content FROM tool_calls t JOIN messages m ON m.id=t.id||':result' WHERE t.id='s:c'"
            ).fetch_one(&db).await.unwrap();
            let message: Value = serde_json::from_str(&envelope).unwrap();
            let stored = message["content"].as_str().unwrap();
            assert!(!envelope.contains("synthetic marker") && !envelope.contains("write_owner"));
            assert!(
                stored == json!({"auth":{"private_token":"<redacted>"},"body":body}).to_string()
            );
            let expected =
                stored.chars().take(MAX_RESULT_CHARS).collect::<String>() + "…<truncated>";
            assert!(
                preview == expected,
                "preview must match the sanitized replay prefix"
            );
            let meta: Value = serde_json::from_str(&metadata).unwrap();
            let hash = format!("{:x}", Sha256::digest(stored.as_bytes()));
            assert_eq!(meta["write_owner"]["replay_sha256"], hash);
            if let Some((prior, digest)) = previous {
                assert!(prior == preview);
                assert_ne!(digest, hash);
            }
            previous = Some((preview, hash));
        }
        for (status, result) in [("error", Some("failed")), ("done", None)] {
            record_terminal_tool_outcome(&db, "s", "c", status, result, None, 1)
                .await
                .unwrap();
            let meta: String = sqlx::query_scalar("SELECT metadata FROM tool_calls WHERE id='s:c'")
                .fetch_one(&db)
                .await
                .unwrap();
            assert_eq!(serde_json::from_str::<Value>(&meta).unwrap(), owner);
        }
        db.close().await;
    }

    #[test]
    fn continuity_uses_trajectory_redaction_before_quoting() {
        use codefactory_agent_loop::services::{ContextCompactor, ExcerptCompressor};
        use codefactory_agent_loop::types::{ChatMessage, MessageContent};
        let rows: Vec<ChatMessage> = [
            "目标：核对 G-78 passwd=syntheticOnly443".to_string(),
            "padding".repeat(3000),
            "continue".into(),
            "resume".into(),
        ]
        .into_iter()
        .map(|s| ChatMessage {
            role: "user".into(),
            content: MessageContent::Text(s),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            reasoning_content: None,
        })
        .collect();
        let result = ExcerptCompressor(redact_text).compact(rows, "", 4096, &[]);
        let wire = serde_json::to_string(&result.messages).unwrap();
        assert!(wire.contains("G-78") && wire.contains("<redacted>"));
        assert!(!wire.contains("syntheticOnly443"));
    }

    #[test]
    fn redaction_masks_secret_keys_and_token_patterns() {
        let value = json!({
            "command": "curl -H 'Authorization: Bearer live-token-123' https://example.test",
            "api_key": "sk-live-secret",
            "nested": {"password": "hunter2", "safe": "visible"}
        });
        let redacted = redact_json(&value).to_string();
        assert!(!redacted.contains("live-token-123"));
        assert!(!redacted.contains("sk-live-secret"));
        assert!(!redacted.contains("hunter2"));
        assert!(redacted.contains("visible"));
        assert!(redacted.contains("<redacted>"));
    }

    #[tokio::test]
    async fn structured_tool_metadata_is_persisted_separately_from_result_text() {
        let pool = test_pool().await;
        sqlx::query(
            "CREATE TABLE messages (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                role TEXT NOT NULL,
                content TEXT NOT NULL,
                created_at INTEGER NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        record_tool_call_started(
            &pool,
            "session-1",
            "message-1",
            "call-delivery",
            "deliver_changes",
            &json!({}),
        )
        .await
        .unwrap();
        record_terminal_tool_outcome(
            &pool,
            "session-1",
            "call-delivery",
            "error",
            None,
            Some("command failed"),
            5,
        )
        .await
        .unwrap();
        let metadata = json!({
            "code": "command_not_found",
            "command_repair_required": true,
            "command_fingerprint": "digest",
            "requested_ceiling": "through_release",
            "effective_ceiling": "through_merge",
            "reached_state": "merged",
            "recoverable": true
        });
        record_tool_call_metadata(&pool, "session-1", "call-delivery", &metadata)
            .await
            .unwrap();
        let stored: String = sqlx::query_scalar(
            "SELECT metadata FROM tool_calls WHERE id = 'session-1:call-delivery'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let stored: Value = serde_json::from_str(&stored).unwrap();
        assert_eq!(stored, metadata);
        let replay: String = sqlx::query_scalar(
            "SELECT content FROM messages WHERE id = 'session-1:call-delivery:result'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let replay: Value = serde_json::from_str(&replay).unwrap();
        assert_eq!(replay["content"], "command failed");
        assert_eq!(replay["metadata"], metadata);

        let oversized = json!({
            "status": "blocked",
            "stage": "receipt",
            "code": "delivery_external_state_uncertain",
            "recoverable": false,
            "next_action": "x".repeat(MAX_RESULT_CHARS * 2),
            "requested_ceiling": "through_release",
            "effective_ceiling": "through_release",
            "reached_state": "merged",
            "provider_noise": "y".repeat(MAX_RESULT_CHARS * 2)
        });
        record_tool_call_metadata(&pool, "session-1", "call-delivery", &oversized)
            .await
            .unwrap();
        let stored: String = sqlx::query_scalar(
            "SELECT metadata FROM tool_calls WHERE id = 'session-1:call-delivery'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let stored: Value = serde_json::from_str(&stored).unwrap();
        assert_eq!(stored["recoverable"], false);
        assert_eq!(stored["requested_ceiling"], "through_release");
        assert_eq!(stored["effective_ceiling"], "through_release");
        assert_eq!(stored["reached_state"], "merged");
        assert_eq!(stored["truncated"], true);
        assert!(stored.get("provider_noise").is_none());
    }

    #[test]
    fn persisted_tool_call_payloads_are_redacted_without_changing_live_calls() {
        let live = vec![ToolCall {
            id: "call-1".into(),
            r#type: "function".into(),
            function: FunctionCall {
                name: "bash".into(),
                arguments: json!({
                    "command": "printf token=CF_EVO_TEST_SECRET",
                    "token": "CF_EVO_TEST_SECRET"
                })
                .to_string(),
            },
        }];

        let persisted = redact_tool_calls_for_storage(&live).unwrap();

        assert!(live[0].function.arguments.contains("CF_EVO_TEST_SECRET"));
        assert!(!persisted.contains("CF_EVO_TEST_SECRET"));
        assert!(persisted.contains("<redacted>"));
        assert!(persisted.contains("bash"));
    }

    #[test]
    fn derived_message_redaction_preserves_quotes_and_length() {
        let message = "command failed: printf 'token=CF_EVO_MESSAGE_SECRET\\n'";
        let persisted = redact_derived_message_for_storage(message);

        assert!(!persisted.contains("CF_EVO_MESSAGE_SECRET"));
        assert_eq!(persisted, "command failed: printf 'token=<redacted>\\n'");

        let long_safe_message = "x".repeat(MAX_RESULT_CHARS + 100);
        assert_eq!(
            redact_derived_message_for_storage(&long_safe_message),
            long_safe_message
        );

        assert_eq!(
            redact_derived_message_for_storage("stderr: `token=CF_EVO_MARKDOWN_SECRET`"),
            "stderr: `token=<redacted>`"
        );
    }

    #[test]
    fn derived_json_redaction_masks_quoted_secret_keys() {
        let message = r#"{"token":"CF_EVO_JSON_SECRET","nested":{"password":"CF_EVO_JSON_PASSWORD"},"safe":"visible"}"#;

        let persisted = redact_derived_message_for_storage(message);

        assert!(!persisted.contains("CF_EVO_JSON_SECRET"));
        assert!(!persisted.contains("CF_EVO_JSON_PASSWORD"));
        assert!(persisted.contains("visible"));
        let parsed: serde_json::Value = serde_json::from_str(&persisted).unwrap();
        assert_eq!(parsed["token"], "<redacted>");
        assert_eq!(parsed["nested"]["password"], "<redacted>");
    }

    #[test]
    fn derived_json_redaction_handles_escaped_and_non_string_secret_values() {
        let message = json!({
            "token": "prefix\\\"CF_EVO_ESCAPED_SUFFIX",
            "password": 123456,
            "authorization": true,
            "safe": "visible"
        })
        .to_string();

        let persisted = redact_derived_message_for_storage(&message);
        let parsed: serde_json::Value = serde_json::from_str(&persisted).unwrap();

        assert!(!persisted.contains("CF_EVO_ESCAPED_SUFFIX"));
        assert_eq!(parsed["token"], "<redacted>");
        assert_eq!(parsed["password"], "<redacted>");
        assert_eq!(parsed["authorization"], "<redacted>");
        assert_eq!(parsed["safe"], "visible");
    }

    #[tokio::test]
    async fn normalized_tool_lifecycle_persists_redacted_success() {
        let pool = test_pool().await;
        record_tool_call_started(
            &pool,
            "session-1",
            "message-1",
            "call-1",
            "bash",
            &json!({"command":"echo ok", "token":"ghp_super_secret"}),
        )
        .await
        .unwrap();

        record_tool_call_finished(
            &pool,
            "session-1",
            "call-1",
            "done",
            Some("ok; Authorization: Bearer result-secret"),
            None,
            42,
        )
        .await
        .unwrap();

        let row = sqlx::query(
            "SELECT id, message_id, tool_name, arguments, result, status, error, duration_ms \
             FROM tool_calls",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.get::<String, _>("id"), "session-1:call-1");
        assert_eq!(row.get::<String, _>("message_id"), "message-1");
        assert_eq!(row.get::<String, _>("tool_name"), "bash");
        assert_eq!(row.get::<String, _>("status"), "done");
        assert_eq!(row.get::<i64, _>("duration_ms"), 42);
        assert!(row.try_get::<Option<String>, _>("error").unwrap().is_none());
        let args = row.get::<String, _>("arguments");
        let result = row.get::<String, _>("result");
        assert!(!args.contains("ghp_super_secret"));
        assert!(!result.contains("result-secret"));
    }

    #[tokio::test]
    async fn cancelled_tool_is_terminal_and_replayable() {
        let pool = test_pool().await;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS messages (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                role TEXT NOT NULL,
                content TEXT NOT NULL,
                created_at INTEGER NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        record_tool_call_started(
            &pool,
            "session-1",
            "message-1",
            "call-cancelled",
            "bash",
            &json!({"command":"sleep 10"}),
        )
        .await
        .unwrap();

        record_terminal_tool_outcome(
            &pool,
            "session-1",
            "call-cancelled",
            "cancelled",
            None,
            Some("Tool call cancelled by user."),
            0,
        )
        .await
        .unwrap();

        let status: String = sqlx::query_scalar(
            "SELECT status FROM tool_calls WHERE id = 'session-1:call-cancelled'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let replay: String = sqlx::query_scalar(
            "SELECT content FROM messages WHERE id = 'session-1:call-cancelled:result'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(status, "cancelled");
        assert_eq!(
            serde_json::from_str::<Value>(&replay).unwrap()["status"],
            "cancelled"
        );
    }

    #[tokio::test]
    async fn normalized_tool_lifecycle_persists_error_and_is_idempotent() {
        let pool = test_pool().await;
        for _ in 0..2 {
            record_tool_call_started(
                &pool,
                "session-1",
                "message-1",
                "call-err",
                "bash",
                &json!({"command":"false"}),
            )
            .await
            .unwrap();
        }
        record_tool_call_finished(
            &pool,
            "session-1",
            "call-err",
            "error",
            None,
            Some("failed with password=super-secret"),
            7,
        )
        .await
        .unwrap();

        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tool_calls")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
        let row = sqlx::query("SELECT status, error, duration_ms FROM tool_calls")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(row.get::<String, _>("status"), "error");
        assert_eq!(row.get::<i64, _>("duration_ms"), 7);
        assert!(!row.get::<String, _>("error").contains("super-secret"));
    }

    #[tokio::test]
    async fn terminal_outcomes_always_persist_one_redacted_replay_message() {
        let pool = test_pool().await;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS messages (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                role TEXT NOT NULL,
                content TEXT NOT NULL,
                created_at INTEGER NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();

        for (call_id, status, result, error, duration_ms) in [
            (
                "call-done",
                "done",
                Some(r#"{"safe":"visible","token":"CF_EVO_DONE_SECRET"}"#),
                None,
                19,
            ),
            (
                "call-error",
                "error",
                None,
                Some(r#"dispatch failed: {"password":"CF_EVO_ERROR_SECRET"}"#),
                7,
            ),
            (
                "call-denied",
                "denied",
                None,
                Some("Tool call cancelled by hook."),
                0,
            ),
            (
                "call-blocked",
                "blocked",
                Some("Chrome remote debugging must be enabled by the user."),
                None,
                23,
            ),
        ] {
            record_tool_call_started(
                &pool,
                "session-1",
                "assistant-message-1",
                call_id,
                "bash",
                &json!({"command":"printf ok"}),
            )
            .await
            .unwrap();

            record_terminal_tool_outcome(
                &pool,
                "session-1",
                call_id,
                status,
                result,
                error,
                duration_ms,
            )
            .await
            .unwrap();
        }

        record_terminal_tool_outcome(
            &pool,
            "session-1",
            "call-denied",
            "denied",
            None,
            Some("Tool call cancelled by hook."),
            0,
        )
        .await
        .unwrap();

        record_terminal_tool_outcome(
            &pool,
            "session-1",
            "call-error",
            "done",
            Some(r#"{"safe":"recovered"}"#),
            None,
            11,
        )
        .await
        .unwrap();

        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT role, content FROM messages ORDER BY created_at ASC")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(rows.len(), 4);
        assert!(rows.iter().all(|(role, _)| role == "tool"));
        let joined = rows
            .iter()
            .map(|(_, content)| content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("call-done"));
        assert!(joined.contains("call-error"));
        assert!(joined.contains("call-denied"));
        assert!(joined.contains("call-blocked"));
        assert!(joined.contains("visible"));
        assert!(joined.contains("recovered"));
        assert!(!joined.contains("dispatch failed"));
        assert!(!joined.contains("CF_EVO_DONE_SECRET"));
        assert!(!joined.contains("CF_EVO_ERROR_SECRET"));

        let terminal_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM tool_calls WHERE status IN ('done','blocked','error','denied')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(terminal_count, 4);
        let metadata: Option<String> =
            sqlx::query_scalar("SELECT metadata FROM tool_calls WHERE id='session-1:call-done'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(metadata.is_none());
    }

    #[tokio::test]
    async fn terminal_outcome_rolls_back_when_replay_cannot_be_persisted() {
        let pool = test_pool().await;
        record_tool_call_started(
            &pool,
            "session-atomic",
            "assistant-message-atomic",
            "call-atomic",
            "bash",
            &json!({"command":"printf ok"}),
        )
        .await
        .unwrap();

        let error = record_terminal_tool_outcome(
            &pool,
            "session-atomic",
            "call-atomic",
            "done",
            Some("ok"),
            None,
            3,
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("messages"));
        let row: (String, Option<String>) =
            sqlx::query_as("SELECT status, result FROM tool_calls WHERE id = ?")
                .bind("session-atomic:call-atomic")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.0, "pending");
        assert!(row.1.is_none());
    }
}
