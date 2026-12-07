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
use std::sync::Arc;
use tauri::AppHandle;
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::agent::{AgentExecutionContext, AgentLoop};
use crate::ai_text::{run_one_shot_text, AiMessage};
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
    /// `TurnCapability::ReviewOnly`, so it may still read files and run project
    /// tests but may not modify anything.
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
        codefactory_agent_loop::run::TurnCapability::ReviewOnly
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
    settings: &Settings,
    app_handle: &AppHandle,
    pending_perms: &PendingPermissionMap,
    mutation_permit: Option<codefactory_agent_loop::tool::MutationPermit>,
) -> std::result::Result<SubagentResult, AppError> {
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

    // 1. Create the sub-session.
    let sub_session_id = Uuid::new_v4().to_string();
    let sub_title = format!("Subtask: {}", truncate(&brief.title, 60));
    let now = Utc::now().timestamp_millis();

    sqlx::query(
        "INSERT INTO sessions (id, title, cwd, endpoint_id, model_id, model_policy,
         created_at, updated_at, total_input_tokens, total_output_tokens, parent_session_id) \
         VALUES (?,?,?,?,?,?,?, ?,0,0,?)",
    )
    .bind(&sub_session_id)
    .bind(&sub_title)
    .bind(&brief.cwd)
    .bind(&endpoint_name)
    .bind(&model)
    .bind("auto")
    .bind(now)
    .bind(now)
    .bind(parent_session_id)
    .execute(pool)
    .await?;
    crate::storage::tasks::attach_attempt_sub_session(pool, attempt_id, &sub_session_id).await?;

    // 2. Persist the brief as the first user message of the sub-session.
    let brief_text = render_brief(&brief);
    let msg_id = Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO messages (id, session_id, role, content, created_at) VALUES (?,?,?,?,?)",
    )
    .bind(&msg_id)
    .bind(&sub_session_id)
    .bind("user")
    .bind(&brief_text)
    .bind(now)
    .execute(pool)
    .await?;

    // 3. Build the AgentLoop with the sub-session id and a one-message history.
    let history = vec![Message {
        seq: None,
        revision: 1,
        id: msg_id.clone(),
        session_id: sub_session_id.clone(),
        role: "user".into(),
        content: brief_text.clone(),
        endpoint_id: None,
        model_id: None,
        input_tokens: None,
        output_tokens: None,
        tool_calls: None,
        reasoning_content: None,
        completion_state: None,
        created_at: now,
    }];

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
        let result = std::panic::catch_unwind(|| render_brief(&brief));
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
            codefactory_agent_loop::run::TurnCapability::ReviewOnly,
            "a read-only brief must run review-only"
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

fn render_brief(brief: &SubagentBrief) -> String {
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
    let brief_file = format!("{}/_codefactory_brief.md", brief.cwd);
    if let Ok(content) = std::fs::read_to_string(&brief_file) {
        if content.len() > 100 {
            // Keep the byte budget without splitting a UTF-8 scalar.
            let capped = truncate(&content, 3000);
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
