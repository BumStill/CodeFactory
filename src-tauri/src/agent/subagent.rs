// SPDX-License-Identifier: Apache-2.0
//! Subagent runner.
//!
//! Each subagent runs the existing [`AgentLoop`] in **isolation**: a brand-new
//! session row is created so the subagent's messages do NOT pollute the parent
//! chat. After the loop returns we walk the sub-session's tool-call records to
//! produce a [`SubagentResult`] summary that the dashboard can show.
//!
//! Phase 2 keeps this deliberately minimal — Phase 3 will layer retries and
//! auto-verification on top. The brief is wired through as the first (and
//! only) user message; the agent then runs to completion just like a normal
//! chat would.

#![deny(clippy::string_slice)]

use chrono::Utc;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tauri::AppHandle;
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::agent::{AgentExecutionContext, AgentLoop};
use crate::ai_text::{run_one_shot_text, AiMessage};
use crate::commands::interjections::{self, Interjection, InterjectionQueue};
use crate::config::settings::{ApiStyle, Settings};
use crate::errors::{AppError, Result};
use crate::mcp::McpManager;
use crate::storage::tasks::TaskConnectorContext;
use crate::storage::Message;
use crate::PendingPermissionMap;
use codefactory_agent_loop::run::{RunOutcome, StopReason};

/// Brief handed to a subagent. The brief MUST be self-contained — the
/// subagent has no view of the parent's message history.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentBrief {
    pub task_id: String,
    pub title: String,
    pub description: String,
    pub cwd: String,
    /// Optional context summary from the parent (e.g. "Repo uses Tauri + React").
    /// Kept short on purpose — full history would defeat the isolation goal.
    pub parent_summary: Option<String>,
    /// Tool allow-list hint surfaced in the system prompt. Tool *enforcement*
    /// still happens through the global permission policy; this is just a nudge
    /// so the model knows what it's expected to use.
    pub allowed_tools: Vec<String>,
    /// Optional acceptance criteria the subagent should self-verify against.
    pub acceptance_criteria: Option<String>,
    /// β (2026-09-28): the caller explicitly marked this task read-only. It is
    /// the ONLY structured source of a read-only turn — the subagent runs with
    /// `TurnCapability::StrictReadOnly`, so it may still read files and run
    /// read-only checks but may not create, overwrite, or delete any file
    /// (including `docs/`).
    #[serde(default)]
    pub read_only: bool,
    /// Connector scope selected by the parent task. Persisted before execution
    /// and rendered into the brief so tool access is explicit.
    pub connector_context: Option<TaskConnectorContext>,
}

