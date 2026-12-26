// SPDX-License-Identifier: Apache-2.0
//! Durable machine-local Router and work ledger.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{Row, SqlitePool};
use tauri::{command, State};

use crate::{errors::AppError, AppState};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectPm {
    pub session_id: String,
    pub project_identity: String,
    pub project_path: String,
    pub concurrency_limit: i64,
    pub permission_mode: String,
    pub runtime_available: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkItem {
    pub id: String,
    pub client_key: String,
    pub repo: String,
    pub title: String,
    pub specification: Option<String>,
    pub specification_path: Option<String>,
    pub priority: i64,
    pub status: String,
    pub worker_session_id: Option<String>,
    pub pull_request: Option<String>,
    pub acceptance_evidence: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PmDecision {
    pub id: String,
    pub work_item_id: Option<String>,
    pub summary: String,
    pub status: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PmEvent {
    pub id: String,
    pub work_item_id: Option<String>,
    pub worker_session_id: Option<String>,
    pub kind: String,
    pub detail: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkerStart {
    pub work_item_id: String,
    pub worker_session_id: String,
    pub permission_mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkerStatus {
    pub work_item: WorkItem,
    pub session_state: String,
    pub latest_assistant_summary: Option<String>,
    pub pending_approvals: i64,
    pub pull_request: Option<String>,
    pub ci_summary: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PmSnapshot {
    pub pm: ProjectPm,
    pub items: Vec<WorkItem>,
    pub decisions: Vec<PmDecision>,
    pub events: Vec<PmEvent>,
}

fn now_ms() -> i64 { chrono::Utc::now().timestamp_millis() }
fn stable_id(namespace: &str, value: &str) -> String {
    let digest = Sha256::digest(format!("codefactory-pm1:{namespace}:{value}").as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("{}-{}-4{}-8{}-{}", &hex[..8], &hex[8..12], &hex[13..16], &hex[17..20], &hex[20..32])
}

/// Lexical identity is intentional: it survives a temporarily unavailable project,
/// and Windows spellings compare case-insensitively without treating cwd text as ownership.
pub fn project_identity(path: &str) -> Result<String, AppError> {
    let mut value = path.trim().replace('\\', "/");
    let lower = value.to_ascii_lowercase();
    if lower.starts_with("//?/unc/") { value = format!("//{}", &value[8..]); }
    else if lower.starts_with("//?/") { value = value[4..].to_string(); }
    while value.len() > 1 && value.ends_with('/') && !(value.len() == 3 && value.as_bytes()[1] == b':') { value.pop(); }
    if value.is_empty() { return Err(AppError::Other("project must not be empty".into())); }
    if value.as_bytes().get(1) == Some(&b':') || value.starts_with("//") {
        value = value.to_ascii_lowercase();
    }
    Ok(value)
}

pub(crate) const ROUTER_DENIAL: &str = "要改东西请先立工作项";

pub(crate) async fn is_local_router(db: &SqlitePool, session: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sessions WHERE id=? AND kind IN ('project_pm','project_pm_archived'))")
        .bind(session).fetch_one(db).await
}

pub(crate) fn router_tool_allowed(name: &str) -> bool {
    matches!(name, "read_file" | "glob" | "grep" | "view_image" |
        "pm_create_work_item" | "pm_update_work_item" | "pm_start_worker" |
        "pm_message_worker" | "pm_worker_status" | "pm_stop_worker" | "pm_observe")
}

const LOCAL_ROUTER: &str = "local-router";

pub async fn ensure_schema(db: &SqlitePool) -> Result<(), AppError> {
    async fn ensure_column(tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>, table: &str, column: &str, ddl: &str) -> Result<(), AppError> {
        let exists: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name=?"))
            .bind(column).fetch_one(&mut **tx).await?;
        if exists == 0 { sqlx::query(ddl).execute(&mut **tx).await?; }
        Ok(())
    }
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS project_pm_sessions (
            project_identity TEXT PRIMARY KEY, project_path TEXT NOT NULL, session_id TEXT NOT NULL UNIQUE,
            concurrency_limit INTEGER NOT NULL DEFAULT 2, permission_mode TEXT NOT NULL,
            created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS pm_work_items (
            id TEXT PRIMARY KEY, pm_session_id TEXT NOT NULL, client_key TEXT NOT NULL, title TEXT NOT NULL,
            specification TEXT, specification_path TEXT, priority INTEGER NOT NULL DEFAULT 0,
            status TEXT NOT NULL CHECK(status IN ('queued','running','blocked','review','done','failed')),
            worker_session_id TEXT, pull_request TEXT, acceptance_evidence TEXT,
            created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, UNIQUE(pm_session_id, client_key));
         CREATE TABLE IF NOT EXISTS pm_decisions (
            id TEXT PRIMARY KEY, pm_session_id TEXT NOT NULL, work_item_id TEXT, summary TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'pending', created_at INTEGER NOT NULL, resolved_at INTEGER);
         CREATE TABLE IF NOT EXISTS pm_events (
            id TEXT PRIMARY KEY, pm_session_id TEXT NOT NULL, work_item_id TEXT, worker_session_id TEXT,
            kind TEXT NOT NULL, detail TEXT NOT NULL, created_at INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS pm_idempotency (
            pm_session_id TEXT NOT NULL, operation TEXT NOT NULL, client_key TEXT NOT NULL,
            result_id TEXT NOT NULL, created_at INTEGER NOT NULL, PRIMARY KEY(pm_session_id, operation, client_key));"
    ).execute(db).await?;
    let mut tx = crate::storage::db::begin_write(db).await?;
    for ddl in super::pm_tasks::SCHEMA.split_terminator(';') {
        sqlx::query(ddl).execute(&mut *tx).await?;
    }
    ensure_column(&mut tx, "pm_work_items", "repo", "ALTER TABLE pm_work_items ADD COLUMN repo TEXT NOT NULL DEFAULT ''").await?;
    ensure_column(&mut tx, "pm_work_items", "attachment_links", "ALTER TABLE pm_work_items ADD COLUMN attachment_links TEXT NOT NULL DEFAULT ''").await?;
    ensure_column(&mut tx, "project_pm_sessions", "merged_into", "ALTER TABLE project_pm_sessions ADD COLUMN merged_into TEXT").await?;
    tx.commit().await?;
    crate::commands::queued_delivery::ensure_schema(db).await?;
    Ok(())
}

/// Promote the oldest existing PM without replacing its conversation. Move only
/// unfinished work, preserving row IDs and keeping all other conversations.
pub async fn migrate_local_router(db: &SqlitePool) -> Result<(), AppError> {
    ensure_schema(db).await?;
    let mut tx = crate::storage::db::begin_write(db).await?;
    let rows = sqlx::query("SELECT p.* FROM project_pm_sessions p JOIN sessions s ON s.id=p.session_id WHERE p.merged_into IS NULL AND s.kind='project_pm' ORDER BY (p.project_identity=?) DESC,p.created_at,p.session_id")
        .bind(LOCAL_ROUTER).fetch_all(&mut *tx).await?;
    if let Some(first) = rows.first() {
        let router: String = first.get("session_id");
        for row in &rows {
            let old: String = row.get("session_id");
            let path: String = row.get("project_path");
            let repo = project_identity(&path)?;
            sqlx::query("UPDATE pm_work_items SET repo=? WHERE pm_session_id=? AND repo=''")
                .bind(&repo).bind(&old).execute(&mut *tx).await?;
            if old == router { continue; }
            let items = sqlx::query("SELECT id,client_key,worker_session_id FROM pm_work_items WHERE pm_session_id=? AND status NOT IN ('done','failed') ORDER BY id")
                .bind(&old).fetch_all(&mut *tx).await?;
            for item in items {
                let id: String = item.get("id");
                let mut key: String = item.get("client_key");
                while sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM pm_work_items WHERE pm_session_id=? AND client_key=?)")
                    .bind(&router).bind(&key).fetch_one(&mut *tx).await? {
                    key = format!("legacy:{id}:{key}");
                }
                sqlx::query("UPDATE pm_work_items SET pm_session_id=?,client_key=? WHERE id=?")
                    .bind(&router).bind(&key).bind(&id).execute(&mut *tx).await?;
                sqlx::query("UPDATE pm_decisions SET pm_session_id=? WHERE pm_session_id=? AND work_item_id=? AND status='pending'")
                    .bind(&router).bind(&old).bind(&id).execute(&mut *tx).await?;
                if let Some(worker) = item.get::<Option<String>, _>("worker_session_id") {
                    sqlx::query("UPDATE sessions SET parent_session_id=? WHERE id=? AND parent_session_id=?")
                        .bind(&router).bind(worker).bind(&old).execute(&mut *tx).await?;
                }
                sqlx::query("INSERT INTO pm_events VALUES(?,?,?,NULL,'work_item_migrated',?,?)")
                    .bind(uuid::Uuid::new_v4().to_string()).bind(&router).bind(&id)
                    .bind(serde_json::json!({"fromSessionId":old,"repo":repo}).to_string()).bind(now_ms()).execute(&mut *tx).await?;
            }
            sqlx::query("UPDATE project_pm_sessions SET merged_into=? WHERE session_id=?")
                .bind(&router).bind(&old).execute(&mut *tx).await?;
            sqlx::query("UPDATE sessions SET kind='project_pm_archived' WHERE id=?")
                .bind(&old).execute(&mut *tx).await?;
        }
        sqlx::query("UPDATE project_pm_sessions SET project_identity=? WHERE session_id=?")
            .bind(LOCAL_ROUTER).bind(&router).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(())
}

fn row_pm(row: &sqlx::sqlite::SqliteRow) -> ProjectPm {
    ProjectPm { session_id: row.get("session_id"), project_identity: row.get("project_identity"),
        project_path: row.get("project_path"), concurrency_limit: row.get("concurrency_limit"),
        permission_mode: row.get("permission_mode"), runtime_available: false }
}

async fn runtime_available(db:&SqlitePool)->bool{
    let required_tables:[&str;4]=["project_pm_sessions","pm_work_items","queued_dispatch_messages","thin_session_state"];
    for table in required_tables { if sqlx::query_scalar::<_,i64>("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?").bind(table).fetch_one(db).await.unwrap_or(0)!=1{return false;} }
    crate::tools::pm_runtime::definitions().len()==6
}

async fn local_router(db: &SqlitePool) -> Result<Option<ProjectPm>, AppError> {
    let row = sqlx::query("SELECT * FROM project_pm_sessions WHERE project_identity=? AND merged_into IS NULL")
        .bind(LOCAL_ROUTER).fetch_optional(db).await?;
    let Some(row) = row else { return Ok(None); };
    let mut pm = row_pm(&row);
    pm.runtime_available = runtime_available(db).await;
    Ok(Some(pm))
}

async fn project_pm_for_dispatch(db: &SqlitePool) -> Result<ProjectPm, AppError> {
    ensure_schema(db).await?;
    crate::agent::thin_state::ensure(db).await?;
    if let Some(pm) = local_router(db).await? { return Ok(pm); }
    let row = sqlx::query("SELECT cwd,model_id FROM sessions WHERE kind='project' ORDER BY updated_at DESC,id LIMIT 1")
        .fetch_optional(db).await?.ok_or_else(|| AppError::Other("configure a model in a local session before starting the Router".into()))?;
    ensure_project_pm(db,row.get::<&str,_>("cwd"),row.get::<&str,_>("model_id"),"standard",0).await}
fn row_item(row: &sqlx::sqlite::SqliteRow) -> WorkItem {
    WorkItem { id: row.get("id"), client_key: row.get("client_key"), repo: row.get("repo"), title: row.get("title"),
        specification: row.get("specification"), specification_path: row.get("specification_path"),
        priority: row.get("priority"), status: row.get("status"), worker_session_id: row.get("worker_session_id"),
        pull_request: row.get("pull_request"), acceptance_evidence: row.get("acceptance_evidence"),
        created_at: row.get("created_at"), updated_at: row.get("updated_at") }
}

pub async fn ensure_project_pm(db: &SqlitePool, project: &str, model: &str, permission: &str, limit: i64) -> Result<ProjectPm, AppError> {
    ensure_schema(db).await?;
    let identity = LOCAL_ROUTER;
    if let Some(row) = sqlx::query("SELECT * FROM project_pm_sessions WHERE project_identity=? AND merged_into IS NULL").bind(identity).fetch_optional(db).await? {
        let mut pm = row_pm(&row);
        pm.runtime_available = runtime_available(db).await;
        return Ok(pm);
    }
    let session_id = stable_id("pm-session", identity);
    let now = now_ms();
    let mode = if matches!(permission, "safe" | "standard" | "trusted") { permission } else { "standard" };
    let mut tx = crate::storage::db::begin_write(db).await?;
    sqlx::query("INSERT OR IGNORE INTO sessions(id,title,cwd,model_id,created_at,updated_at,kind,permission_mode,delivery_mode) VALUES(?, '项目数字人', ?, ?, ?, ?, 'project_pm', ?, 'thin')")
        .bind(&session_id).bind(project).bind(model).bind(now).bind(now).bind(mode).execute(&mut *tx).await?;
    sqlx::query("INSERT OR IGNORE INTO project_pm_sessions(project_identity,project_path,session_id,concurrency_limit,permission_mode,created_at,updated_at) VALUES(?,?,?,?,?,?,?)")
        .bind(&identity).bind(project).bind(&session_id).bind(limit).bind(mode).bind(now).bind(now).execute(&mut *tx).await?;
    tx.commit().await?;
    let row = sqlx::query("SELECT * FROM project_pm_sessions WHERE project_identity=?").bind(identity).fetch_one(db).await?;
    let mut pm=row_pm(&row); pm.runtime_available=runtime_available(db).await; Ok(pm)
}

pub async fn create_work_item(db: &SqlitePool, pm: &str, repo: &str, key: &str, title: &str, spec: Option<&str>, spec_path: Option<&str>, priority: i64) -> Result<WorkItem, AppError> {
    Ok(create_with_links(db,pm,repo,key,title,spec,spec_path,priority,"").await?.0)
}

fn conflict() -> AppError { AppError::Other("PM client_key conflict: target or request mismatch".into()) }

pub(crate) async fn create_with_links(db: &SqlitePool, pm: &str, repo: &str, key: &str, title: &str, spec: Option<&str>, spec_path: Option<&str>, priority: i64, links: &str) -> Result<(WorkItem,bool), AppError> {
    let input = std::path::Path::new(repo);
    if !input.is_absolute() || !input.is_dir() {
        return Err(AppError::Other("repo must be an absolute path to an existing local directory".into()));
    }
    let canonical = input.canonicalize().map_err(|err| AppError::Other(format!("cannot resolve repo: {err}")))?;
    let path = canonical.to_str().ok_or_else(|| AppError::Other("repo path is not valid UTF-8".into()))?;
    let repo = if cfg!(windows) { project_identity(path)? } else { path.to_owned() };
    ensure_schema(db).await?;
    if title.trim().is_empty() || key.trim().is_empty() { return Err(AppError::Other("title and client_key must not be empty".into())); }
    let id = stable_id("work-item", &format!("{pm}:{key}")); let now = now_ms();
    let mut tx = crate::storage::db::begin_write(db).await?;
    let inserted = sqlx::query("INSERT INTO pm_work_items(id,pm_session_id,repo,client_key,title,specification,specification_path,priority,status,created_at,updated_at,attachment_links) VALUES(?,?,?,?,?,?,?,?,'queued',?,?,?) ON CONFLICT(pm_session_id,client_key) DO NOTHING")
        .bind(&id).bind(pm).bind(&repo).bind(key).bind(title).bind(spec).bind(spec_path).bind(priority).bind(now).bind(now).bind(links).execute(&mut *tx).await?.rows_affected() == 1;
    let row = sqlx::query("SELECT * FROM pm_work_items WHERE pm_session_id=? AND client_key=? AND repo=? AND title=? AND specification IS ? AND specification_path IS ? AND priority=? AND attachment_links=?")
        .bind(pm).bind(key).bind(repo).bind(title).bind(spec).bind(spec_path).bind(priority).bind(links)
        .fetch_optional(&mut *tx).await?.ok_or_else(conflict)?;
    tx.commit().await?;
    Ok((row_item(&row),inserted))
}

fn bounded_permission(pm: &str, requested: Option<&str>) -> String {
    let rank = |value: &str| match value { "trusted" => 2, "standard" => 1, _ => 0 };
    let requested = requested.unwrap_or(pm);
    if rank(requested) <= rank(pm) { requested.to_string() } else { pm.to_string() }
}

pub async fn start_worker(db: &SqlitePool, pm: &str, item_id: &str, key: &str, requested_permission: Option<&str>) -> Result<WorkerStart, AppError> {
    start_worker_with_links(db, pm, item_id, key, requested_permission, "").await
}

pub async fn start_worker_with_links(db: &SqlitePool, pm: &str, item_id: &str, key: &str, requested_permission: Option<&str>, links: &str) -> Result<WorkerStart, AppError> {
    ensure_schema(db).await?;
    super::queued_delivery::ensure_schema(db).await?;
    let mut tx = crate::storage::db::begin_write(db).await?;
    let signature = stable_id("start-request", &serde_json::json!([item_id,requested_permission,links]).to_string());
    let receipt: Option<String> = sqlx::query_scalar("SELECT result_id FROM pm_idempotency WHERE pm_session_id=? AND operation='start_worker' AND client_key=?")
        .bind(pm).bind(key).fetch_optional(&mut *tx).await?;
    let existing: Option<(String,String)> = sqlx::query_as("SELECT s.id,s.permission_mode FROM pm_work_items i JOIN sessions s ON i.worker_session_id=s.id WHERE i.id=? AND i.pm_session_id=? AND s.parent_session_id=i.pm_session_id AND s.kind='pm_worker' AND s.cwd=i.repo AND i.repo<>''")
        .bind(item_id).bind(pm).fetch_optional(&mut *tx).await?;
    if let Some((worker,permission)) = existing {
        if let Some(id) = receipt {
            let original: Option<String> = sqlx::query_scalar("SELECT result_id FROM pm_idempotency WHERE pm_session_id=? AND operation='start_request' AND client_key=?")
                .bind(pm).bind(key).fetch_optional(&mut *tx).await?;
            if id != worker || match original {
                Some(value) => value != signature,
                None => !links.is_empty() || requested_permission.is_some_and(|p| p != permission),
            } { return Err(conflict()); }
        } else {
            sqlx::query("INSERT INTO pm_idempotency VALUES(?,'start_worker',?,?,?),(?,'start_request',?,?,?)")
                .bind(pm).bind(key).bind(&worker).bind(now_ms()).bind(pm).bind(key).bind(signature).bind(now_ms()).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        return Ok(WorkerStart { work_item_id: item_id.into(), worker_session_id: worker, permission_mode: permission });
    }
    if receipt.is_some() { return Err(conflict()); }
    let pm_row = sqlx::query("SELECT p.permission_mode,s.model_id FROM project_pm_sessions p JOIN sessions s ON s.id=p.session_id WHERE p.session_id=? AND p.merged_into IS NULL").bind(pm).fetch_one(&mut *tx).await?;
    let pm_permission: String = pm_row.get("permission_mode"); let model: String = pm_row.get("model_id");
    let item_row = sqlx::query("SELECT repo,title,specification,specification_path,attachment_links FROM pm_work_items WHERE id=? AND pm_session_id=? AND worker_session_id IS NULL AND status='queued'").bind(item_id).bind(pm).fetch_optional(&mut *tx).await?.ok_or_else(conflict)?;
    let project: String = item_row.get("repo");
    if !std::path::Path::new(&project).is_absolute() || !std::path::Path::new(&project).is_dir() {
        return Err(AppError::Other("work item repo is no longer an existing local directory".into()));
    }
    let title: String = item_row.get("title"); let spec: Option<String> = item_row.get("specification"); let spec_path: Option<String> = item_row.get("specification_path");
    let worker = stable_id("worker-session", &format!("{pm}:{item_id}:{key}")); let permission = bounded_permission(&pm_permission, requested_permission); let now = now_ms();
    let stored_links: String = item_row.get("attachment_links");
    let mut first = format!("工作项：{title}\n\n规格全文：\n{}{}", spec.unwrap_or_default(), spec_path.map(|p| format!("\n规格文件：{p}")).unwrap_or_default());
    for link in stored_links.lines().chain(links.lines()) {
        if !first.lines().any(|line| line == link) { first.push('\n'); first.push_str(link); }
    }
    sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,parent_session_id,kind,permission_mode,delivery_mode) VALUES(?,?,?,?,?,?,?,'pm_worker',?,'thin')")
        .bind(&worker).bind(&title).bind(project).bind(model).bind(now).bind(now).bind(pm).bind(&permission).execute(&mut *tx).await?;
    sqlx::query("UPDATE pm_work_items SET worker_session_id=?,updated_at=? WHERE id=? AND pm_session_id=? AND worker_session_id IS NULL")
        .bind(&worker).bind(now).bind(item_id).bind(pm).execute(&mut *tx).await?;
    sqlx::query("INSERT INTO pm_idempotency VALUES(?,'start_worker',?,?,?),(?,'start_request',?,?,?)")
        .bind(pm).bind(key).bind(&worker).bind(now).bind(pm).bind(key).bind(signature).bind(now).execute(&mut *tx).await?;
    super::queued_delivery::enqueue_in(&mut tx,&worker,first.trim(),&format!("pm-start:{key}"),None).await?;
    sqlx::query("INSERT INTO pm_events VALUES(?,?,?,?,'worker_queued','工作会话已排队',?)")
        .bind(uuid::Uuid::new_v4().to_string()).bind(pm).bind(item_id).bind(&worker).bind(now).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(WorkerStart { work_item_id: item_id.into(), worker_session_id: worker, permission_mode: permission })
}

// Only replay explicit pending receipts. Old terminal items may already have been delivered.
pub(crate) async fn retry_worker_wakeups(db: &SqlitePool) -> Result<(), AppError> {
    use super::queued_delivery as queue;
    // The regular dispatch scan also runs while idle. Avoid a writer lock if no PM has room.
    let parents: Vec<String> = sqlx::query_scalar(
        "SELECT p.session_id FROM project_pm_sessions p JOIN sessions s ON s.id=p.session_id
         WHERE p.merged_into IS NULL
           AND EXISTS (SELECT 1 FROM pm_idempotency WHERE pm_session_id=p.session_id AND operation='pending_wakeup')
           AND (SELECT COUNT(*) FROM queued_dispatch_messages
                WHERE session_id=p.session_id AND status IN ('queued','delivering')) < ?"
    ).bind(queue::QUEUED_DISPATCH_MAX).fetch_all(db).await?;
    for pm in parents {
        let mut tx = crate::storage::db::begin_write(db).await?;
        // Recheck under the writer lock so racing drains cannot duplicate the queue row or event.
        let rows = sqlx::query(
            "SELECT i.id, i.worker_session_id, i.status, i.acceptance_evidence
             FROM pm_idempotency r JOIN pm_work_items i
               ON i.pm_session_id=r.pm_session_id AND i.id=r.client_key AND i.worker_session_id=r.result_id
             WHERE r.pm_session_id=? AND r.operation='pending_wakeup'
             ORDER BY r.rowid LIMIT ?"
        ).bind(&pm).bind(queue::QUEUED_DISPATCH_MAX).fetch_all(&mut *tx).await?;
        for row in rows {
            let item: String = row.get("id");
            let worker: String = row.get("worker_session_id");
            let status: String = row.get("status");
            let detail: Option<String> = row.get("acceptance_evidence");
            let message = serde_json::json!({
                "type": "pm_worker_transition", "workItemId": item, "workerSessionId": worker,
                "status": status, "detail": detail.unwrap_or_default()
            }).to_string();
            let key = format!("pm-transition:{item}:{status}");
            match queue::enqueue_in(&mut tx, &pm, &message, &key, None).await {
                Ok(_) => {}
                Err(AppError::Other(reason)) if reason == queue::QUEUE_FULL => break,
                Err(error) => return Err(error),
            }
            sqlx::query("INSERT INTO pm_events VALUES(?,?,?,?,'worker_wakeup',?,?)")
                .bind(uuid::Uuid::new_v4().to_string()).bind(&pm).bind(&item).bind(&worker)
                .bind(format!("工作会话状态变为{status}")).bind(now_ms()).execute(&mut *tx).await?;
            sqlx::query("DELETE FROM pm_idempotency WHERE pm_session_id=? AND operation='pending_wakeup' AND client_key=?")
                .bind(&pm).bind(&item).execute(&mut *tx).await?;
        }
        tx.commit().await?;
    }
    Ok(())
}

pub async fn schedule_next_with_links(db: &SqlitePool, pm: &str, attachment: Option<(&str, &str)>) -> Result<Vec<WorkerStart>, AppError> {
    if let Some((item, links)) = attachment.filter(|(_, links)| !links.is_empty()) {
        sqlx::query("UPDATE pm_work_items SET attachment_links=? WHERE id=? AND pm_session_id=? AND status='queued' AND attachment_links=''")
            .bind(links).bind(item).bind(pm).execute(db).await?;
    }
    schedule_next(db, pm).await
}

pub async fn schedule_next(db: &SqlitePool, pm: &str) -> Result<Vec<WorkerStart>, AppError> {
    ensure_schema(db).await?;
    // Legacy concurrency_limit is metadata only. Bound rows already own a durable queue entry.
    let rows = sqlx::query("SELECT id,client_key FROM pm_work_items WHERE pm_session_id=? AND status='queued' AND worker_session_id IS NULL ORDER BY priority DESC,created_at,id")
        .bind(pm).fetch_all(db).await?;
    let mut started = Vec::new();
    for row in rows { let id: String=row.get("id"); let key: String=row.get("client_key"); started.push(start_worker(db,pm,&id,&format!("auto:{key}"),None).await?); }
    Ok(started)
}

pub async fn message_worker(db: &SqlitePool, pm: &str, item: &str, key: &str, content: &str) -> Result<String, AppError> {
    super::queued_delivery::ensure_schema(db).await?;
    let mut tx = crate::storage::db::begin_write(db).await?;
    let (worker,status): (String,String) = sqlx::query_as("SELECT s.id,i.status FROM pm_work_items i JOIN sessions s ON i.worker_session_id=s.id WHERE i.id=? AND i.pm_session_id=? AND s.parent_session_id=i.pm_session_id AND s.kind='pm_worker' AND s.cwd=i.repo AND i.repo<>''")
        .bind(item).bind(pm).fetch_optional(&mut *tx).await?.ok_or_else(conflict)?;
    let client = format!("pm-message:{key}");
    let prior: Vec<(String,String,String)> = sqlx::query_as("SELECT q.id,q.session_id,q.content FROM queued_dispatch_messages q JOIN sessions s ON s.id=q.session_id WHERE s.parent_session_id=? AND s.kind='pm_worker' AND q.client_message_id=? LIMIT 2")
        .bind(pm).bind(&client).fetch_all(&mut *tx).await?;
    if let [(id,target,body)] = prior.as_slice() {
        if target == &worker && body == content.trim() { return Ok(id.clone()); }
    }
    if !prior.is_empty() { return Err(conflict()); }
    if !matches!(status.as_str(), "queued" | "running") { return Err(AppError::Other("worker is not running".into())); }
    let message = super::queued_delivery::enqueue_in(&mut tx,&worker,content.trim(),&client,None).await?;
    sqlx::query("INSERT INTO pm_events VALUES(?,?,?,?,'worker_message_queued','后续消息已排队',?)")
        .bind(uuid::Uuid::new_v4().to_string()).bind(pm).bind(item).bind(&worker).bind(now_ms()).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(message.id)
}

pub async fn worker_transition(db: &SqlitePool, worker: &str, status: &str, detail: Option<&str>) -> Result<(), AppError> {
    transition_worker(db, worker, status, detail, false).await
}

pub(crate) async fn stop_worker(db: &SqlitePool, worker: &str, reason: &str) -> Result<(), AppError> {
    transition_worker(db, worker, "blocked", Some(reason), true).await
}

async fn transition_worker(db: &SqlitePool, worker: &str, status: &str, detail: Option<&str>, explicit_stop: bool) -> Result<(), AppError> {
    if !matches!(status, "blocked"|"review"|"done"|"failed") { return Err(AppError::Other("unsupported worker status".into())); }
    let schema_ready:i64=sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='pm_work_items'").fetch_one(db).await?;
    if schema_ready==0 { return Ok(()); }
    let Some(row) = sqlx::query("SELECT pm_session_id,id,status FROM pm_work_items WHERE worker_session_id=?").bind(worker).fetch_optional(db).await? else { return Ok(()); };
    let pm: String=row.get("pm_session_id"); let item: String=row.get("id"); let previous: String=row.get("status");
    if !explicit_stop && matches!(previous.as_str(),"blocked"|"review"|"done"|"failed") { return Ok(()); }
    let now=now_ms();
    let mut tx = crate::storage::db::begin_write(db).await?;
    let changed=sqlx::query("UPDATE pm_work_items SET status=?,acceptance_evidence=COALESCE(?,acceptance_evidence),updated_at=? WHERE id=? AND status IN ('queued','running') AND worker_session_id=?").bind(status).bind(detail).bind(now).bind(&item).bind(worker).execute(&mut *tx).await?.rows_affected();
    if explicit_stop {
        // A completion may race with stop. Preserve its ledger result but retire outstanding PM dispatches.
        sqlx::query("UPDATE queued_dispatch_messages SET status='failed',failure_reason=?,updated_at=?
            WHERE session_id=? AND status IN ('queued','delivering')
            AND (client_message_id GLOB 'pm-start:*' OR client_message_id GLOB 'pm-message:*')")
            .bind(status).bind(now).bind(worker).execute(&mut *tx).await?;
    }
    if changed == 0 {
        tx.commit().await?;
        return Ok(());
    }
    // The terminal result, decision and retry identity must survive the same crash boundary.
    sqlx::query("INSERT INTO pm_idempotency VALUES(?,'pending_wakeup',?,?,?)")
        .bind(&pm).bind(&item).bind(worker).bind(now).execute(&mut *tx).await?;
    if matches!(status,"failed"|"blocked") {
        let id=stable_id("decision",&format!("{pm}:{item}:{status}"));
        sqlx::query("INSERT OR IGNORE INTO pm_decisions(id,pm_session_id,work_item_id,summary,status,created_at) VALUES(?,?,?,?,'pending',?)")
            .bind(id).bind(&pm).bind(&item).bind(detail.unwrap_or("需要决定下一步处理方式")).bind(now).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    retry_worker_wakeups(db).await?;
    schedule_next(db,&pm).await?; Ok(())
}

// Only a delivered initial dispatch and its live, bound turn prove admission.
// A headless consumer allocates its own root; match the exact first user message there.
async fn refresh_admissions(db: &SqlitePool, pm: &str) -> Result<(), AppError> {
    sqlx::query("UPDATE pm_work_items AS i SET status='running',updated_at=?
        WHERE i.pm_session_id=? AND i.status='queued' AND i.worker_session_id IS NOT NULL
        AND EXISTS (SELECT 1 FROM sessions s
          JOIN queued_dispatch_messages q ON q.session_id=s.id
          JOIN chat_run_controls c ON c.session_id=s.id
          JOIN chat_turn_state t ON t.session_id=s.id AND t.root_turn_id=c.root_turn_id AND t.objective_id=c.objective_id
          JOIN messages m ON m.session_id=s.id AND m.id=t.root_turn_id AND m.role='user'
          WHERE s.id=i.worker_session_id AND s.kind='pm_worker' AND s.parent_session_id=i.pm_session_id AND s.cwd=i.repo
          AND q.client_message_id GLOB 'pm-start:*' AND q.status='delivered'
          AND (q.root_turn_id=t.root_turn_id OR (m.content=q.content AND m.rowid=(SELECT min(rowid) FROM messages WHERE session_id=s.id AND role='user')))
          AND c.status='active' AND c.settled_at IS NULL AND t.status='active' AND t.completed_at IS NULL
          AND NOT EXISTS (SELECT 1 FROM chat_session_cancel_intents WHERE session_id=s.id AND status='requested'))")
        .bind(now_ms()).bind(pm).execute(db).await?;
    Ok(())
}

pub async fn worker_status(db:&SqlitePool,pm:&str,item_id:&str)->Result<WorkerStatus,AppError>{
    refresh_admissions(db,pm).await?;
    let row=sqlx::query("SELECT * FROM pm_work_items WHERE id=? AND pm_session_id=?").bind(item_id).bind(pm).fetch_one(db).await?;
    let item=row_item(&row); let worker=item.worker_session_id.clone().ok_or_else(||AppError::Other("work item has no worker session".into()))?;
    let session_state=crate::agent::thin_state::load(db,&worker).await?.map(|state|state.state.as_str().to_string()).unwrap_or_else(||item.status.clone());
    let latest_assistant_summary=sqlx::query_scalar::<_,String>("SELECT content FROM messages WHERE session_id=? AND role='assistant' ORDER BY created_at DESC,id DESC LIMIT 1").bind(&worker).fetch_optional(db).await?.map(|text|text.chars().take(240).collect());
    let approvals_table:i64=sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='permission_intents'").fetch_one(db).await?;
    let pending_approvals=if approvals_table==0{0}else{sqlx::query_scalar("SELECT COUNT(*) FROM permission_intents WHERE session_id=? AND status='pending'").bind(&worker).fetch_one(db).await?};
    let ci_summary=if item.pull_request.is_some(){sqlx::query_scalar::<_,String>("SELECT completed_reason FROM thin_external_observations WHERE session_id=?").bind(&worker).fetch_optional(db).await.ok().flatten()}else{None};
    Ok(WorkerStatus{pull_request:item.pull_request.clone(),work_item:item,session_state,latest_assistant_summary,pending_approvals,ci_summary})
}

pub async fn reconcile_runtime(db:&SqlitePool)->Result<usize,AppError>{
    ensure_schema(db).await?; crate::agent::thin_state::ensure(db).await?;
    let rows=sqlx::query(
        "SELECT item.worker_session_id,
                thin.reason,thin.failure_signature,COALESCE(thin.consecutive_failures,0) AS consecutive_failures,
                (SELECT objective.status FROM objectives objective WHERE objective.session_id=item.worker_session_id AND objective.status IN ('completed','failed','cancelled') ORDER BY objective.updated_at DESC,objective.rowid DESC LIMIT 1) AS objective_status
         FROM pm_work_items item
         LEFT JOIN thin_session_state thin ON thin.session_id=item.worker_session_id AND thin.state='ended'
         WHERE item.status IN ('queued','running') AND item.worker_session_id IS NOT NULL AND (thin.session_id IS NOT NULL OR EXISTS(SELECT 1 FROM objectives objective WHERE objective.session_id=item.worker_session_id AND objective.status IN ('completed','failed','cancelled')))"
    ).fetch_all(db).await?;
    let mut count=0;
    for row in rows {
        let worker:String=row.get("worker_session_id");
        let reason:Option<String>=row.get("reason");
        let failure_signature:Option<String>=row.get("failure_signature");
        let consecutive_failures:i64=row.get("consecutive_failures");
        let objective_status:Option<String>=row.get("objective_status");
        let status=if reason.is_some() || failure_signature.is_some() || consecutive_failures>0 {
            crate::agent::thin_state::worker_outcome_status(reason.as_deref(),failure_signature.as_deref(),consecutive_failures)
        } else {
            match objective_status.as_deref() { Some("completed")=>"done",Some("cancelled")=>"blocked",_=>"failed" }
        };
        worker_transition(db,&worker,status,reason.as_deref().or(objective_status.as_deref())).await?;
        count+=1;
    }
    retry_worker_wakeups(db).await?;
    Ok(count)
}

pub async fn snapshot(db: &SqlitePool, pm: &str) -> Result<PmSnapshot, AppError> {
    refresh_admissions(db,pm).await?;
    let pm_row=sqlx::query("SELECT * FROM project_pm_sessions WHERE session_id=?").bind(pm).fetch_one(db).await?;
    let items=sqlx::query("SELECT * FROM pm_work_items WHERE pm_session_id=? ORDER BY priority DESC,created_at,id").bind(pm).fetch_all(db).await?.iter().map(row_item).collect();
    let decisions=sqlx::query("SELECT * FROM pm_decisions WHERE pm_session_id=? ORDER BY created_at,id").bind(pm).fetch_all(db).await?.iter().map(|r| PmDecision{id:r.get("id"),work_item_id:r.get("work_item_id"),summary:r.get("summary"),status:r.get("status"),created_at:r.get("created_at")}).collect();
    let events=sqlx::query("SELECT * FROM pm_events WHERE pm_session_id=? ORDER BY created_at,id").bind(pm).fetch_all(db).await?.iter().map(|r| PmEvent{id:r.get("id"),work_item_id:r.get("work_item_id"),worker_session_id:r.get("worker_session_id"),kind:r.get("kind"),detail:r.get("detail"),created_at:r.get("created_at")}).collect();
    let mut pm=row_pm(&pm_row); pm.runtime_available=runtime_available(db).await;
    Ok(PmSnapshot{pm,items,decisions,events})
}

// Only the first explicit open needs a project. Never rebind an existing Router.
async fn ensure_sidebar_pm(
    db: &SqlitePool, project: &str, model: &str, permission: &str, limit: i64,
) -> Result<ProjectPm, AppError> {
    if let Some(pm) = local_router(db).await? {
        return Ok(pm);
    }
    let path = std::path::Path::new(project);
    if model.trim().is_empty() || !path.is_absolute() || !path.is_dir() {
        return Err(AppError::Other("A local project and selected model are required".into()));
    }
    let mode = if permission == "safe" { "safe" } else { "standard" };
    ensure_project_pm(db, project, model, mode, limit).await
}

#[command]
pub async fn pm_ensure(
    project: String, model: String, permission_mode: String, concurrency_limit: Option<i64>,
    state: State<'_, AppState>,
) -> Result<ProjectPm, AppError> {
    let db = state.db.read().await.clone();
    ensure_sidebar_pm(&db, &project, &model, &permission_mode, concurrency_limit.unwrap_or_default()).await
}
#[command] pub async fn pm_status(project:Option<String>,state:State<'_,AppState>)->Result<PmSnapshot,AppError>{ let _ = project; let db=state.db.read().await.clone(); let pm=local_router(&db).await?.ok_or_else(|| AppError::Other("Router has not been initialized".into()))?; snapshot(&db,&pm.session_id).await }
#[command] pub async fn pm_send(project:Option<String>,request_id:String,message:String,state:State<'_,AppState>)->Result<String,AppError>{ let _ = project; let db=state.db.read().await.clone(); Ok(enqueue_orchestrator_message(&db, &request_id, &message).await?.id) }

async fn enqueue_orchestrator_message(db: &SqlitePool, request_id: &str, message: &str) -> Result<crate::commands::queued_delivery::QueuedDispatchMessage, AppError> {
    if request_id.trim().is_empty() { return Err(AppError::Other("request_id must not be empty".into())); }
    let pm = project_pm_for_dispatch(db).await?;
    if !pm.runtime_available { return Err(AppError::Other("PM runtime is not fully wired".into())); }
    crate::commands::queued_delivery::enqueue(db, &pm.session_id, message, &format!("pm-send:{request_id}"), None).await
}
#[command] pub async fn pm_list_decisions(project:Option<String>,state:State<'_,AppState>)->Result<Vec<PmDecision>,AppError>{ Ok(pm_status(project,state).await?.decisions.into_iter().filter(|d|d.status=="pending").collect()) }

#[cfg(test)]
mod tests {
    async fn admit_workers(db: &SqlitePool, workers: &[WorkerStart]) {
        for worker in workers {
            let id = &worker.worker_session_id;
            let row = crate::commands::queued_delivery::claim_next_background(db,id).await.unwrap().unwrap();
            let admission = crate::commands::chat::admit_headless_chat_turn(db,id,&row.content).await.unwrap();
            assert_eq!(admission.objective.session_id.as_deref(), Some(id.as_str()));
            crate::commands::queued_delivery::mark_delivered(db,id,&row.id).await.unwrap();
            let pm: String = sqlx::query_scalar("SELECT parent_session_id FROM sessions WHERE id=?").bind(id).fetch_one(db).await.unwrap();
            assert_eq!(worker_status(db,&pm,&worker.work_item_id).await.unwrap().work_item.status,"running");
            assert!(crate::commands::queued_delivery::claim_next_background(db,id).await.unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn dot032f_no_slots() {
        let mut results = Vec::new();
        for (limit, count) in [(0,3), (2,3), (1,3), (8,11)] {
            let (dir, db) = real_db().await;
            let path = dir.path().to_str().unwrap();
            let pm = ensure_sidebar_pm(&db,path,"model","safe",limit).await.unwrap();
            let reused = ensure_sidebar_pm(&db,path,"model","trusted",99).await.unwrap();
            assert_eq!(reused.concurrency_limit,limit);
            let mut workers = Vec::new();
            for i in 0..count {
                let key = format!("job-{i}");
                create_work_item(&db,&pm.session_id,path,&key,&key,Some("fixture"),None,i).await.unwrap();
                workers.extend(schedule_next(&db,&pm.session_id).await.unwrap());
            }
            assert!(schedule_next(&db,&pm.session_id).await.unwrap().is_empty());
            let counts: (i64,i64,i64) = sqlx::query_as("SELECT count(*),count(DISTINCT s.id),sum(i.status='queued') FROM pm_work_items i JOIN sessions s ON i.worker_session_id=s.id JOIN queued_dispatch_messages q ON q.session_id=s.id WHERE s.parent_session_id=? AND s.kind='pm_worker' AND s.permission_mode='safe' AND q.status='queued'")
                .bind(&pm.session_id).fetch_one(&db).await.unwrap();
            results.push(counts);
            admit_workers(&db,&workers).await;
            assert_eq!(snapshot(&db,&pm.session_id).await.unwrap().items.iter().filter(|item| item.status=="running").count() as i64,count);
            assert!(schedule_next(&db,&pm.session_id).await.unwrap().is_empty());
        }
        assert_eq!(results,[(3,3,3),(3,3,3),(3,3,3),(11,11,11)]);
    }

    #[tokio::test]
    async fn dispatch_key_is_bound_to_request() {
        let (dir, db) = real_db().await;
        let other = tempfile::tempdir().unwrap();
        let a = dir.path().to_str().unwrap();
        let b = other.path().to_str().unwrap();
        let pm = ensure_project_pm(&db,a,"model-a","safe",2).await.unwrap().session_id;
        let create = |repo, key, spec| create_work_item(&db,&pm,repo,key,"same",Some(spec),None,1);
        let one = create(a,"one","A").await.unwrap();
        let two = create(b,"two","B").await.unwrap();
        let cross = create(b,"one","A").await.is_err();
        let changed = create(a,"one","B").await.is_err();
        let (x,y) = tokio::join!(start_worker(&db,&pm,&one.id,"start",None),start_worker(&db,&pm,&one.id,"start",None));
        let worker = x.unwrap().worker_session_id;
        assert_eq!(worker,y.unwrap().worker_session_id);
        assert!(start_worker(&db,&pm,&one.id,"start",Some("trusted")).await.is_err());
        let wrong_start = start_worker(&db,&pm,&two.id,"start",None).await.is_err();
        start_worker(&db,&pm,&two.id,"second",None).await.unwrap();
        let send = |id, text| message_worker(&db,&pm,id,"msg",text);
        let (left,right) = tokio::join!(send(&one.id,"hello"),send(&one.id,"hello"));
        assert_eq!(left.unwrap(),right.unwrap());
        let wrong_target = send(&two.id,"hello").await.is_err();
        let wrong_body = send(&one.id,"bye").await.is_err();
        let events:i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pm_events WHERE kind='worker_message_queued'").fetch_one(&db).await.unwrap();
        assert_eq!((cross,changed,wrong_start,wrong_target,wrong_body,events),(true,true,true,true,true,1));
        sqlx::query("DELETE FROM pm_idempotency WHERE operation='start_request'").execute(&db).await.unwrap();
        worker_transition(&db,&worker,"blocked",Some("stop")).await.unwrap();
        assert_eq!(start_worker(&db,&pm,&one.id,"start",None).await.unwrap().worker_session_id,worker);
        assert!(message_worker(&db,&pm,&one.id,"fresh","resume").await.is_err());
        let retry = create(a,"one","A").await.unwrap();
        assert_eq!(retry.id,one.id);
        assert_eq!(retry.status,"blocked");
        let counts:(i64,i64,i64,i64) = sqlx::query_as("SELECT (SELECT COUNT(*) FROM pm_work_items),(SELECT COUNT(*) FROM sessions WHERE kind='pm_worker'),(SELECT COUNT(*) FROM queued_dispatch_messages WHERE session_id<>?),(SELECT COUNT(*) FROM pm_events WHERE kind='worker_queued')").bind(&pm).fetch_one(&db).await.unwrap();
        assert_eq!(counts,(2,2,3,2));
    }

    use super::*;
    async fn real_db() -> (tempfile::TempDir, SqlitePool) {
        let dir=tempfile::tempdir().unwrap();
        let path=dir.path().join("pm-runtime.sqlite");
        let db=crate::storage::db::connect_startup(path.to_str().unwrap()).await.unwrap();
        (dir,db)
    }
    #[tokio::test]
    async fn dot032_first_open_validates_context_and_preserves_one_local_history() {
        let (dir, db) = real_db().await;
        let path = dir.path().to_str().unwrap();
        assert!(ensure_sidebar_pm(&db, "relative", "chosen", "trusted", 2).await.is_err());
        assert!(ensure_sidebar_pm(&db, path, " ", "trusted", 2).await.is_err());
        assert!(local_router(&db).await.unwrap().is_none());
        let first = ensure_sidebar_pm(&db, path, "chosen", "trusted", 2).await.unwrap();
        assert!(first.runtime_available);
        assert_eq!(first.permission_mode, "standard");
        let other = tempfile::tempdir().unwrap();
        let again = ensure_sidebar_pm(&db, other.path().to_str().unwrap(), "other", "safe", 2).await.unwrap();
        assert_eq!(first.session_id, again.session_id);
        assert_eq!(snapshot(&db, &first.session_id).await.unwrap().pm.session_id, first.session_id);
        let rows: Vec<(String, String)> = sqlx::query_as("SELECT model_id, permission_mode FROM sessions WHERE kind='project_pm'")
            .fetch_all(&db).await.unwrap();
        assert_eq!(rows, vec![("chosen".to_string(), "standard".to_string())]);
    }

    #[test]
    fn pm1g_pm_runtime_never_owns_the_sessions_schema() {
        let source = include_str!("pm_runtime.rs");
        let forbidden = ["CREATE TABLE IF NOT EXISTS ", "sessions"].concat();
        assert!(!source.contains(&forbidden));
    }

    #[tokio::test]
    async fn pdh1_dispatch_with_or_without_legacy_project_uses_one_receipt() {
        use crate::headless_dispatch::{parse_request, Request};
        let (dir, db) = real_db().await;
        let pm = ensure_project_pm(&db, dir.path().to_str().unwrap(), "synthetic", "standard", 2).await.unwrap();
        let mut receipts = Vec::new();
        for raw in [
            r#"{"operation":"pm_send","request_id":"same","message":"synthetic input"}"#,
            r#"{"operation":"pm_send","request_id":"same","message":"synthetic input","project":"/different/repo"}"#,
        ] {
            let Request::PmSend { request_id, message, .. } = parse_request(raw).unwrap() else { panic!("not a PM message"); };
            let row = enqueue_orchestrator_message(&db, &request_id, &message).await.unwrap();
            assert_eq!(row.session_id, pm.session_id);
            assert_eq!(row.client_message_id, "pm-send:same");
            assert_eq!(row.content, "synthetic input");
            receipts.push(row.id);
        }
        assert_eq!(receipts[0], receipts[1]);
    }

    #[tokio::test]
    async fn pdh1_repo_is_required_and_each_worker_uses_its_own_directory() {
        let (first, db) = real_db().await;
        let second = tempfile::tempdir().unwrap();
        let pm = ensure_project_pm(&db, first.path().to_str().unwrap(), "synthetic", "standard", 2).await.unwrap();
        let ctx = crate::tools::ExecCtx {
            cwd: first.path().to_path_buf(), db: Some(db.clone()), session_id: Some(pm.session_id.clone()),
            root_turn_id: None, task_id: None, outer_receipt_id: None, mutation_permit: None, knowledge_library_ids: None, settings: None,
        };
        let missing = first.path().join("not-present");
        let rejected = crate::tools::dispatch("pm_create_work_item", serde_json::json!({"repo": missing, "client_key": "missing", "title": "synthetic"}), &ctx).await.unwrap();
        assert!(rejected.is_error);
        assert!(snapshot(&db, &pm.session_id).await.unwrap().items.is_empty());
        for (key, directory) in [("first", first.path()), ("second", second.path())] {
            let created = crate::tools::dispatch("pm_create_work_item", serde_json::json!({"repo": directory, "client_key": key, "title": key}), &ctx).await.unwrap();
            assert!(!created.is_error, "{}", created.content);
            let (repo, cwd): (String, String) = sqlx::query_as("SELECT i.repo,s.cwd FROM pm_work_items i JOIN sessions s ON s.id=i.worker_session_id WHERE i.pm_session_id=? AND i.client_key=?")
                .bind(&pm.session_id).bind(key).fetch_one(&db).await.unwrap();
            assert_eq!(repo, cwd);
            assert_eq!(std::path::Path::new(&cwd).canonicalize().unwrap(), directory.canonicalize().unwrap());
        }
        assert_eq!(project_identity(r"\\?\C:\WORK\Sub\").unwrap(), "c:/work/sub");
    }

    #[tokio::test]
    async fn pdh1_startup_merges_legacy_ledgers_without_deleting_history() {
        let (dir, db) = real_db().await;
        for (id, path, created) in [("old-a", "/synthetic/one", 1_i64), ("old-b", "C:\\Work\\Two", 2)] {
            sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,kind) VALUES(?, 'legacy', ?, 'synthetic', ?, ?, 'project_pm')")
                .bind(id).bind(path).bind(created).bind(created).execute(&db).await.unwrap();
            sqlx::query("INSERT INTO project_pm_sessions(project_identity,project_path,session_id,permission_mode,created_at,updated_at) VALUES(?,?,?,'standard',?,?)")
                .bind(project_identity(path).unwrap()).bind(path).bind(id).bind(created).bind(created).execute(&db).await.unwrap();
            sqlx::query("INSERT INTO pm_work_items(id,pm_session_id,client_key,title,status,created_at,updated_at) VALUES(?,?, 'same-key','synthetic','queued',?,?)")
                .bind(id).bind(id).bind(created).bind(created).execute(&db).await.unwrap();
            sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES(?,?,'user','old history',?)")
                .bind(id).bind(id).bind(created).execute(&db).await.unwrap();
        }
        db.close().await;
        let path = dir.path().join("pm-runtime.sqlite");
        for _ in 0..2 {
            let db = crate::storage::db::connect_startup(path.to_str().unwrap()).await.unwrap();
            let active: Vec<String> = sqlx::query_scalar("SELECT id FROM sessions WHERE kind='project_pm'").fetch_all(&db).await.unwrap();
            assert_eq!(active, ["old-a"]);
            let merged: String = sqlx::query_scalar("SELECT merged_into FROM project_pm_sessions WHERE session_id='old-b'").fetch_one(&db).await.unwrap();
            assert_eq!(merged, "old-a");
            let history: Vec<String> = sqlx::query_scalar("SELECT session_id FROM messages WHERE content='old history' ORDER BY session_id").fetch_all(&db).await.unwrap();
            assert_eq!(history, ["old-a", "old-b"]);
            let state = snapshot(&db, "old-a").await.unwrap();
            let repos: Vec<_> = state.items.iter().map(|item| (item.id.as_str(), item.repo.as_str())).collect();
            assert_eq!(repos, [("old-a", "/synthetic/one"), ("old-b", "c:/work/two")]);
            assert_eq!(state.events.iter().filter(|event| event.kind == "work_item_migrated").count(), 1);
            db.close().await;
        }
    }

    #[tokio::test]
    async fn pdh1_ensure_reuses_one_router_across_repositories_and_restart() {
        let (dir, db) = real_db().await;
        let first = ensure_project_pm(&db, "/synthetic/one", "synthetic-model", "standard", 2).await.unwrap();
        let second = ensure_project_pm(&db, "/synthetic/two", "synthetic-model", "standard", 2).await.unwrap();
        assert_eq!(first.session_id, second.session_id);
        db.close().await;
        let db = crate::storage::db::connect_startup(dir.path().join("pm-runtime.sqlite").to_str().unwrap()).await.unwrap();
        let third = ensure_project_pm(&db, "/synthetic/three", "synthetic-model", "standard", 2).await.unwrap();
        assert_eq!(first.session_id, third.session_id);
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE kind='project_pm'").fetch_one(&db).await.unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn pm1g_real_startup_db_uses_explicit_thin_mode_and_reconciles_legacy_objective(){
        let dir=tempfile::tempdir().unwrap();
        let db_path=dir.path().join("pm1g.sqlite");
        let db=crate::storage::db::connect_startup(db_path.to_str().unwrap()).await.unwrap();
        let pm=ensure_project_pm(&db,dir.path().to_str().unwrap(),"model-a","standard",1).await.unwrap();
        for (key,priority) in [("legacy-done",20),("next",10)] {
            create_work_item(&db,&pm.session_id,dir.path().to_str().unwrap(),key,key,Some("Synthetic"),None,priority).await.unwrap();
        }
        let started=schedule_next(&db,&pm.session_id).await.unwrap();
        assert_eq!(started.len(),2);
        admit_workers(&db, &started).await;
        let worker=&started[0].worker_session_id;
        let modes:Vec<String>=sqlx::query_scalar("SELECT delivery_mode FROM sessions WHERE id IN (?,?) ORDER BY id")
            .bind(&pm.session_id).bind(worker).fetch_all(&db).await.unwrap();
        assert_eq!(modes,vec!["thin".to_string(),"thin".to_string()]);
        sqlx::query("UPDATE sessions SET delivery_mode='legacy' WHERE id=?").bind(worker).execute(&db).await.unwrap();
        let now=now_ms();
        let objective=crate::agent::objective::ObjectiveStore::new(db.clone())
            .create(crate::agent::objective::CreateObjective {
                id:"pm1g-terminal".into(),kind:crate::agent::objective::ObjectiveKind::Informational,
                session_id:Some(worker.clone()),root_turn_id:Some("pm1g-root".into()),domain:crate::agent::objective::RecoveryDomain::Chat,
                requested_acceptance:"informational_answer".into(),created_surface:"test".into(),
            }).await.unwrap();
        let evidence=crate::agent::objective::ObjectiveEvidence{id:"pm1g-evidence".into(),kind:crate::agent::objective::EvidenceKind::InformationalAnswer,scope:worker.clone(),digest:"sha256:pm1g".into(),evidence_ref:"db:test/pm1g".into(),observed_at:now,reached_acceptance:"informational_answer".into()};
        let completed=crate::agent::objective::CompletionArbiter::decide(&objective,&[evidence]).unwrap();
        crate::agent::objective::ObjectiveStore::new(db.clone()).apply_decision(objective.revision,completed).await.unwrap();
        let objective_status:String=sqlx::query_scalar("SELECT status FROM objectives WHERE id='pm1g-terminal'").fetch_one(&db).await.unwrap();
        assert_eq!(objective_status,"completed");
        let before_reconcile:String=sqlx::query_scalar("SELECT status FROM pm_work_items WHERE worker_session_id=?").bind(worker).fetch_one(&db).await.unwrap();
        assert_eq!(before_reconcile,"done","legacy objective completion must settle live");
        sqlx::query("UPDATE pm_work_items SET status='running' WHERE worker_session_id=?").bind(worker).execute(&db).await.unwrap();
        assert_eq!(reconcile_runtime(&db).await.unwrap(),1);
        let done:String=sqlx::query_scalar("SELECT status FROM pm_work_items WHERE worker_session_id=?").bind(worker).fetch_one(&db).await.unwrap();
        assert_eq!(done,"done");
        let wake:i64=sqlx::query_scalar("SELECT COUNT(*) FROM queued_dispatch_messages WHERE session_id=? AND content LIKE '%pm_worker_transition%'").bind(&pm.session_id).fetch_one(&db).await.unwrap();
        assert_eq!(wake,1);
        let next_running:i64=sqlx::query_scalar("SELECT COUNT(*) FROM pm_work_items WHERE pm_session_id=? AND status='running'").bind(&pm.session_id).fetch_one(&db).await.unwrap();
        assert_eq!(next_running,1);
    }

    #[tokio::test] async fn pm_runtime_schedules_recovers_and_deduplicates(){ let (dir,db)=real_db().await; let pm=ensure_project_pm(&db,"C:\\Work\\Product","model-a","standard",2).await.unwrap(); let same=ensure_project_pm(&db,"c:/work/product","model-a","standard",2).await.unwrap(); assert_eq!(pm.session_id,same.session_id); for(key,p)in[("one",30),("two",20),("three",10)]{create_work_item(&db,&pm.session_id,dir.path().to_str().unwrap(),key,key,Some("Synthetic requirement"),None,p).await.unwrap();} let started=schedule_next(&db,&pm.session_id).await.unwrap(); assert_eq!(started.len(),3); admit_workers(&db,&started).await; assert_eq!(snapshot(&db,&pm.session_id).await.unwrap().items.iter().filter(|i|i.status=="running").count(),3); worker_transition(&db,&started[0].worker_session_id,"done",Some("accepted")).await.unwrap(); let after=snapshot(&db,&pm.session_id).await.unwrap(); assert_eq!(after.items.iter().filter(|i|i.status=="running").count(),2); assert!(after.events.iter().any(|e|e.kind=="worker_wakeup")); worker_transition(&db,&started[1].worker_session_id,"failed",Some("synthetic failure")).await.unwrap(); assert!(snapshot(&db,&pm.session_id).await.unwrap().decisions.iter().any(|d|d.status=="pending")); let restored=ensure_project_pm(&db,"C:/WORK/PRODUCT","model-a","standard",2).await.unwrap(); assert_eq!(pm.session_id,restored.session_id); assert_eq!(snapshot(&db,&pm.session_id).await.unwrap().items.len(),3); }
    #[tokio::test] async fn pm_messages_and_workers_are_idempotent_and_permission_bounded(){ let (dir,db)=real_db().await; let pm=ensure_project_pm(&db,"/synthetic/project","model-a","safe",2).await.unwrap(); let item=create_work_item(&db,&pm.session_id,dir.path().to_str().unwrap(),"work-key","Work",Some("Full spec"),None,1).await.unwrap(); let worker=start_worker(&db,&pm.session_id,&item.id,"worker-key",Some("trusted")).await.unwrap(); let duplicate=start_worker(&db,&pm.session_id,&item.id,"worker-key",Some("trusted")).await.unwrap(); assert_eq!(worker.worker_session_id,duplicate.worker_session_id); assert_eq!(worker.permission_mode,"safe"); let first=message_worker(&db,&pm.session_id,&item.id,"message-key","continue").await.unwrap(); let second=message_worker(&db,&pm.session_id,&item.id,"message-key","continue").await.unwrap(); assert_eq!(first,second); let queued:i64=sqlx::query_scalar("SELECT COUNT(*) FROM queued_dispatch_messages WHERE session_id=?").bind(&worker.worker_session_id).fetch_one(&db).await.unwrap(); assert_eq!(queued,2); }
    #[tokio::test] async fn pm1b_runtime_visibility_status_and_restart_reconciliation(){
        let (dir,db)=real_db().await;
        let pm=ensure_project_pm(&db,"/synthetic/pm1b","model-a","standard",2).await.unwrap();
        let ordinary=stable_id("ordinary-session","pm1b"); let now=now_ms();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,kind,permission_mode) VALUES(?,'ordinary','/synthetic/pm1b','model-a',?,?,'project','standard')").bind(&ordinary).bind(now).bind(now).execute(&db).await.unwrap();
        let pm_tools=crate::tools::definitions_for_session(&db,&pm.session_id,false).await.unwrap();
        let ordinary_tools=crate::tools::definitions_for_session(&db,&ordinary,false).await.unwrap();
        assert_eq!(pm_tools.iter().filter(|tool| tool.function.name.starts_with("pm_") && tool.function.name != "pm_observe").count(), 6);
        assert!(pm_tools.iter().any(|tool| tool.function.name == "pm_observe"));
        assert_eq!(ordinary_tools.iter().filter(|tool|tool.function.name.starts_with("pm_")).count(),0);
        let item=create_work_item(&db,&pm.session_id,dir.path().to_str().unwrap(),"restart-item","Restart item",Some("Synthetic requirement"),None,1).await.unwrap();
        let worker=start_worker(&db,&pm.session_id,&item.id,"restart-worker",None).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES('assistant-pm1b',?,'assistant','synthetic completion summary',?)").bind(&worker.worker_session_id).bind(now+1).execute(&db).await.unwrap();
        crate::agent::thin_state::ensure(&db).await.unwrap();
        crate::agent::thin_state::save(&db,&worker.worker_session_id,&crate::agent::thin_state::ThinState::ended("synthetic completed","fixture")).await.unwrap();
        let settled: String=sqlx::query_scalar("SELECT status FROM pm_work_items WHERE id=?").bind(&item.id).fetch_one(&db).await.unwrap();
        assert_eq!(settled,"done","the product terminal-state write must settle the PM ledger without a manual transition call");
        assert_eq!(reconcile_runtime(&db).await.unwrap(),0,"startup reconciliation must be idempotent after the live terminal hook");
        let status=worker_status(&db,&pm.session_id,&item.id).await.unwrap();
        assert_eq!(status.session_state,"ended");
        assert_eq!(status.latest_assistant_summary.as_deref(),Some("synthetic completion summary"));
        assert_eq!(status.pending_approvals,0);
        assert_eq!(status.pull_request,None);
        assert_eq!(status.ci_summary,None);
        let queued:i64=sqlx::query_scalar("SELECT COUNT(*) FROM queued_dispatch_messages WHERE session_id=? AND status='queued'").bind(&pm.session_id).fetch_one(&db).await.unwrap();
        assert_eq!(queued,1,"terminal worker must wake its PM with one durable message");
    }
    #[tokio::test] async fn pm1c_thin_state_save_maps_terminal_outcomes_and_wakes_pm(){
        let (dir,db)=real_db().await;
        let pm=ensure_project_pm(&db,"/synthetic/pm1c","model-a","standard",3).await.unwrap();
        let cases=[
            ("completed",crate::agent::thin_state::ThinState::ended("synthetic completed","fixture"),"done",false),
            ("cancelled",crate::agent::thin_state::ThinState::ended("cancelled: synthetic stop","fixture"),"blocked",true),
            ("failed",crate::agent::thin_state::after_failure(crate::agent::thin_state::FAILURE_LIMIT,"synthetic_failure_signature"),"failed",true),
        ];
        for (key,state,expected_status,expects_decision) in cases {
            let item=create_work_item(&db,&pm.session_id,dir.path().to_str().unwrap(),key,key,Some("Synthetic requirement"),None,1).await.unwrap();
            let worker=start_worker(&db,&pm.session_id,&item.id,&format!("worker-{key}"),None).await.unwrap();
            crate::agent::thin_state::save(&db,&worker.worker_session_id,&state).await.unwrap();
            let ledger:String=sqlx::query_scalar("SELECT status FROM pm_work_items WHERE id=?").bind(&item.id).fetch_one(&db).await.unwrap();
            assert_eq!(ledger,expected_status,"{key} terminal state must preserve its real outcome");
            let decisions:i64=sqlx::query_scalar("SELECT COUNT(*) FROM pm_decisions WHERE work_item_id=? AND status='pending'").bind(&item.id).fetch_one(&db).await.unwrap();
            assert_eq!(decisions,i64::from(expects_decision),"{key} decision count");
            let wake:String=sqlx::query_scalar("SELECT content FROM queued_dispatch_messages WHERE session_id=? AND content LIKE '%pm_worker_transition%' AND content LIKE ? ORDER BY created_at DESC,id DESC LIMIT 1")
                .bind(&pm.session_id).bind(format!("%\"status\":\"{expected_status}\"%"))
                .fetch_one(&db).await.unwrap();
            let payload:serde_json::Value=serde_json::from_str(&wake).unwrap();
            assert_eq!(payload["status"],expected_status,"{key} PM wake payload status");
        }
    }
    #[tokio::test] async fn pm1c_reconcile_runtime_reuses_terminal_outcome_mapping(){
        let (dir,db)=real_db().await;
        let pm=ensure_project_pm(&db,"/synthetic/pm1c-reconcile","model-a","standard",1).await.unwrap();
        let item=create_work_item(&db,&pm.session_id,dir.path().to_str().unwrap(),"reconcile-failed","reconcile-failed",Some("Synthetic requirement"),None,1).await.unwrap();
        let worker=start_worker(&db,&pm.session_id,&item.id,"reconcile-worker",None).await.unwrap();
        crate::agent::thin_state::ensure(&db).await.unwrap();
        sqlx::query("INSERT INTO thin_session_state(session_id,state,reason,outcome_location,failure_signature,consecutive_failures,updated_at) VALUES(?,'ended','synthetic exhausted recovery','fixture','synthetic_failure_signature',3,?)")
            .bind(&worker.worker_session_id).bind(now_ms()).execute(&db).await.unwrap();
        assert_eq!(reconcile_runtime(&db).await.unwrap(),1);
        let ledger:String=sqlx::query_scalar("SELECT status FROM pm_work_items WHERE id=?").bind(&item.id).fetch_one(&db).await.unwrap();
        let decisions:i64=sqlx::query_scalar("SELECT COUNT(*) FROM pm_decisions WHERE work_item_id=? AND status='pending'").bind(&item.id).fetch_one(&db).await.unwrap();
        let wake:String=sqlx::query_scalar("SELECT content FROM queued_dispatch_messages WHERE session_id=? AND content LIKE '%\"status\":\"failed\"%' ORDER BY created_at DESC,id DESC LIMIT 1").bind(&pm.session_id).fetch_one(&db).await.unwrap();
        let payload:serde_json::Value=serde_json::from_str(&wake).unwrap();
        assert_eq!(ledger,"failed");
        assert_eq!(decisions,1);
        assert_eq!(payload["status"],"failed");
    }
    #[tokio::test] async fn pm1c_non_pm_terminal_save_remains_a_noop_for_the_pm_ledger(){
        let (_dir,db)=real_db().await;
        ensure_schema(&db).await.unwrap();
        crate::agent::thin_state::save(&db,"ordinary-session",&crate::agent::thin_state::after_failure(crate::agent::thin_state::FAILURE_LIMIT,"synthetic_failure_signature")).await.unwrap();
        let items:i64=sqlx::query_scalar("SELECT COUNT(*) FROM pm_work_items").fetch_one(&db).await.unwrap();
        let decisions:i64=sqlx::query_scalar("SELECT COUNT(*) FROM pm_decisions").fetch_one(&db).await.unwrap();
        let wakes:i64=sqlx::query_scalar("SELECT COUNT(*) FROM queued_dispatch_messages").fetch_one(&db).await.unwrap();
        assert_eq!((items,decisions,wakes),(0,0,0));
    }
    #[tokio::test]
    async fn dot032f_followups_survive_non_stop_transitions() {
        let (dir, db) = real_db().await;
        let path = dir.path().to_str().unwrap();
        let pm = ensure_project_pm(&db,path,"model","safe",2).await.unwrap().session_id;
        for status in ["done", "review", "failed", "blocked"] {
            let item = create_work_item(&db,&pm,path,status,status,Some("fixture"),None,1).await.unwrap();
            let worker = start_worker(&db,&pm,&item.id,status,None).await.unwrap();
            admit_workers(&db,std::slice::from_ref(&worker)).await;
            let follow = message_worker(&db,&pm,&item.id,status,"follow").await.unwrap();
            worker_transition(&db,&worker.worker_session_id,status,None).await.unwrap();
            let pending = crate::commands::queued_delivery::pending(&db,&worker.worker_session_id).await.unwrap();
            assert_eq!(pending.iter().map(|q| &q.id).collect::<Vec<_>>(),vec![&follow],"{status}");
        }
    }

    #[tokio::test]
    async fn dot048b_stop_and_completion_preserve_one_terminal_receipt() {
        use crate::commands::queued_delivery as queue;
        let (dir, db) = real_db().await;
        let path = dir.path().to_str().unwrap();
        let pm = ensure_project_pm(&db, path, "model", "safe", 2).await.unwrap().session_id;
        let item = create_work_item(&db, &pm, path, "job", "job", Some("fixture"), None, 1).await.unwrap();
        let worker = start_worker(&db, &pm, &item.id, "start", None).await.unwrap();
        admit_workers(&db, std::slice::from_ref(&worker)).await;
        let follow = message_worker(&db, &pm, &item.id, "follow", "follow").await.unwrap();
        let id = &worker.worker_session_id;
        let (done, stop) = tokio::join!(
            worker_transition(&db, id, "done", Some("accepted")),
            stop_worker(&db, id, "stopped"),
        );
        done.unwrap();
        stop.unwrap();
        let result = worker_status(&db, &pm, &item.id).await.unwrap().work_item;
        assert!(matches!((result.status.as_str(), result.acceptance_evidence.as_deref()),
            ("done", Some("accepted")) | ("blocked", Some("stopped"))));
        let rows = queue::pending(&db, &pm).await.unwrap();
        assert_eq!(rows.len(), 1);
        let event: serde_json::Value = serde_json::from_str(&rows[0].content).unwrap();
        assert_eq!(event["status"], result.status);
        assert_eq!(event["detail"], result.acceptance_evidence.unwrap());
        assert_eq!(snapshot(&db, &pm).await.unwrap().decisions.len(), usize::from(result.status == "blocked"));
        assert_eq!(queue::status_of(&db, id, &follow).await.unwrap().unwrap().status, "failed");
        assert!(queue::claim_next_background(&db, id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn dot032fq_full_pm_queue_recovers_each_result_once_after_restart() {
        use crate::commands::queued_delivery as queue;
        let (dir, db) = real_db().await;
        let path = dir.path().to_str().unwrap();
        let pm = ensure_project_pm(&db, path, "model", "safe", 2).await.unwrap().session_id;
        let outcomes = ["done", "review", "failed", "blocked", "done", "failed", "blocked"];
        let mut workers = Vec::new();
        for i in 0..outcomes.len() {
            let key = format!("job-{i}");
            create_work_item(&db, &pm, path, &key, &key, Some("fixture"), None, 1).await.unwrap();
            workers.extend(schedule_next(&db, &pm).await.unwrap());
        }
        admit_workers(&db, &workers).await;
        let ordinary = queue::enqueue(&db, &pm, "ordinary", "ordinary", None).await.unwrap();
        for (worker, outcome) in workers.iter().zip(outcomes) {
            worker_transition(&db, &worker.worker_session_id, outcome, Some("fixture")).await.unwrap();
            worker_transition(&db, &worker.worker_session_id, "done", None).await.unwrap();
        }
        assert_eq!(queue::pending(&db, &pm).await.unwrap().len(), 5);
        assert_eq!(snapshot(&db, &pm).await.unwrap().decisions.len(), 4);
        db.close().await;
        let file = dir.path().join("pm-runtime.sqlite");
        let db = crate::storage::db::connect_startup(file.to_str().unwrap()).await.unwrap();
        reconcile_runtime(&db).await.unwrap();
        let first = queue::claim_next_background(&db, &pm).await.unwrap().unwrap();
        assert_eq!(first.id, ordinary.id);
        queue::mark_delivered(&db, &pm, &first.id).await.unwrap();
        for (worker, outcome) in workers.iter().zip(outcomes) {
            let (a, b) = tokio::join!(retry_worker_wakeups(&db), retry_worker_wakeups(&db));
            a.unwrap();
            b.unwrap();
            assert!(queue::pending(&db, &pm).await.unwrap().len() <= 5);
            let row = queue::claim_next_background(&db, &pm).await.unwrap().unwrap();
            let payload: serde_json::Value = serde_json::from_str(&row.content).unwrap();
            assert_eq!(payload["workItemId"], worker.work_item_id);
            assert_eq!(payload["workerSessionId"], worker.worker_session_id);
            assert_eq!(payload["status"], outcome);
            assert_eq!(payload["detail"], "fixture");
            queue::mark_delivered(&db, &pm, &row.id).await.unwrap();
        }
        reconcile_runtime(&db).await.unwrap();
        assert!(queue::pending(&db, &pm).await.unwrap().is_empty());
        let state = snapshot(&db, &pm).await.unwrap();
        assert_eq!(state.events.iter().filter(|e| e.kind == "worker_wakeup").count(), outcomes.len());
        assert_eq!(state.decisions.len(), 4);
    }

    #[tokio::test]
    async fn dot032fq_stop_reaches_worker_even_when_pm_queue_is_full() {
        check_worker_stop(true, false).await;
    }

    #[tokio::test]
    async fn dot032fq_wakeup_write_failure_preserves_cancel_and_retries_atomically() {
        check_worker_stop(false, true).await;
    }

    #[tokio::test] async fn pm_stop_worker_sets_a_durable_stop_and_preserves_blocked_ledger_state(){
        check_worker_stop(false, false).await;
    }

    async fn check_worker_stop(full: bool, fail_event: bool) {
        let (dir,db)=real_db().await;
        let pm=ensure_project_pm(&db,"/synthetic/stop","model-a","standard",1).await.unwrap();
        let item=create_work_item(&db,&pm.session_id,dir.path().to_str().unwrap(),"stop-item","Stop item",Some("Synthetic requirement"),None,1).await.unwrap();
        let worker=start_worker(&db,&pm.session_id,&item.id,"stop-worker",None).await.unwrap();
        let other=create_work_item(&db,&pm.session_id,dir.path().to_str().unwrap(),"other","Other",Some("fixture"),None,1).await.unwrap();
        let sibling=start_worker(&db,&pm.session_id,&other.id,"other",None).await.unwrap();
        let sent=message_worker(&db,&pm.session_id,&item.id,"delivered","sent").await.unwrap();
        crate::commands::queued_delivery::mark_delivered(&db,&worker.worker_session_id,&sent).await.unwrap();
        let pending=message_worker(&db,&pm.session_id,&item.id,"pending","follow").await.unwrap();
        crate::agent::objective::ensure_schema(&db).await.unwrap();
        if full {
            for i in 0..5 {
                queue::enqueue(&db, &pm.session_id, "ordinary", &format!("ordinary:{i}"), None).await.unwrap();
            }
        }
        if fail_event {
            sqlx::query("CREATE TRIGGER reject_wakeup BEFORE INSERT ON pm_events WHEN NEW.kind='worker_wakeup'
                         BEGIN SELECT RAISE(ABORT, 'synthetic event fault'); END").execute(&db).await.unwrap();
        }
        let output=crate::tools::pm_runtime::execute("pm_stop_worker",serde_json::json!({"work_item_id":item.id,"reason":"synthetic operator stop"}),&crate::tools::ExecCtx{cwd:std::path::PathBuf::from("/synthetic/stop"),db:Some(db.clone()),session_id:Some(pm.session_id.clone()),root_turn_id:None,task_id:None,outer_receipt_id:None,mutation_permit:None,knowledge_library_ids:None,settings:None}).await.unwrap();
        if fail_event {
            assert!(output.is_error && output.content.contains("synthetic event fault"), "{}", output.content);
            assert!(queue::pending(&db, &pm.session_id).await.unwrap().is_empty());
            sqlx::query("DROP TRIGGER reject_wakeup").execute(&db).await.unwrap();
            reconcile_runtime(&db).await.unwrap();
            assert_eq!(queue::pending(&db, &pm.session_id).await.unwrap().len(), 1);
        } else {
            assert!(!output.is_error, "{}", output.content);
        }
        let ledger:String=sqlx::query_scalar("SELECT status FROM pm_work_items WHERE id=?").bind(&item.id).fetch_one(&db).await.unwrap();
        let stop:String=sqlx::query_scalar("SELECT status FROM chat_session_cancel_intents WHERE session_id=?").bind(&worker.worker_session_id).fetch_one(&db).await.unwrap();
        assert_eq!(ledger,"blocked"); assert_eq!(stop,"requested");
        use crate::commands::queued_delivery as queue;
        assert_eq!(queue::status_of(&db,&worker.worker_session_id,&sent).await.unwrap().unwrap().status,"delivered");
        assert_eq!(queue::status_of(&db,&worker.worker_session_id,&pending).await.unwrap().unwrap().status,"failed");
        assert_eq!(queue::pending(&db,&sibling.worker_session_id).await.unwrap().len(),1);
        assert!(schedule_next(&db,&pm.session_id).await.unwrap().is_empty());
        assert!(crate::commands::queued_delivery::claim_next_background(&db,&worker.worker_session_id).await.unwrap().is_none(),"stopped worker cannot claim its stale dispatch");
        assert!(snapshot(&db,&pm.session_id).await.unwrap().decisions.iter().any(|decision|decision.status=="pending"));
    }
}