/// β (2026-09-28): the ONLY structured source of a read-only subagent turn.
///
/// `run_subagent` builds its own `AgentLoop` and never passes through the chat
/// turn admission, so this mapping is the only thing that turns
/// [`SubagentBrief::read_only`] into an enforced capability. `run_subagent` MUST
/// derive the capability through this function, otherwise a delegated read-only
/// task silently runs write-capable.
pub fn subagent_turn_capability(brief: &SubagentBrief) -> codefactory_agent_loop::run::TurnCapability {
    if brief.read_only {
        codefactory_agent_loop::run::TurnCapability::StrictReadOnly
    } else {
        codefactory_agent_loop::run::TurnCapability::Implement
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AcceptanceCheck {
    pub passed: bool,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentResult {
    pub summary: String,
    pub files_changed: Vec<String>,
    pub tool_calls_count: u32,
    pub completed: bool,
    /// Sub-session id for deep-linking from the dashboard.
    pub sub_session_id: String,
    /// Result of the self-verification step (if acceptance_criteria was provided).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acceptance_check: Option<AcceptanceCheck>,
    /// Exact terminal returned by the shared AgentLoop. Older persisted task
    /// results do not have this projection, so deserialization keeps it
    /// optional; every newly executed subagent must populate it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_outcome: Option<SubagentRunOutcome>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentRunOutcome {
    pub final_text: String,
    pub completion_evidence: codefactory_agent_core::CompletionEvidence,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub stop_reason: SubagentStopReason,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SubagentStopReason {
    Finished,
    Incomplete,
    FailedInternal,
    PlatformIncident,
    Blocked,
    Cancelled,
    IterationCeiling,
    BudgetExhausted,
}

impl From<StopReason> for SubagentStopReason {
    fn from(reason: StopReason) -> Self {
        match reason {
            StopReason::Finished => Self::Finished,
            StopReason::Incomplete => Self::Incomplete,
            StopReason::FailedInternal => Self::FailedInternal,
            StopReason::PlatformIncident => Self::PlatformIncident,
            StopReason::Blocked => Self::Blocked,
            StopReason::Cancelled => Self::Cancelled,
            StopReason::IterationCeiling => Self::IterationCeiling,
            StopReason::BudgetExhausted => Self::BudgetExhausted,
        }
    }
}

impl SubagentStopReason {
    pub(crate) fn failure_code(self) -> &'static str {
        match self {
            Self::Finished => "completion_evidence_incomplete",
            Self::Incomplete => "subagent_incomplete",
            Self::FailedInternal => "subagent_failed_internal",
            Self::PlatformIncident => "platform_incident",
            Self::Blocked => "subagent_blocked",
            Self::Cancelled => "subagent_cancelled",
            Self::IterationCeiling => "subagent_iteration_ceiling",
            Self::BudgetExhausted => "subagent_budget_exhausted",
        }
    }
}

impl From<&RunOutcome> for SubagentRunOutcome {
    fn from(outcome: &RunOutcome) -> Self {
        Self {
            final_text: outcome.final_text.clone(),
            completion_evidence: outcome.completion_evidence.clone(),
            input_tokens: outcome.input_tokens,
            output_tokens: outcome.output_tokens,
            stop_reason: outcome.stop_reason.into(),
        }
    }
}

impl SubagentResult {
    /// New results are authoritative only when both projections agree. The
    /// `None` branch retains compatibility with task results persisted before
    /// RunOutcome was carried through this boundary.
    pub(crate) fn is_verified_loop_finish(&self) -> bool {
        self.completed
            && self.run_outcome.as_ref().map_or(true, |outcome| {
                outcome.stop_reason == SubagentStopReason::Finished
                    && outcome.completion_evidence.completed
            })
    }

    pub(crate) fn recovery_failure_code(&self) -> &'static str {
        self.run_outcome
            .as_ref()
            .map(|outcome| outcome.stop_reason.failure_code())
            .unwrap_or("subagent_incomplete")
    }
}

impl Default for SubagentResult {
    fn default() -> Self {
        Self {
            summary: String::new(),
            files_changed: Vec::new(),
            tool_calls_count: 0,
            completed: false,
            sub_session_id: String::new(),
            acceptance_check: None,
            run_outcome: None,
        }
    }
}

fn run_outcome_is_completed(outcome: &RunOutcome) -> bool {
    outcome.stop_reason == StopReason::Finished && outcome.completion_evidence.completed
}

fn run_outcome_failure_code(outcome: &RunOutcome) -> &'static str {
    SubagentStopReason::from(outcome.stop_reason).failure_code()
}

fn resolved_subagent_model(settings: &Settings) -> Result<String> {
    settings.resolved_default_model().ok_or_else(|| {
        AppError::Other(format!(
            "No model configured for endpoint '{}'. Please choose a model in the picker.",
            settings.default_endpoint
        ))
    })
}

// A delegated worker can overlap the chat loop that created it. A captured
// interruption keeps that chat's place until its root is no longer resumable.
async fn parent_owns_steers(
    conn: &mut sqlx::SqliteConnection,
    session: &str,
) -> sqlx::Result<bool> {
    if crate::session_executor_run(session).is_some() || sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM chat_run_controls WHERE session_id=? AND settled_at IS NULL
                          AND status IN ('active','cancel_requested'))
             OR EXISTS (SELECT 1 FROM model_availability_waits WHERE session_id=?)",
    ).bind(session).bind(session).fetch_one(&mut *conn).await? {
        return Ok(true);
    }
    if !sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type='table' AND name='thin_restart_interruptions')",
    ).fetch_one(&mut *conn).await? {
        return Ok(false);
    }
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM thin_restart_interruptions i
         JOIN chat_turn_state t USING(session_id,root_turn_id)
         JOIN sessions s ON s.id=t.session_id AND s.delivery_mode='thin'
         JOIN objectives o ON o.id=t.objective_id AND o.session_id=t.session_id
         WHERE t.session_id=? AND t.completed_at IS NULL AND t.terminal_reason IS NULL
           AND t.terminal_revision IS NULL AND t.visible_final_message_id IS NULL
           AND o.status IN ('active','waiting_system')
           AND (o.root_turn_id=t.root_turn_id OR o.resume_cursor=t.root_turn_id)
           AND NOT EXISTS (SELECT 1 FROM chat_turn_state n WHERE n.session_id=t.session_id AND n.rowid>t.rowid))",
    ).bind(session).fetch_one(conn).await
}

struct ChildAdmission<'a> {
    permit: Option<&'a codefactory_agent_loop::tool::MutationPermit>,
    cancelled: &'a AtomicBool,
}

fn ensure_child_requested(cancelled: &AtomicBool) -> Result<()> {
    if cancelled.load(Ordering::SeqCst) {
        return Err(AppError::Other("subagent dispatch cancelled".into()));
    }
    Ok(())
}

// A retry gets only the corrections claimed by this task and objective.
// Store no second transcript in the ledger and never replay prior tool calls.
async fn previous_corrections(
    conn: &mut sqlx::SqliteConnection,
    parent: &str,
    attempt: &str,
) -> sqlx::Result<Vec<String>> {
    let ids = sqlx::query_scalar::<_, String>(
        "SELECT e.content FROM task_attempts current
         JOIN task_attempts prior ON prior.task_id=current.task_id
           AND prior.objective_id=current.objective_id AND prior.attempt_index<current.attempt_index
         JOIN sessions child ON child.id=prior.sub_session_id AND child.parent_session_id=?
         JOIN gate_events e ON e.session_id=child.id AND e.kind='task_steer'
         JOIN messages m ON m.id=e.message_id AND m.session_id=child.id AND m.role='user'
         WHERE current.id=? ORDER BY prior.attempt_index,e.rowid",
    )
    .bind(parent)
    .bind(attempt)
    .fetch_all(&mut *conn)
    .await?;
    let mut notes = Vec::with_capacity(ids.len());
    for id in ids {
        // The queue table is installed lazily. A missing receipt after a
        // known handoff must fail closed instead of dropping its instruction.
        let text: String = sqlx::query_scalar(
            "SELECT content FROM pending_steer_messages
             WHERE id=? AND session_id=? AND status='delivered'",
        )
        .bind(id)
        .bind(parent)
        .fetch_one(&mut *conn)
        .await?;
        notes.push(format!("- {text}"));
    }
    Ok(notes)
}

async fn persist_child_brief(
    pool: &SqlitePool,
    parent_session_id: &str,
    attempt_id: &str,
    mut brief: SubagentBrief,
    pending: &[Interjection],
    (endpoint_name, model): (&str, &str),
    ChildAdmission { permit, cancelled }: ChildAdmission<'_>,
) -> Result<(SubagentBrief, Message)> {
    ensure_child_requested(cancelled)?;
    // Don't hold SQLite's writer lock across filesystem or model I/O.
    let shared = read_shared_brief(&brief);
    let token = crate::storage::db::current_process_start_token();
    let sub_session_id = Uuid::new_v4().to_string();
    let sub_title = format!("Subtask: {}", truncate(&brief.title, 60));
    let now = Utc::now().timestamp_millis();

    let mut tx = crate::storage::db::begin_write(pool).await?;
    ensure_child_requested(cancelled)?;
    if let Some(permit) = permit {
        if !super::objective::ObjectiveStore::claim_is_current_in(&mut tx, permit)
            .await
            .map_err(|err| AppError::Other(err.to_string()))?
        {
            return Err(AppError::Other("subagent recovery claim expired".into()));
        }
    }
    sqlx::query(
        "INSERT INTO sessions (id, title, cwd, endpoint_id, model_id, model_policy,
         created_at, updated_at, total_input_tokens, total_output_tokens, parent_session_id) \
         VALUES (?,?,?,?,?,?,?, ?,0,0,?)",
    )
    .bind(&sub_session_id)
    .bind(&sub_title)
    .bind(&brief.cwd)
    .bind(endpoint_name)
    .bind(model)
    .bind("auto")
    .bind(now)
    .bind(now)
    .bind(parent_session_id)
    .execute(&mut *tx)
    .await?;
    // One live attempt owns exactly one child. A stale task or scheduler
    // must not consume a correction or overwrite another attempt's child.
    let attached = sqlx::query(
        "UPDATE task_attempts SET sub_session_id=?
         WHERE id=? AND task_id=? AND status='running' AND sub_session_id IS NULL
           AND EXISTS (SELECT 1 FROM task_runs t JOIN objectives o ON o.id=t.objective_id
               WHERE t.id=task_attempts.task_id AND t.session_id=? AND t.status='running'
                 AND t.owner_pid=? AND t.owner_start_token IS ?
                 AND t.attempt_count=task_attempts.attempt_index
                 AND o.id=task_attempts.objective_id AND o.task_id=t.id AND o.session_id=t.session_id
                 AND ((o.status='active' AND ?7 IS NULL) OR (o.status='waiting_system' AND o.id=?7)))",
    )
    .bind(&sub_session_id).bind(attempt_id).bind(&brief.task_id)
    .bind(parent_session_id).bind(i64::from(std::process::id())).bind(token)
    .bind(permit.map(|p| p.objective_id.as_str()))
    .execute(&mut *tx).await?;
    if attached.rows_affected() != 1 {
        return Err(AppError::Other(
            "subagent attempt no longer owns this task".into(),
        ));
    }

    let mut notes = previous_corrections(&mut tx, parent_session_id, attempt_id).await?;
    let mut newly_claimed = Vec::new();
    if !pending.is_empty() && !parent_owns_steers(&mut tx, parent_session_id).await? {
        for item in pending {
            if !interjections::claim_steer_tx(&mut tx, parent_session_id, item).await? {
                continue;
            }
            if super::dispatch::steer_capability_override(&item.message)
                .is_some_and(crate::agent::TurnCapability::is_read_only)
            {
                brief.read_only = true;
            }
            if !item.id.is_empty() {
                newly_claimed.push(&item.id);
            }
            notes.push(format!("- {}", item.message));
        }
    }
    if !notes.is_empty() {
        brief.parent_summary = Some(format!(
            "User redirections received before this task started:\n{}",
            notes.join("\n")
        ));
    }
    brief.read_only = sqlx::query_scalar(
        "UPDATE task_runs SET sub_session_id=?, read_only=(read_only OR ?)
         WHERE id=? RETURNING read_only",
    )
    .bind(&sub_session_id)
    .bind(brief.read_only)
    .bind(&brief.task_id)
    .fetch_one(&mut *tx)
    .await?;
    let brief_text = render_brief(&brief, shared.as_deref());
    let msg_id = Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO messages (id, session_id, role, content, created_at) VALUES (?,?,?,?,?)",
    )
    .bind(&msg_id)
    .bind(&sub_session_id)
    .bind("user")
    .bind(&brief_text)
    .bind(now)
    .execute(&mut *tx)
    .await?;

    for id in newly_claimed {
        sqlx::query(
            "INSERT INTO gate_events(id,session_id,kind,content,message_id,created_at)
             VALUES (?,?,'task_steer',?,?,?)",
        )
        .bind(format!("task-steer:{id}"))
        .bind(&sub_session_id)
        .bind(id)
        .bind(&msg_id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    }
    ensure_child_requested(cancelled)?;
    tx.commit().await?;
    let message = Message {
        seq: None,
        revision: 1,
        id: msg_id,
        session_id: sub_session_id,
        role: "user".into(),
        content: brief_text,
        endpoint_id: None,
        model_id: None,
        input_tokens: None,
        output_tokens: None,
        tool_calls: None,
        reasoning_content: None,
        completion_state: None,
        created_at: now,
    };
    Ok((brief, message))
}

/// Run a single subagent end-to-end.
///
/// 1. Creates a child session row (`parent_session_id` set so it stays out of
///    the main session list).
/// 2. Inserts a synthetic "user" message containing the brief.
/// 3. Runs [`AgentLoop::run`] against that fresh history.
/// 4. Walks the sub-session's tool-call records to derive the result summary.
pub async fn run_subagent(
    brief: SubagentBrief,
    attempt_id: &str,
    pool: &SqlitePool,
    parent_session_id: &str,
    queue: &InterjectionQueue,
    cancelled: &AtomicBool,
    settings: &Settings,
    app_handle: &AppHandle,
    pending_perms: &PendingPermissionMap,
    mutation_permit: Option<codefactory_agent_loop::tool::MutationPermit>,
) -> std::result::Result<SubagentResult, AppError> {
    ensure_child_requested(cancelled)?;
    let requested_model = resolved_subagent_model(settings)?;
    // Resolve before creating the child session so its stored model reflects
    // the route that will actually execute, including a cooled-down-primary
    // fallback selected at turn start.
    let (route_plan, _excluded_routes) =
        crate::commands::chat::resolve_route_plan(settings, &requested_model, "auto", false)
            .await?;
    let primary_route = route_plan
        .candidates()
        .first()
        .expect("route plan always has a primary")
        .clone();
    let model = primary_route.model_id.clone();
    // The failover plan carries only opaque credential references. The
    // process-wide broker resolves the active route lazily.
    let api_key = String::new();
    let base_url = primary_route.base_url.clone();
    let api_style = primary_route.api_style.clone();
    let endpoint_name = primary_route.endpoint_name.clone();

    ensure_child_requested(cancelled)?;
    let pending = if crate::session_executor_run(parent_session_id).is_some() {
        Vec::new()
    } else {
        interjections::pending_steers(pool, queue, parent_session_id).await?
    };
    let (brief, message) = persist_child_brief(
        pool,
        parent_session_id,
        attempt_id,
        brief,
        &pending,
        (&endpoint_name, &model),
        ChildAdmission {
            permit: mutation_permit.as_ref(),
            cancelled,
        },
    )
    .await?;
    let sub_session_id = message.session_id.clone();
    let history = vec![message];

    // We wrap settings in an RwLock to satisfy AgentLoop's signature without
    // sharing it with the caller's live config.
    let settings_lock = Arc::new(RwLock::new(settings.clone()));

    // Subagent uses a fresh, empty McpManager (MCP tools are available via the
    // parent process's shared manager but the subagent runs in isolation).
    let mcp_manager = Arc::new(McpManager::new());

    // Autonomous mode is the whole reason subagents exist — the user
    // approved the plan at the parent level and is no longer in this
    // turn. Without this, the subagent inherits the interactive
    // SYSTEM_PROMPT which tells the model to stop and ask for
    // confirmation (the v1.0 bug: tasks ended after ~30 seconds with
    // "Ready to proceed?").
    let mut agent = AgentLoop::new_with_mode(
        app_handle.clone(),
        pool.clone(),
        sub_session_id.clone(),
        endpoint_name,
        model.clone(),
        base_url.clone(),
        api_key.clone(),
        api_style.clone(),
        PathBuf::from(&brief.cwd),
        settings_lock,
        pending_perms.clone(),
        mcp_manager,
        Some(AgentExecutionContext {
            parent_session_id: Some(parent_session_id.to_string()),
            task_id: Some(brief.task_id.clone()),
            knowledge_library_ids: brief
                .connector_context
                .as_ref()
                .map(|ctx| ctx.knowledge_library_ids())
                .unwrap_or_default(),
            usage_surface: crate::agent::UsageSurface::Subagent,
            mutation_permit,
            force_context_compression: None,
        }),
        crate::agent::AgentMode::Autonomous,
    )
    // β (2026-09-28): the subagent's capability comes from the brief, through
    // the single mapping function — a delegated read-only task must not silently
    // run write-capable.
    .with_turn_capability(subagent_turn_capability(&brief))
    .with_failover_plan(route_plan);

    // A subtask stops on its terminal result or explicit cancellation, not an
    // arbitrary wall-clock deadline. Long builds and CI waits are legitimate
    // work; time alone must not turn them into unexplained interruptions.
    ensure_child_requested(cancelled)?;
    let run_outcome = agent.run(history).await?;
    let completed = run_outcome_is_completed(&run_outcome);

    // 5. Walk messages to produce a result summary.
    let result = summarize_run(pool, &sub_session_id).await?;

    // 6. Acceptance check (Phase 3): if criteria were provided, ask the model
    //    to self-verify. We do a lightweight, single-turn call using the same
    //    endpoint so we don't disturb the agent history.
    let acceptance_check = if completed {
        brief.acceptance_criteria.as_ref().map(|criteria| {
            (
                criteria,
                &result.summary,
                &base_url,
                &api_key,
                &model,
                &api_style,
            )
        })
    } else {
        None
    };
    let acceptance_check =
        if let Some((criteria, summary, base_url, api_key, model, api_style)) = acceptance_check {
            Some(run_acceptance_check(criteria, summary, base_url, api_key, model, api_style).await)
        } else {
            None
        };

    Ok(SubagentResult {
        summary: result.summary,
        files_changed: result.files_changed,
        tool_calls_count: result.tool_calls_count,
        completed,
        sub_session_id,
        acceptance_check,
        run_outcome: Some(SubagentRunOutcome::from(&run_outcome)),
    })
}

#[cfg(test)]
mod model_routing_tests {
    use super::*;
    use crate::config::settings::Endpoint;

    #[test]
    fn subagent_uses_active_model_for_the_default_endpoint() {
        let mut settings = Settings::default();
        settings.default_endpoint = "deepseek".into();
        settings.default_model = "gpt-5.5".into();
        settings.endpoints.insert(
            "deepseek".into(),
            Endpoint {
                base_url: "https://api.deepseek.com".into(),
                key_ref: Some("codefactory.endpoint.deepseek".into()),
                api_style: ApiStyle::Openai,
                custom_models: vec![],
                active_model: Some("deepseek-v4-pro".into()),
            },
        );

        assert_eq!(
            resolved_subagent_model(&settings).unwrap(),
            "deepseek-v4-pro"
        );
    }

    #[tokio::test]
    async fn acceptance_check_rejects_unsupported_chatgpt_transport() {
        let result = run_acceptance_check(
            "cargo test passes",
            "Implemented the requested change.",
            "not-a-valid-url",
            "",
            "gpt-5.5",
            &ApiStyle::Chatgpt,
        )
        .await;

        assert!(!result.passed);
        assert!(result.reason.contains("do not support ChatGPT endpoints"));
    }
}

#[cfg(test)]
mod outcome_integrity_tests {
    use super::*;

    static NOT_CANCELLED: AtomicBool = AtomicBool::new(false);
    const LIVE: ChildAdmission<'static> = ChildAdmission {
        permit: None,
        cancelled: &NOT_CANCELLED,
    };

    async fn task_attempt(db: &SqlitePool, id: &str) -> SubagentBrief {
        sqlx::query(
            "INSERT INTO task_runs(id,session_id,title,description,status,cwd,created_at)
                     VALUES (?,'parent','title','test','pending','/synthetic','1')",
        )
        .bind(id)
        .execute(db)
        .await
        .unwrap();
        let job = crate::agent::objective::ObjectiveStore::new(db.clone())
            .ensure_task_objective("parent", id, "verified")
            .await
            .unwrap();
        assert!(crate::agent::journal::claim_task(db, id).await.unwrap());
        crate::storage::tasks::start_task_objective_attempt(db, id, id, &job.id, 1)
            .await
            .unwrap();
        SubagentBrief {
            task_id: id.into(),
            title: "child".into(),
            description: "inspect".into(),
            cwd: "/synthetic".into(),
            parent_summary: None,
            allowed_tools: Vec::new(),
            acceptance_criteria: None,
            read_only: false,
            connector_context: None,
        }
    }

    #[tokio::test]
    async fn child_retry_inherits_only_its_own_corrections_in_delivery_order() {
        use crate::commands::interjections::{enqueue_durable_steer, pending_steers};
        use crate::storage::tasks;
        let db = crate::storage::db::connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at)
                     VALUES ('parent','test','/synthetic','model',1,1)",
        )
        .execute(&db)
        .await
        .unwrap();
        let task = task_attempt(&db, "owner").await;
        let objective = tasks::task_objective_id(&db, "owner")
            .await
            .unwrap()
            .unwrap();
        let queue = InterjectionQueue::default();
        let first = "先系统分析，不要修改代码";
        enqueue_durable_steer(&db, &queue, "parent", first, Some("first"))
            .await
            .unwrap();
        let items = pending_steers(&db, &queue, "parent").await.unwrap();
        let (_, previous) = persist_child_brief(
            &db,
            "parent",
            "owner",
            task.clone(),
            &items,
            ("ep", "m"),
            LIVE,
        )
        .await
        .unwrap();
        assert!(previous.content.contains(first));
        tasks::finish_task_attempt(
            &db,
            "owner",
            "failed",
            Some("subagent_error"),
            Some("HTTP 503"),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(pending_steers(&db, &queue, "parent")
            .await
            .unwrap()
            .is_empty());
        let rival = task_attempt(&db, "sibling").await;
        let (_, sibling) =
            persist_child_brief(&db, "parent", "sibling", rival, &[], ("ep", "m"), LIVE)
                .await
                .unwrap();
        assert!(!sibling.content.contains(first));

        let second = "再补充影响范围";
        enqueue_durable_steer(&db, &queue, "parent", second, Some("second"))
            .await
            .unwrap();
        for index in 2..=3 {
            let attempt = format!("retry-{index}");
            tasks::increment_attempt(&db, "owner").await.unwrap();
            tasks::start_task_objective_attempt(&db, &attempt, "owner", &objective, index)
                .await
                .unwrap();
            let fresh = pending_steers(&db, &InterjectionQueue::default(), "parent")
                .await
                .unwrap();
            let (restored, message) = persist_child_brief(
                &db,
                "parent",
                &attempt,
                task.clone(),
                &fresh,
                ("ep", "m"),
                LIVE,
            )
            .await
            .unwrap();
            assert!(restored.read_only);
            assert_eq!(
                message.content.matches(first).count(),
                1,
                "lost correction on attempt {index}"
            );
            assert_eq!(message.content.matches(second).count(), 1);
            assert!(message.content.find(first) < message.content.find(second));
            assert_eq!(message.content.matches("## Parent context").count(), 1);
            assert!(pending_steers(&db, &queue, "parent")
                .await
                .unwrap()
                .is_empty());
            tasks::finish_task_attempt(
                &db,
                &attempt,
                "failed",
                Some("subagent_error"),
                Some("HTTP 503"),
                None,
                None,
            )
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn child_cancelled_while_waiting_for_writer_keeps_correction_pending() {
        use crate::commands::interjections::{enqueue_durable_steer, pending_steers};
        let db = crate::storage::db::connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at)
                     VALUES ('parent','test','/synthetic','model',1,1)",
        )
        .execute(&db)
        .await
        .unwrap();
        let scheduler = crate::agent::scheduler::TaskScheduler::new(db.clone());
        let task = task_attempt(&db, "cancelled").await;
        let queue = InterjectionQueue::default();
        enqueue_durable_steer(&db, &queue, "parent", "leave pending", Some("one"))
            .await
            .unwrap();
        let items = pending_steers(&db, &queue, "parent").await.unwrap();
        let lock = crate::storage::db::begin_write(&db).await.unwrap();
        let mut launch = Box::pin(persist_child_brief(
            &scheduler.pool,
            "parent",
            "cancelled",
            task,
            &items,
            ("ep", "m"),
            ChildAdmission {
                permit: None,
                cancelled: &scheduler.cancel_flag,
            },
        ));
        tokio::select! {
            biased;
            outcome = &mut launch => panic!("dispatch completed while writer held: {}", outcome.is_ok()),
            _ = tokio::task::yield_now() => {}
        }
        scheduler.cancel();
        lock.rollback().await.unwrap();
        let rejected = launch.await.is_err();
        let state: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM sessions WHERE parent_session_id='parent'),
                    (SELECT count(*) FROM task_attempts WHERE sub_session_id IS NOT NULL),
                    (SELECT count(*) FROM pending_steer_messages WHERE status='pending')",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!((rejected, state), (true, (0, 0, 1)));
    }

    #[tokio::test]
    async fn failed_child_brief_rolls_back_steer_and_retry_claims_it_once() {
        use crate::commands::interjections::{enqueue_durable_steer, pending_steers};
        let db = crate::storage::db::connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode)
                     VALUES ('parent','test','/synthetic','model',1,1,'thin')",
        )
        .execute(&db)
        .await
        .unwrap();
        let queue = InterjectionQueue::default();
        let correction = "先系统分析，不要修改代码";
        assert!(
            enqueue_durable_steer(&db, &queue, "parent", correction, Some("client"))
                .await
                .unwrap()
        );
        let items = pending_steers(&db, &queue, "parent").await.unwrap();
        let task = task_attempt(&db, "first").await;
        sqlx::query(
            "CREATE TRIGGER reject_brief BEFORE INSERT ON messages
                     BEGIN SELECT RAISE(ABORT,'brief unavailable'); END",
        )
        .execute(&db)
        .await
        .unwrap();
        assert!(persist_child_brief(
            &db,
            "parent",
            "first",
            task.clone(),
            &items,
            ("ep", "m"),
            LIVE
        )
        .await
        .is_err());
        let state: (i64, i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM sessions WHERE parent_session_id='parent'),
                    (SELECT count(*) FROM task_attempts WHERE sub_session_id IS NOT NULL),
                    (SELECT count(*) FROM task_runs WHERE sub_session_id IS NOT NULL OR read_only<>0),
                    (SELECT count(*) FROM pending_steer_messages WHERE status='pending')",
        ).fetch_one(&db).await.unwrap();
        assert_eq!(state, (0, 0, 0, 1));
        sqlx::query("DROP TRIGGER reject_brief")
            .execute(&db)
            .await
            .unwrap();
        let fresh = pending_steers(&db, &InterjectionQueue::default(), "parent")
            .await
            .unwrap();
        let (applied, message) = persist_child_brief(
            &db,
            "parent",
            "first",
            task.clone(),
            &fresh,
            ("ep", "m"),
            LIVE,
        )
        .await
        .unwrap();
        assert!(applied.read_only && message.content.contains(correction));
        let stored: String = sqlx::query_scalar(
            "SELECT m.content FROM messages m JOIN task_runs t ON t.sub_session_id=m.session_id
             JOIN task_attempts a ON a.task_id=t.id AND a.sub_session_id=m.session_id
             WHERE a.id='first' AND t.read_only=1 AND m.role='user'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(stored, message.content);
        assert!(
            persist_child_brief(&db, "parent", "first", task, &items, ("ep", "m"), LIVE)
                .await
                .is_err()
        );
        let rival = task_attempt(&db, "rival").await;
        let (other, other_message) =
            persist_child_brief(&db, "parent", "rival", rival, &items, ("ep", "m"), LIVE)
                .await
                .unwrap();
        assert!(!other.read_only && !other_message.content.contains(correction));
        assert!(
            !enqueue_durable_steer(&db, &queue, "parent", correction, Some("client"))
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn child_leaves_live_and_interrupted_parent_steers_pending() {
        use crate::commands::interjections::{enqueue_durable_steer, pending_steers};
        let db = crate::storage::db::connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::raw_sql("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode)
                        VALUES ('parent','test','/synthetic','model',1,1,'thin');
                       INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('root','parent','user','parent',1);
                       INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at)
                        VALUES ('root','parent','running','running',1,1);
                       INSERT INTO chat_run_controls(run_instance_id,session_id,root_turn_id,status,created_process_instance,created_at,updated_at)
                        VALUES ('owner','parent','root','active','2147483647:unknown-process-start',1,1);")
            .execute(&db).await.unwrap();
        let store = crate::agent::objective::ObjectiveStore::new(db.clone());
        let job = store
            .ensure_chat_objective(
                "parent",
                "root",
                crate::agent::objective::ObjectiveKind::LocalMutation,
                "checked",
            )
            .await
            .unwrap();
        sqlx::query("UPDATE chat_turn_state SET objective_id=? WHERE root_turn_id='root'")
            .bind(&job.id)
            .execute(&db)
            .await
            .unwrap();
        let queue = InterjectionQueue::default();
        assert!(
            enqueue_durable_steer(&db, &queue, "parent", "parent-only", Some("one"))
                .await
                .unwrap()
        );
        for id in ["live", "interrupted"] {
            if id == "interrupted" {
                crate::agent::thin_restart::capture_restart_interruptions(&db)
                    .await
                    .unwrap();
                store
                    .reconcile_stale_chat_run_controls(
                        &crate::agent::objective::current_process_instance(),
                    )
                    .await
                    .unwrap();
            }
            let task = task_attempt(&db, id).await;
            let items = pending_steers(&db, &queue, "parent").await.unwrap();
            let (_, message) =
                persist_child_brief(&db, "parent", id, task, &items, ("ep", "m"), LIVE)
                    .await
                    .unwrap();
            assert!(!message.content.contains("parent-only"));
            assert_eq!(
                pending_steers(&db, &queue, "parent").await.unwrap().len(),
                1
            );
        }
    }

    #[test]
    fn m323_shared_project_brief_does_not_split_unicode() {
        let directory = std::env::temp_dir().join(format!("cf-m323-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("_codefactory_brief.md");
        let prefix = "a".repeat(2999);
        std::fs::write(&path, format!("{prefix}中文")).unwrap();
        let brief = SubagentBrief {
            task_id: "m323".into(),
            title: "Synthetic task".into(),
            description: "Read the shared brief".into(),
            cwd: directory.to_string_lossy().into_owned(),
            parent_summary: None,
            allowed_tools: Vec::new(),
            acceptance_criteria: None,
            read_only: true,
            connector_context: None,
        };
        let result =
            std::panic::catch_unwind(|| render_brief(&brief, read_shared_brief(&brief).as_deref()));
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(directory).unwrap();
        let prompt = result.unwrap();
        assert!(prompt.contains(&format!("## Shared Project Brief\n{prefix}\n\n")));
    }
    use codefactory_agent_core::CompletionEvidence;
    use codefactory_agent_loop::run::{RunOutcome, StopReason};

    /// β (2026-09-28): a delegated read-only task must ACTUALLY run review-only.
    ///
    /// `run_subagent` builds its own `AgentLoop` and never goes through the chat
    /// turn admission, so `brief.read_only` is only real if this mapping is wired
    /// into that builder chain. This asserts both halves: the mapping's verdict,
    /// and — because a passing mapping test would still prove nothing about
    /// production — that `run_subagent` calls the very same function.
    #[test]
    fn a_read_only_brief_runs_the_subagent_review_only() {
        let mut brief = SubagentBrief {
            task_id: "task-read-only".into(),
            title: "只读审查".into(),
            description: "只读审查当前分支，运行聚焦测试并返回证据".into(),
            cwd: "/tmp/proj".into(),
            parent_summary: None,
            allowed_tools: Vec::new(),
            acceptance_criteria: None,
            read_only: true,
            connector_context: None,
        };
        assert_eq!(
            subagent_turn_capability(&brief),
            codefactory_agent_loop::run::TurnCapability::StrictReadOnly,
            "a read-only brief must run strict read-only (blocking even docs/ planning writes)"
        );
        assert!(
            codefactory_agent_loop::policy::capability_denial(
                subagent_turn_capability(&brief),
                "write_file",
                "write_file docs/plans/untracked-draft.md",
                &codefactory_agent_core::ToolKind::Mutation,
                &serde_json::json!({ "path": "docs/plans/untracked-draft.md", "content": "# draft\n" }),
            )
            .is_some(),
            "delegated read-only subagent must deny creating docs/ planning drafts"
        );
        brief.read_only = false;
        assert_eq!(
            subagent_turn_capability(&brief),
            codefactory_agent_loop::run::TurnCapability::Implement,
            "an ordinary brief keeps today's capability"
        );

        // The needle is built at runtime on purpose: if it appeared verbatim in
        // this file, this very assertion would satisfy its own check.
        let needle = format!(
            "{}{}",
            ".with_turn_capability(", "subagent_turn_capability(&brief))"
        );
        let source = include_str!("subagent.rs");
        assert!(
            source.contains(needle.as_str()),
            "run_subagent must derive its capability through subagent_turn_capability"
        );
    }

    fn outcome(stop_reason: StopReason, evidence_completed: bool) -> RunOutcome {
        RunOutcome {
            final_text: "terminal summary".into(),
            final_message_id: None,
            completion_evidence: CompletionEvidence {
                completed: evidence_completed,
                ..CompletionEvidence::default()
            },
            input_tokens: 0,
            output_tokens: 0,
            stop_reason,
        }
    }

    #[test]
    fn only_finished_run_with_sufficient_loop_evidence_is_completed() {
        assert!(run_outcome_is_completed(&outcome(
            StopReason::Finished,
            true
        )));
        assert!(!run_outcome_is_completed(&outcome(
            StopReason::Finished,
            false
        )));
        assert!(!run_outcome_is_completed(&outcome(
            StopReason::PlatformIncident,
            true
        )));
    }

    #[test]
    fn platform_and_permission_channel_incidents_keep_a_specific_system_failure_code() {
        assert_eq!(
            run_outcome_failure_code(&outcome(StopReason::PlatformIncident, false)),
            "platform_incident"
        );
        assert_eq!(
            run_outcome_failure_code(&outcome(StopReason::FailedInternal, false)),
            "subagent_failed_internal"
        );
    }
}

struct RunSummary {
    summary: String,
    files_changed: Vec<String>,
    tool_calls_count: u32,
}

/// Produce a result summary by reading back the sub-session's persisted messages.
/// Uses the final assistant message as the summary text (capped) and pulls
/// `path` arguments out of write/edit tool calls to compute `files_changed`.
async fn summarize_run(pool: &SqlitePool, sub_session_id: &str) -> Result<RunSummary> {
    let messages = sqlx::query_as::<_, Message>(
        "SELECT * FROM messages WHERE session_id = ? ORDER BY created_at ASC, rowid ASC",
    )
    .bind(sub_session_id)
    .fetch_all(pool)
    .await?;

    let mut files_changed: HashSet<String> = HashSet::new();
    let mut tool_calls_count: u32 = 0;
    let mut last_assistant_text: Option<String> = None;

    for m in &messages {
        if m.role == "assistant" {
            if !m.content.trim().is_empty() {
                last_assistant_text = Some(m.content.clone());
            }
            if let Some(raw) = &m.tool_calls {
                if let Ok(tcs) = serde_json::from_str::<serde_json::Value>(raw) {
                    if let Some(arr) = tcs.as_array() {
                        for tc in arr {
                            tool_calls_count += 1;
                            let name = tc
                                .get("function")
                                .and_then(|f| f.get("name"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            if matches!(name, "write_file" | "edit_file") {
                                if let Some(args_str) = tc
                                    .get("function")
                                    .and_then(|f| f.get("arguments"))
                                    .and_then(|v| v.as_str())
                                {
                                    if let Ok(args) =
                                        serde_json::from_str::<serde_json::Value>(args_str)
                                    {
                                        if let Some(p) = args
                                            .get("path")
                                            .or_else(|| args.get("file_path"))
                                            .and_then(|v| v.as_str())
                                        {
                                            files_changed.insert(p.to_string());
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let summary = last_assistant_text
        .map(|s| truncate(&s, 1500).to_string())
        .unwrap_or_else(|| "(no summary produced)".to_string());

    Ok(RunSummary {
        summary,
        files_changed: files_changed.into_iter().collect(),
        tool_calls_count,
    })
}

fn read_shared_brief(brief: &SubagentBrief) -> Option<String> {
    std::fs::read_to_string(format!("{}/_codefactory_brief.md", brief.cwd)).ok()
}

fn render_brief(brief: &SubagentBrief, shared: Option<&str>) -> String {
    let mut out = String::new();
    out.push_str("You are a focused subagent inside CodeFactory. ");
    out.push_str(
        "Complete the task below independently and report back with a concise summary.\n\n",
    );

    out.push_str(&format!("# Task: {}\n", brief.title));
    out.push_str(&format!("\n{}\n", brief.description));

    out.push_str(&format!("\n## Working directory\n`{}`\n", brief.cwd));

    if !brief.allowed_tools.is_empty() {
        out.push_str("\n## Suggested tools\n");
        for t in &brief.allowed_tools {
            out.push_str(&format!("- `{}`\n", t));
        }
    }

    if let Some(criteria) = &brief.acceptance_criteria {
        out.push_str("\n## Acceptance criteria\n");
        out.push_str(criteria);
        out.push('\n');
    }

    if let Some(context) = &brief.connector_context {
        let rendered = context.render_markdown();
        if !rendered.is_empty() {
            out.push('\n');
            out.push_str(&rendered);
        }
    }

    if let Some(ctx) = &brief.parent_summary {
        out.push_str("\n## Parent context\n");
        out.push_str(ctx);
        out.push('\n');
    }

    // Include shared context from the brief file if it exists
    if let Some(content) = shared {
        if content.len() > 100 {
            // Keep the byte budget without splitting a UTF-8 scalar.
            let capped = truncate(content, 3000);
            out.push_str("\n## Shared Project Brief\n");
            out.push_str(capped);
            out.push_str(
                "\n\n_Other parallel tasks are listed above \u{2014} coordinate to avoid conflicts._\n",
            );
        }
    }

    out.push_str(
        "\n## Reporting\n\
         When done, end with a short final message that summarizes what you did, \
         which files you touched (if any), and any follow-ups for the parent.\n",
    );
    out
}

fn truncate(s: &str, max: usize) -> &str {
    s.get(..s.floor_char_boundary(max)).unwrap_or_default()
}

/// Ask the model to self-check the acceptance criteria.
///
/// Sends a single non-streaming chat completion. Returns `AcceptanceCheck`
/// parsed from the model's JSON response. On any error, returns
/// `passed: false` with the error as the reason so retries are triggered.
pub(crate) async fn run_acceptance_check(
    criteria: &str,
    work_summary: &str,
    base_url: &str,
    api_key: &str,
    model_id: &str,
    api_style: &ApiStyle,
) -> AcceptanceCheck {
    if matches!(api_style, ApiStyle::Chatgpt) {
        return AcceptanceCheck {
            passed: false,
            reason: "Acceptance checks do not support ChatGPT endpoints yet. Choose an OpenAI-compatible or Anthropic endpoint."
                .into(),
        };
    }
    let prompt = format!(
        "Review the work done. Do the following acceptance criteria pass?\n\n\
         {criteria}\n\n\
         Work summary:\n{work_summary}\n\n\
         Reply with JSON only (no markdown): {{ \"passed\": bool, \"reason\": string }}"
    );

    let text = match run_one_shot_text(
        base_url,
        api_key,
        model_id,
        api_style,
        vec![AiMessage {
            role: "user".into(),
            content: prompt,
        }],
        256,
        0.0,
    )
    .await
    {
        Ok(text) => text,
        Err(error) => {
            return AcceptanceCheck {
                passed: false,
                reason: format!("HTTP error during acceptance check: {error}"),
            };
        }
    };

    // Strip potential markdown fences.
    let clean = text
        .trim()
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();

    match serde_json::from_str::<serde_json::Value>(clean) {
        Ok(v) => {
            let passed = v.get("passed").and_then(|p| p.as_bool()).unwrap_or(false);
            let reason = v
                .get("reason")
                .and_then(|r| r.as_str())
                .unwrap_or("(no reason)")
                .to_string();
            AcceptanceCheck { passed, reason }
        }
        Err(_) => AcceptanceCheck {
            passed: false,
            reason: format!(
                "Could not parse acceptance-check JSON: {}",
                truncate(clean, 200)
            ),
        },
    }
}
