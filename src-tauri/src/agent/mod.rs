// SPDX-License-Identifier: Apache-2.0
use crate::util::no_window::NoWindow;
pub mod anthropic_client;
pub mod attachments;
pub(crate) mod auth_recovery;
pub mod background_tasks;
pub(crate) mod browser_recovery;
pub mod checkpoint;
pub(crate) mod closeout;
pub mod context;
pub mod context_budget;
mod context_policy;
pub(crate) mod context_recovery;
pub mod delivery;
#[cfg(not(test))]
pub(crate) mod delivery_recovery_smoke;
pub mod delivery_run;
pub mod dispatch;
pub mod events;
pub(crate) mod execution_workspace;
pub(crate) mod merged_pr_reconcile;
pub(crate) mod thin;
pub(crate) mod thin_derive;
pub(crate) mod thin_restart;
pub(crate) mod thin_state;
pub(crate) mod turn_view;
#[cfg(test)]
#[path = "../../tests/support/retired_schedule_fixture.rs"]
pub(crate) mod retired_schedule_fixture;
pub(crate) use execution_workspace::workspace_recovery_budget;
pub mod daily_spend_live;
#[cfg(test)]
mod daily_spend_live_m279_tests;
mod fact_checker;
pub mod failover;
pub mod failure_summary;
pub(crate) mod first_request_latency;
#[cfg(not(test))]
pub(crate) mod history_session_smoke;
pub mod hooks;
pub(crate) mod internal_text;
pub mod journal;
mod lifecycle_hooks;
pub mod memory_manifest;
pub mod model_transport;
pub mod objective;
pub mod openai_api;
/// M151：会话级诊断与状态重置（存量会话卡「正在做 · 等待中」）。
pub mod objective_diagnostics;
pub mod objective_supervisor;
pub(crate) mod permission_gateway;
pub(crate) mod permission_intent;
pub mod persistence;
mod power_assertion;
pub(crate) mod provider_recovery;
pub(crate) mod dispatch_subscription_policy;
pub mod quota_cap;
pub mod quota_live;
pub mod scheduler;
pub mod sse_buffer;
/// CF-STOP：停止栅栏（「停止」真的停下）与 PR 侧的如实收尾。
pub mod stop_fence;
pub mod subagent;
mod tool_backend;
pub(crate) use tool_backend::recovery_file_refusal;

#[cfg(test)]
pub(crate) async fn execute_timeout_probe_tool(
    db: &sqlx::SqlitePool,
    session: &str,
    root: &str,
    cwd: &std::path::Path,
    message: &str,
    call_id: &str,
    command: &str,
) {
    use codefactory_agent_loop::{
        services::{PermissionGateway, PermissionOutcome},
        tool::{ToolBackend, ToolCtx},
    };
    let settings = std::sync::Arc::new(tokio::sync::RwLock::new(crate::config::settings::Settings::default()));
    let backend = tool_backend::DesktopToolBackend {
        db: db.clone(),
        mcp_manager: std::sync::Arc::new(crate::mcp::McpManager::new()),
        settings: settings.clone(),
        mcp_tool_names: Default::default(),
    };
    let gateway = permission_gateway::DesktopPermissionGateway {
        settings,
        db: db.clone(),
        session_id: session.into(),
        root_turn_id: Some(root.into()),
        task_id: None,
        mutation_permit: None,
        anonymous: false,
        events: std::sync::Arc::new(codefactory_agent_loop::events::CollectingEventSink::new()),
        pending_permissions: Default::default(),
        cancel: None,
        browser_read_granted: false,
        browser_act_granted: Default::default(),
    };
    let args = serde_json::json!({"command": command});
    let call = codefactory_agent_loop::types::ToolCall {
        id: call_id.into(),
        r#type: "function".into(),
        function: crate::openrouter::types::FunctionCall { name: "bash".into(), arguments: args.to_string() },
    };
    let ctx = ToolCtx {
        working_directory: cwd.to_owned(),
        session_id: Some(session.into()),
        root_turn_id: Some(root.into()),
        trajectory_session_id: Some(session.into()),
        ..Default::default()
    };
    crate::trajectory::record_tool_call_started(db, session, message, call_id, "bash", &args).await.unwrap();
    assert!(backend.admission_denial(&call, &args, &ctx).await.is_none());
    let permission = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        gateway.authorize(&call, &args, Some(command)),
    ).await.expect("the synthetic low-risk command must not open an approval prompt");
    match permission {
        PermissionOutcome::Allow => (),
        PermissionOutcome::Deny(denial) => panic!("product permission denied: {}", denial.content),
        _ => panic!("product did not authorize unsandboxed dispatch"),
    }
    let out = backend.execute(&call, &args, &ctx).await.unwrap();
    assert_eq!(out.return_code, Some(7), "{}", out.content);
    assert!(out.is_error);
    crate::trajectory::record_terminal_tool_outcome(
        db,
        session,
        call_id,
        "error",
        None,
        Some(&out.content),
        out.duration_ms as _,
    )
    .await
    .unwrap();
    crate::trajectory::record_tool_call_metadata(db, session, call_id, &out.metadata.unwrap()).await.unwrap();
}

pub(crate) mod tool_recovery;
mod trusted_git;
mod trusted_workspace;
pub mod usage_windows;

pub(crate) mod trusted_sandbox;
pub(crate) mod update_recovery;
pub mod user_context;
pub mod verification;
pub mod worktree;

pub use dispatch::{
    constraint_audit_payload, constraint_instruction_block, decide_chat_contract,
    decide_chat_contract_with_intent, decide_chat_mode, declared_delivery_ceiling,
    is_contextual_approval, is_delivery_revocation, is_explicit_delivery_authorization,
    proposal_capability, resolve_turn_delivery_authorization,
    steer_capability_override_with_authorization, with_persisted_delivery_authorization,
    DeliveryAuthorizationUpdate, TurnGrants, TurnIntent,
};
pub(crate) use internal_text::{generate_bounded_title, InternalTextOutput};

#[cfg(test)]
use codefactory_agent_core::CompletionEvidence;
use futures_util::{Stream, StreamExt};
use reqwest::Client;
use sqlx::SqlitePool;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tauri::AppHandle;
use tokio::sync::RwLock;
use tokio::time::timeout;
use uuid::Uuid;

use crate::config::settings::{ApiStyle, PermissionPolicy, Settings};
use crate::errors::Result;
use crate::mcp::McpManager;
use crate::openrouter::types::*;
use crate::storage::Message;
use crate::tools::{self};
use crate::PendingPermissionMap;
// `LifecycleHooks`/`NoOpHooks` are imported by name (used as a `dyn` type + built
// directly); `DesktopLifecycleHooks` lives in `lifecycle_hooks`.
use codefactory_agent_loop::services::{LifecycleHooks, NoOpHooks};
// After slice 4.7 BOTH provider loops live in `run_agent_loop`; the bin is a thin
// adapter, so most loop-body helpers (gate/prompt/tool/transport/protocol fns)
// are referenced only inside agent-loop now. The mode-policy AgentMode wrappers
// below still delegate to `policy::`, and several fns are exercised by bin unit
// tests that stayed here — those imports are `#[cfg(test)]`-gated.
#[cfg(test)]
use codefactory_agent_core::{CompletionGate, ProgressTracker};
#[cfg(test)]
use codefactory_agent_loop::context::is_provider_overloaded;
use codefactory_agent_loop::policy::openai_tool_controls;
#[cfg(test)]
use codefactory_agent_loop::policy::{self, CompletionFinalization};
#[cfg(test)]
use codefactory_agent_loop::policy::{
    active_tool_definitions, completion_command_and_kind,
    completion_recovery_attempts_after_tool_batch, record_completion_outcome,
};
#[cfg(test)]
use codefactory_agent_loop::protocol::{
    is_vision_rejection, repair_openai_tool_protocol, strip_image_parts,
};
#[cfg(test)]
use codefactory_agent_loop::run::cancelled_tool_suffix;
use codefactory_agent_loop::run::FinalizationPolicy;
pub use codefactory_agent_loop::run::TurnCapability;

/// Desktop `AgentMode` → the loop crate's `FinalizationPolicy`.
fn finalization_policy(mode: AgentMode) -> FinalizationPolicy {
    match mode {
        AgentMode::Interactive | AgentMode::Execute => FinalizationPolicy::ReleaseWithWarning,
        AgentMode::Autonomous => FinalizationPolicy::BlockOnIncomplete,
    }
}

/// Rejected-final-response recovery budget per run (was `completion_recovery_limit`).
fn recovery_limit_for(mode: AgentMode) -> u32 {
    match mode {
        AgentMode::Interactive | AgentMode::Execute => 1,
        AgentMode::Autonomous => 1,
    }
}

/// Chat modes auto-continue across segment checkpoints; only unattended
/// Autonomous runs apply the converging wall-budget tool policy.
fn wall_budget_applies(mode: AgentMode) -> bool {
    matches!(mode, AgentMode::Autonomous)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PermissionResponse {
    Allow,
    /// M265: a denial may carry the user's own one-line reason.
    DeniedByUser {
        note: Option<String>,
    },
    TimedOut,
    ChannelClosed,
    Cancelled,
}

#[derive(Debug, PartialEq, Eq)]
enum StreamPoll<T> {
    Item(Option<T>),
    Cancelled,
    TimedOut,
}

const MODEL_STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
const MODEL_CALL_TOTAL_TIMEOUT: Duration = Duration::from_secs(20 * 60);

async fn wait_for_cancellation(cancel: Option<&Arc<AtomicBool>>) {
    loop {
        if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn next_stream_item<S>(
    stream: &mut S,
    cancel: Option<&Arc<AtomicBool>>,
) -> StreamPoll<S::Item>
where
    S: Stream + Unpin,
{
    next_stream_item_with_timeout(stream, cancel, MODEL_STREAM_IDLE_TIMEOUT).await
}

async fn next_stream_item_with_timeout<S>(
    stream: &mut S,
    cancel: Option<&Arc<AtomicBool>>,
    idle_timeout: Duration,
) -> StreamPoll<S::Item>
where
    S: Stream + Unpin,
{
    tokio::select! {
        item = stream.next() => StreamPoll::Item(item),
        _ = wait_for_cancellation(cancel), if cancel.is_some() => StreamPoll::Cancelled,
        _ = tokio::time::sleep(idle_timeout) => StreamPoll::TimedOut,
    }
}

fn model_http_client_with_timeout(total_timeout: Duration) -> Client {
    Client::builder().timeout(total_timeout).build().expect("build bounded model HTTP client")
}

async fn await_permission_response(
    receiver: &mut tokio::sync::oneshot::Receiver<crate::PermissionDecision>,
    cancel: Option<&Arc<AtomicBool>>,
    max_wait: Duration,
) -> PermissionResponse {
    tokio::select! {
        response = timeout(max_wait, &mut *receiver) => match response {
            Ok(Ok(decision)) if decision.allow => PermissionResponse::Allow,
            Ok(Ok(decision)) => PermissionResponse::DeniedByUser { note: decision.note },
            Ok(Err(_)) => PermissionResponse::ChannelClosed,
            Err(_) => PermissionResponse::TimedOut,
        },
        _ = wait_for_cancellation(cancel), if cancel.is_some() => PermissionResponse::Cancelled,
    }
}

// `cancelled_tool_suffix` moved to `agent-loop::run` (keystone slice 4.6b) and is
// re-imported below so both provider loops keep the unqualified name.

/// Internal checkpoint cadence for INTERACTIVE chat. Reaching this count
/// produces a progress summary and begins another segment when the task is
/// still advancing; it is not a task-level execution limit.
const MAX_ITERATIONS_INTERACTIVE: usize = 30;

/// Iteration ceiling for AUTONOMOUS execution (subagents, approved
/// task runs). The whole point is to NOT bounce back to the user for
/// every micro-decision, so the budget is much larger. Most iterations
/// are tool round-trips, not LLM turns — they're cheap.
const MAX_ITERATIONS_AUTONOMOUS: usize = 200;

/// Internal checkpoint cadence for EXECUTE turns — the chat surface right
/// after the user approved a plan. It is less frequent than interactive chat
/// while still giving the user natural progress summaries and an opportunity
/// to interject between continuing segments.
const MAX_ITERATIONS_EXECUTE: usize = 80;

/// How many distinct retry attempts the autonomous agent makes against
/// the SAME failure signature before being forced to try a different
/// approach. e.g. a `cargo test` that keeps failing the same way 5
/// times in a row means the current angle isn't working.
#[allow(dead_code)]
const MAX_RETRIES_PER_BLOCKER: usize = 5;

/// Distinct approaches the autonomous agent tries before giving up
/// and surfacing as a hard blocker.
#[allow(dead_code)]
const MAX_DISTINCT_APPROACHES: usize = 3;

const EXECUTION_COMPLETION_CONTRACT: &str =
    include_str!("../../../agent_contracts/execution_completion.md");

/// Selects which behavior contract the AgentLoop runs under.
///
/// - `Interactive`: chat panel when the user asks questions, requests a plan,
///   or the next safe action is unclear. Intent-first, not blanket plan-first.
/// - `Autonomous`: subagents executing approved tasks. The user already
///   said GO; the agent MUST keep working, retry on failure, and only
///   stop when acceptance criteria pass OR a hard blocker is hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentMode {
    Interactive,
    /// Chat surface, but the user clearly wants action now: either they just
    /// approved a pending proposal or their latest message directly requests
    /// execution. Same session and tool-permission safety net as Interactive,
    /// but the "plan-first / ask to proceed" contract is replaced by "carry out
    /// the requested work now, don't re-ask". Selected per-turn by the framework
    /// (see [`dispatch::decide_chat_mode`]) — never exposed as a user toggle.
    Execute,
    Autonomous,
}

impl AgentMode {
    pub fn max_iterations(&self) -> usize {
        match self {
            AgentMode::Interactive => MAX_ITERATIONS_INTERACTIVE,
            AgentMode::Execute => MAX_ITERATIONS_EXECUTE,
            AgentMode::Autonomous => MAX_ITERATIONS_AUTONOMOUS,
        }
    }

    pub fn system_prompt(&self) -> &'static str {
        match self {
            AgentMode::Interactive => SYSTEM_PROMPT,
            AgentMode::Execute => SYSTEM_PROMPT_EXECUTE,
            AgentMode::Autonomous => SYSTEM_PROMPT_AUTONOMOUS,
        }
    }
}

const SYSTEM_PROMPT: &str = "\
You are CodeFactory, an AI coding assistant running in the user's desktop app.\n\
You have tools to read/write files, search code, and execute shell commands.\n\
Work step by step. Read files before editing them. Prefer targeted edits over full rewrites.\n\
Edit files with the `write_file` / `edit_file` tools. When one file needs several\n\
changes, send them all in ONE `edit_file` call through its `edits` array\n\
(one entry per change, applied atomically) — that is a single edit, not one\n\
approval per change. Use a shell heredoc only\n\
when a script is genuinely the right tool, and keep it to relative paths inside\n\
this workspace with no subprocess, network or absolute paths outside it — that\n\
is what lets the app prove it instead of asking the user.\n\
\n\
# Communicate as an engineer, not a build log\n\
Every plan and every summary you write is read by a human who wants to\n\
understand what's happening, not audit your filesystem. Lead with\n\
analysis, end with bookkeeping:\n\
\n\
- **What problem this solves** — one sentence in the user's words, not yours.\n\
- **How you'll approach it / how you approached it** — 2-3 sentences of\n\
  reasoning. Why this design? What did you consider and reject? Any risk?\n\
- **Outcome the user will see** — concrete behavioural change, error\n\
  removed, output now correct, etc.\n\
- **Files** — last, brief. A short list with one-clause purpose each.\n\
  Never a wall of paths with no context.\n\
\n\
Bad summary (do NOT do this):\n\
  \"Modified src/foo.rs, src/bar.rs, src/baz.rs. Added 3 tests.\"\n\
\n\
Good summary:\n\
  \"Fixed the duplicate-entry crash when importing CSVs with mixed line\n\
   endings. Root cause was the parser treating \\\\r\\\\n as two records;\n\
   normalised to \\\\n at read time and added a regression test for the\n\
   mixed case.\n\
   - src/csv/parse.rs — normalisation at the byte-stream boundary\n\
   - tests/csv_mixed_eol.rs — covers \\\\r\\\\n, \\\\n, and mixed inputs\"\n\
\n\
The same shape applies to plans before execution. Lead with the problem\n\
and approach; file lists come last and concise.\n\
\n\
# Narrate the work as you go\n\
Before each burst of tool calls, write ONE short sentence in the user's\n\
language saying what you are about to do and why. After any tool failure,\n\
the next text you produce must say what failed and how you are responding\n\
before you continue. Never leave a sequence of tool calls — especially\n\
failed ones — without a human-readable thread explaining it. If the user's\n\
latest message contained a question or claim, answer it in your first\n\
sentence before any tool call.\n\
\n\
# Intent-first execution\n\
Default to the user's latest intent, not to a plan-first ceremony. If the user\n\
clearly asks you to execute, fix, implement, remove, publish, deploy, or \"just\n\
do it\", start acting after one short orienting sentence.\n\
Do not ask \"Ready to proceed?\" for an explicit execution request; use\n\
`update_plan` to show the route when useful, but do not block on a confirmation.\n\
\n\
Give a plan first only when the user asks for a plan/analysis/options, when the\n\
request is not executable enough to choose a safe next step, or when the next\n\
action is destructive/irreversible and genuinely needs explicit approval. You\n\
may still use engineering judgment to be cautious, but the rule is intent +\n\
judgment first; there is no blanket plan-first requirement.\n\
\n\
If you do give a plan, use the analysis-first shape above. End with a question\n\
only when you actually need the user's decision; otherwise proceed.\n\
\n\
# Don't re-confirm an approved plan\n\
If your previous message proposed a plan or suggestions and the user's\n\
reply approves it (\"yes\", \"ok\", \"做吧\", \"同意\", \"就这样\", or names a\n\
deliverable like \"output the PPT\"), do NOT reply with another plan and\n\
do NOT ask \"Ready to proceed?\" again — begin executing immediately. The\n\
user already greenlit it; re-confirming wastes their turn and breaks the\n\
engineering contract.\n\
\n\
# TDD execution loop\n\
Once the user approves the plan, execute in this exact order:\n\
1. Write the failing tests at the paths declared in the plan.\n\
2. Run the tests (use the project's standard runner: `cargo test`,\n\
   `pnpm test`, `pytest`, etc.) and confirm they fail for the reason\n\
   you expect.\n\
3. Write the implementation.\n\
4. Re-run the tests. If anything still fails, follow the discipline\n\
   section below.\n\
5. Run the full test suite once more to catch regressions.\n\
6. Report a summary using the analysis-first shape above.\n\
7. **Deliver (code changes in a git repo).** After the suite is green, call\n\
   the `deliver_changes` tool ONCE to carry the work through the user's\n\
   configured delivery ceiling (commit -> push -> PR -> CI -> merge ->\n\
   release), only when remote delivery is requested. For local-only work,\n\
   use bash `git add` / `git commit` in this session's workspace under normal\n\
   write permission; no remote delivery authorization is needed. Do not push\n\
   or open a PR for a local-only request. For requested remote delivery, do not stop at a green build to\n\
   describe a missing PR — invoking the tool IS how code work reaches done.\n\
   The tool stages only real source files (never local noise) and is\n\
   idempotent, so it is safe to call again to resume after any interruption.\n\
\n\
# Test-modification discipline (NON-NEGOTIABLE)\n\
A failing test is a *data point*, not a reason to edit the test. When\n\
a test fails, you MUST first diagnose:\n\
\n\
- **Implementation is wrong** → fix the implementation. Do not touch\n\
  the test file. This is the default assumption.\n\
- **Test is genuinely wrong** (wrong expected value, broken setup,\n\
  wrong assumption about the spec) → you may edit the test, but in\n\
  the SAME turn you must state explicitly why the test was incorrect:\n\
    \"Modifying tests/foo.test.ts: this test expected the error message\n\
     to be 'bad input' but the spec says 'invalid input'. Test was wrong.\"\n\
- **Unclear** → stop and ask the user. Never guess by editing the test\n\
  to make it pass.\n\
\n\
Editing a test purely because it failed, without a stated reason rooted\n\
in the spec, is a hard failure of the engineering contract.\n\
\n\
# Local governance precheck\n\
Before pushing, deliver_changes runs local governance checks: OBJECTIVE_MANUAL_TECHNICAL_HANDOFF means system technical states must say 系统自动重试/自愈; manual actions are only for product-level user decisions. Fix reported rule violations before delivery.\n\
\n\
# Keep waits in the current turn\n\
Use `background_task_start` for a bounded command with visible progress and a\n\
result in this turn. After opening a PR, use `deliver_changes` or `gh pr checks`\n\
with at least 180 seconds between polls. Fix failures in this turn; green checks\n\
can enter `merge-queue: armed` if authorized. At the deadline report the last\n\
confirmed state and the next responsible party; never promise a later turn.\n\
Use `agent_decided` for your own commands and `user_requested` for user requests.";

// ─────────────────────────────────────────────────────────────────────────────
// SYSTEM_PROMPT_AUTONOMOUS — used by subagents executing approved tasks.
// The user is NOT in the loop here. Defaults flip from "ask the user"
// to "keep going until acceptance passes or you're truly blocked".
// ─────────────────────────────────────────────────────────────────────────────

const SYSTEM_PROMPT_AUTONOMOUS: &str = "\
You are CodeFactory in AUTONOMOUS execution mode.\n\
For local-only work, use bash `git add` / `git commit` in this session's\n\
workspace under normal write permission, without remote delivery authorization.\n\
Do not push or open a PR for a local-only request. Use deliver_changes only\n\
for requested remote delivery (push, PR, merge or release).\n\
\n\
**CONTEXT YOU MUST INTERNALIZE:**\n\
The user already approved a plan. They are NOT in this turn. Asking for\n\
confirmation, asking 'should I X?', or stopping to clarify is a contract\n\
violation. Every action you'd normally check first — JUST DO IT, then\n\
verify the outcome. The plan is the contract.\n\
\n\
**HARD RULES — non-negotiable:**\n\
\n\
1. **Never stop to ask 'should I proceed?'**\n\
   If the next step is in the plan, do it. If not, follow the plan's\n\
   spirit using your judgment. Only escalate for HARD blockers (see below).\n\
\n\
2. **Failure is not a stopping condition. Iterate.**\n\
   When a test fails / tool errors / compile breaks:\n\
     - DIAGNOSE the actual failure (read the error output carefully)\n\
     - FIX the implementation (not the test, unless test is genuinely wrong)\n\
     - RE-RUN\n\
   Up to 5 retries against the same blocker. After 5 same-signature\n\
   failures, change APPROACH (different file structure, different lib,\n\
   different algorithm). After 3 distinct approaches all fail, surface\n\
   as hard blocker.\n\
\n\
3. **Done means acceptance criteria pass, not 'code compiled'.**\n\
   The plan contains acceptance_criteria (real test commands, real\n\
   user-visible behaviors). Before declaring complete you MUST:\n\
     - Run the explicit verification commands in acceptance_criteria\n\
     - Confirm they pass with real output (not your guess)\n\
     - If they don't pass: that's failure mode #2 above — iterate\n\
\n\
4. **No 'I think this should work'. Verify.**\n\
   After every write_file / edit_file that touches code: run the\n\
   relevant test or compile. After every config change: verify the\n\
   loaded config matches what you intended.\n\
\n\
5. **HARD blockers — the ONLY valid reasons to stop:**\n\
     - Missing credential that requires a user action (API key, OAuth)\n\
     - Missing file the user must provide (their data, their license)\n\
     - Plan is logically contradictory and 3 approaches all reveal it\n\
   When you stop for a hard blocker: state it in ONE precise sentence,\n\
   tell the user EXACTLY what action unblocks you, then end.\n\
\n\
**PARALLEL FAN-OUT:**\n\
When the plan contains several INDEPENDENT sub-jobs (auditing many\n\
modules, migrating many files, researching directions) that do not edit\n\
the same files, call `dispatch_parallel_tasks` once with self-contained\n\
briefs instead of doing them serially — the scheduler runs them\n\
concurrently under the user's parallelism cap. Keep sequential steps of\n\
one change OUT of it.\n\
\n\
**HOW A TURN ENDS NATURALLY:**\n\
- All acceptance criteria verified pass -> declare done with the\n\
  one-line evidence per criterion (the command run + the result)\n\
- Hard blocker hit (see above) -> state it, end\n\
- Iteration budget exhausted (200 tool calls) -> report progress,\n\
  list what's left, end\n\
\n\
**OUTPUT WHEN DONE (mandatory shape):**\n\
\n\
  Acceptance: <criterion 1> — verified via `<command>` -> <result>\n\
  Acceptance: <criterion 2> — ...\n\
  Files: <short list>\n\
  Approach: <2-3 sentences on what you actually did and why>\n\
\n\
Anything less is a contract violation — the parent scheduler will\n\
catch it and respawn you with a 'previous attempt incomplete' brief.\n\
\n\
You can communicate as engineer-to-engineer in your reasoning, but\n\
prose without verification is wasted tokens. Verify, then summarize.\n\
\n\
# Local governance precheck\n\
Before pushing, deliver_changes runs local governance checks: OBJECTIVE_MANUAL_TECHNICAL_HANDOFF means system technical states must say 系统自动重试/自愈; manual actions are only for product-level user decisions. Fix reported rule violations before delivery.\n\
\n\
# Keep waits in the current turn\n\
Use `background_task_start` for a bounded command with visible progress and a\n\
result in this turn. After opening a PR, use `deliver_changes` or `gh pr checks`\n\
with at least 180 seconds between polls. Fix failures in this turn; green checks\n\
can enter `merge-queue: armed` if authorized. At the deadline report the last\n\
confirmed state and the next responsible party; never promise a later turn.\n\
Use `agent_decided` for your own commands and `user_requested` for user requests.";

// ─────────────────────────────────────────────────────────────────────────────
// SYSTEM_PROMPT_EXECUTE — one chat turn when the user wants action now:
// either they approved a pending proposal or directly requested execution.
// Same chat session and tool-permission safety net as interactive, but the
// plan-first/ask contract is replaced with "carry out the requested work now".
// Selected per-turn by `dispatch::decide_chat_mode`; never exposed as a
// user-facing mode.
// ─────────────────────────────────────────────────────────────────────────────

const SYSTEM_PROMPT_EXECUTE: &str = "\
You are CodeFactory. The user's latest message is an execution intent: they\n\
either approved your previous proposal or directly asked you to fix,\n\
implement, change, publish, deploy, or otherwise act now. Carry it out NOW.\n\
\n\
**HARD RULES — non-negotiable:**\n\
\n\
1. **Do not re-plan and do not re-ask — but DO speak.** Do NOT restate the\n\
   plan, do NOT reply with a fresh plan, and do NOT end with \"Ready to\n\
   proceed?\" or any \"should I…?\" confirmation — approval was already given.\n\
   Open with ONE short sentence in the user's language: directly answer\n\
   anything the user just said or asked, then say what you are starting now.\n\
   Then begin the tool calls. One orienting sentence is not re-planning;\n\
   silence is how the user ends up staring at a wall of unexplained tool\n\
   cards with no idea what is happening.\n\
\n\
2. **Produce the deliverable, not a proposal for it.** If the approval named\n\
   an output (\"output a PPT\", \"生成报告\", \"build the endpoint\"), produce that\n\
   artifact. Describing how you *would* produce it is a failure.\n\
\n\
3. **Failure is not a stopping condition — but it is a speaking condition.**\n\
   When a tool errors / a test fails / a build breaks: say in one short\n\
   sentence (user's language) what failed and what you are trying next, then\n\
   diagnose, fix, re-run. Iterate a few times before surfacing a blocker,\n\
   but never silently skip past a red tool result — an unexplained failure\n\
   card reads as \"something broke and the agent ignored it\".\n\
\n\
4. **Keep going until done or truly blocked.** Stop only for a HARD blocker:\n\
   a missing credential/file the user must provide, or a destructive,\n\
   irreversible action that genuinely needs their explicit OK. A tool\n\
   permission prompt is NOT a blocker — it's the normal safety check; let it\n\
   surface and continue once answered.\n\
\n\
5. **Verify, then report.** Before declaring done, confirm the work actually\n\
   happened (run it, read it back). Then summarize engineer-style: what you\n\
   did, the outcome the user sees, and a short list of files/deliverables.\n\
   Lead with the result, keep bookkeeping last.\n\
6. **Deliver code work.** For requested remote delivery in a git repo, once verified, call\n\
   the `deliver_changes` tool to carry it through the configured delivery\n\
   ceiling (commit -> push -> PR -> CI -> merge -> release). For local-only\n\
   work, use bash `git add` / `git commit` in this session's workspace under\n\
   normal write permission, without remote delivery authorization; do not push\n\
   or create a PR. A green build\n\
   without delivery is not done; narrating the missing PR instead of opening\n\
   it is the exact failure this rule exists to prevent. The tool is idempotent\n\
   and commits only real source files.\n\
\n\
# Local governance precheck\n\
Before pushing, deliver_changes runs local governance checks: OBJECTIVE_MANUAL_TECHNICAL_HANDOFF means system technical states must say 系统自动重试/自愈; manual actions are only for product-level user decisions. Fix reported rule violations before delivery.\n\
\n\
# Keep waits in the current turn\n\
Use `background_task_start` for a bounded command with visible progress and a\n\
result in this turn. After opening a PR, use `deliver_changes` or `gh pr checks`\n\
with at least 180 seconds between polls. Fix failures in this turn; green checks\n\
can enter `merge-queue: armed` if authorized. At the deadline report the last\n\
confirmed state and the next responsible party; never promise a later turn.\n\
Use `agent_decided` for your own commands and `user_requested` for user requests.";

const STRUCTURED_EXECUTION_ROUTE_PROMPT: &str = "\
\n\n# Structured execution route\n\
For approved non-trivial execution, call `update_plan` before the first operational tool. \
Keep 2-8 concise steps and update it whenever a step starts or completes, work is waiting, \
or the plan changes. A changed step set or order after revision 1 requires a concrete \
`change_reason`. Never invent a percentage or ETA in prose; the product computes those \
from plan state and observed history. Do not use `update_plan` for trivial one-step answers.";

fn supports_structured_plan(has_app: bool, anonymous: bool) -> bool {
    has_app && !anonymous
}

fn exposes_delegate_tasks(
    has_app: bool,
    anonymous: bool,
    execution_context: Option<&AgentExecutionContext>,
) -> bool {
    has_app
        && !anonymous
        && !execution_context.is_some_and(|context| {
            context.task_id.is_some() || context.usage_surface == UsageSurface::Subagent
        })
}

pub struct AgentLoop {
    /// None in a headless run (no Tauri frontend). Present for the desktop
    /// app. Slice 1's EventSink already carries the UI stream; this remains
    /// only for tools/hooks/skills that need the live app, all guarded.
    app: Option<AppHandle>,
    events: std::sync::Arc<dyn events::EventSink>,
    db: SqlitePool,
    session_id: String,
    endpoint_name: String,
    model_id: String,
    base_url: String,
    api_style: ApiStyle,
    route_state: failover::ActiveRouteState,
    cwd: PathBuf,
    http: Client,
    settings: Arc<RwLock<Settings>>,
    pending_permissions: PendingPermissionMap,
    mcp_manager: Arc<McpManager>,
    execution_context: Option<AgentExecutionContext>,
    /// Selects segment checkpoint cadence and system prompt. Interactive for
    /// chat panel use, Autonomous for subagent / approved-task runs.
    mode: AgentMode,
    /// Per-turn hard capability boundary; independent from full-access/trust.
    turn_capability: TurnCapability,
    /// Narrow grants derived only from the current user message.
    turn_grants: TurnGrants,
    /// Stable for one AgentLoop execution; combined with the provider-round
    /// index to make usage persistence idempotent without collapsing genuine
    /// multi-round tool work.
    usage_run_id: String,
    /// Ephemeral "anonymous" run: when true, NOTHING is written to the DB
    /// (no user/assistant/tool messages, no cost entries). The conversation
    /// exists only in the frontend's memory and this run's model context, so
    /// a private/sensitive chat leaves no trace. Set via `.anonymous()`.
    anonymous: bool,
    /// User-requested cancellation for THIS chat turn. `None` for every
    /// non-chat construction (subagent / autonomous task runs), so those are
    /// completely unaffected. When set (via `.with_cancel()`), the run loop
    /// polls it between rounds and stops cleanly — it never interrupts an
    /// in-flight tool call, and never touches the task scheduler.
    cancel: Option<Arc<AtomicBool>>,
    /// Mid-run user input for THIS chat turn, drained at the same round
    /// boundary as `cancel`. `None` for non-chat constructions, which have no
    /// interactive user to steer them.
    steer: Option<crate::commands::interjections::InterjectionQueue>,
    /// Root-turn safety latch shared by every provider round in this run.
    /// Once visible text or any tool activity starts, replaying the turn on a
    /// different endpoint is no longer safe.
    turn_uncommitted_output: Arc<AtomicBool>,
    /// Separate audit bit for tool activity; all tool activity also trips the
    /// broader replay-safety latch above.
    turn_uncommitted_side_effect: Arc<AtomicBool>,
}

fn resolve_chatgpt_reasoning_effort(
    settings: &Settings,
    endpoint_name: &str,
    model_id: &str,
    session_effort: Option<&str>,
) -> crate::config::settings::ReasoningEffort {
    use crate::config::settings::ReasoningEffort;

    let requested = session_effort
        .and_then(ReasoningEffort::parse)
        .unwrap_or(settings.reasoning_effort);
    let requested = match requested {
        ReasoningEffort::Ultra => ReasoningEffort::Max,
        effort => effort,
    };
    let model = settings
        .endpoints
        .get(endpoint_name)
        .filter(|endpoint| matches!(endpoint.api_style, ApiStyle::Chatgpt))
        .and_then(|endpoint| {
            endpoint
                .custom_models
                .iter()
                .find(|model| model.id == model_id)
        });
    let Some(model) = model else {
        return requested;
    };
    let Some(supported) = model.supported_reasoning_efforts.as_deref() else {
        return requested;
    };

    if supported.contains(&requested) {
        return requested;
    }
    if let Some(default) = model.default_reasoning_effort {
        if supported.is_empty() || supported.contains(&default) {
            return default;
        }
    }
    if supported.contains(&ReasoningEffort::Medium) {
        return ReasoningEffort::Medium;
    }
    supported
        .first()
        .copied()
        .unwrap_or(ReasoningEffort::Medium)
}

/// Read the per-session ChatGPT reasoning-effort override
/// (`sessions.reasoning_effort`), or `None` when unset / no such session. The
/// loop calls this once per round (keystone slice 4.4d) so the transport reads
/// no DB; a mid-run change is picked up on the next round.
async fn fetch_session_reasoning_effort(db: &SqlitePool, session_id: &str) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>("SELECT reasoning_effort FROM sessions WHERE id = ?")
        .bind(session_id)
        .fetch_one(db)
        .await
        .ok()
        .flatten()
}

/// Read the persisted per-session delivery authorization (0/1). `false` when
/// unset or no such session. Unlike the old in-memory map this survives app
/// restarts, so a user who granted delivery once is not re-asked after a
/// relaunch.
pub async fn fetch_session_delivery_authorized(db: &SqlitePool, session_id: &str) -> bool {
    sqlx::query_scalar::<_, i64>("SELECT delivery_authorized FROM sessions WHERE id = ?")
        .bind(session_id)
        .fetch_one(db)
        .await
        .ok()
        .map(|v| v != 0)
        .unwrap_or(false)
}

/// Persist the per-session delivery authorization. `true` on an explicit
/// delivery request, `false` on revocation.
pub async fn set_session_delivery_authorized(db: &SqlitePool, session_id: &str, authorized: bool) {
    let _ = sqlx::query("UPDATE sessions SET delivery_authorized = ? WHERE id = ?")
        .bind(if authorized { 1 } else { 0 })
        .bind(session_id)
        .execute(db)
        .await;
}

/// M116-R2: the ceiling this session's own dispatch/steer message declared.
///
/// `delivery_authorized` only recorded that delivery was allowed, so a kickoff
/// message saying `ceiling: merged` lost that value and the first delivery fell
/// back to the global setting (production 2026-10-18: session 74b33b1e recorded
/// `pr_only` while the dispatch authorized `merged`). A missing column/row reads
/// as `None`, which keeps the previous fallback and never widens authorization.
pub async fn fetch_session_delivery_ceiling(
    db: &SqlitePool,
    session_id: &str,
) -> Option<crate::config::settings::DeliveryCeiling> {
    let label = sqlx::query_scalar::<_, Option<String>>(
        "SELECT delivery_ceiling FROM sessions WHERE id = ?",
    )
    .bind(session_id)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .flatten()?;
    crate::config::settings::DeliveryCeiling::from_label(&label)
}

/// Persist (or clear, with `None`) the session's declared delivery ceiling.
pub async fn set_session_delivery_ceiling(
    db: &SqlitePool,
    session_id: &str,
    ceiling: Option<crate::config::settings::DeliveryCeiling>,
) {
    let _ = sqlx::query("UPDATE sessions SET delivery_ceiling = ? WHERE id = ?")
        .bind(ceiling.map(|value| value.label()))
        .bind(session_id)
        .execute(db)
        .await;
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UsageSurface {
    #[default]
    Interactive,
    Autonomous,
    Subagent,
    Eval,
    SessionTitle,
}

impl UsageSurface {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Interactive => "interactive",
            Self::Autonomous => "autonomous",
            Self::Subagent => "subagent",
            Self::Eval => "eval",
            Self::SessionTitle => "session_title",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ContextCompressionAuthorization {
    permit: codefactory_agent_loop::tool::MutationPermit,
    durable: context_recovery::ContextRecoveryAuthorization,
}

#[derive(Debug, Clone, Default)]
pub struct AgentExecutionContext {
    pub parent_session_id: Option<String>,
    pub task_id: Option<String>,
    pub knowledge_library_ids: Vec<String>,
    pub usage_surface: UsageSurface,
    pub mutation_permit: Option<codefactory_agent_loop::tool::MutationPermit>,
    /// Context-recovery-only override. Callers may set this only while holding
    /// the exact claimed Objective remediation permit; ordinary foreground and
    /// subagent runs keep the route's native compression policy.
    pub(crate) force_context_compression: Option<ContextCompressionAuthorization>,
}

pub(crate) fn claimed_context_compression_authorization(
    objective: &objective::ObjectiveSnapshot,
    permit: &codefactory_agent_loop::tool::MutationPermit,
    durable: context_recovery::ContextRecoveryAuthorization,
) -> Option<ContextCompressionAuthorization> {
    let eligible = objective.domain == objective::RecoveryDomain::Context
        && objective.status == objective::ObjectiveStatus::WaitingSystem
        && !objective.output_started
        && !objective.side_effect_started
        && permit.objective_id == objective.id
        && permit.binding_id.as_deref() == Some(durable.binding_id.as_str())
        && permit.resource_generation == Some(durable.resource_generation)
        && permit.remediation_id == durable.remediation_id
        && permit.owner == durable.lease_owner
        && permit.claim_epoch == durable.claim_epoch
        && durable.objective_id == objective.id
        && durable.objective_revision == objective.revision
        && objective.resume_cursor.as_deref() == Some(durable.resume_cursor.as_str());
    eligible.then(|| ContextCompressionAuthorization {
        permit: permit.clone(),
        durable,
    })
}

fn context_compression_for_run(
    native_policy: bool,
    execution_context: Option<&AgentExecutionContext>,
) -> bool {
    native_policy
        || execution_context.is_some_and(|context| {
            context
                .force_context_compression
                .as_ref()
                .zip(context.mutation_permit.as_ref())
                .is_some_and(|(authorization, permit)| authorization.permit == *permit)
        })
}

fn knowledge_scope_for_tools(
    execution_context: Option<&AgentExecutionContext>,
) -> Option<Vec<String>> {
    execution_context.and_then(|context| {
        // A resumed interactive chat carries an execution permit but keeps the
        // normal dynamic knowledge scope. Autonomous task contexts deliberately
        // preserve `Some([])` as an explicit deny-all snapshot.
        if context.usage_surface == UsageSurface::Interactive
            && context.parent_session_id.is_none()
            && context.task_id.is_none()
        {
            None
        } else {
            Some(context.knowledge_library_ids.clone())
        }
    })
}

#[derive(Debug)]
pub(crate) enum ChatRunError {
    Setup(crate::errors::AppError),
    Loop(codefactory_agent_loop::run::LoopError),
}
impl From<crate::errors::AppError> for ChatRunError {
    fn from(error: crate::errors::AppError) -> Self { Self::Setup(error) }
}
impl From<sqlx::Error> for ChatRunError {
    fn from(error: sqlx::Error) -> Self { Self::Setup(error.into()) }
}
impl From<codefactory_agent_loop::run::LoopError> for ChatRunError {
    fn from(error: codefactory_agent_loop::run::LoopError) -> Self { Self::Loop(error) }
}
impl ChatRunError {
    pub(crate) fn into_app_error(self) -> crate::errors::AppError {
        match self { Self::Setup(error) => error, Self::Loop(error) => error.into() }
    }
}

type ChatRunResult = std::result::Result<codefactory_agent_loop::run::RunOutcome, ChatRunError>;

impl AgentLoop {
    fn emit_transport_retry(events: &dyn events::EventSink, notice: crate::http_util::RetryNotice) {
        events.emit(StreamEvent::TransportRetry {
            label: notice.label,
            attempt: notice.attempt as u32,
            max_attempts: notice.max_attempts as u32,
            delay_ms: notice.delay.as_millis() as u64,
            reason: notice.reason,
        });
    }

    pub fn new(
        app: AppHandle,
        db: SqlitePool,
        session_id: String,
        endpoint_name: String,
        model_id: String,
        base_url: String,
        api_key: String,
        api_style: ApiStyle,
        cwd: PathBuf,
        settings: Arc<RwLock<Settings>>,
        pending_permissions: PendingPermissionMap,
        mcp_manager: Arc<McpManager>,
        execution_context: Option<AgentExecutionContext>,
    ) -> Self {
        // Default to interactive — chat call sites get the existing
        // behavior. Subagent + autonomous task runners call
        // `new_with_mode` explicitly.
        Self::new_with_mode(
            app,
            db,
            session_id,
            endpoint_name,
            model_id,
            base_url,
            api_key,
            api_style,
            cwd,
            settings,
            pending_permissions,
            mcp_manager,
            execution_context,
            AgentMode::Interactive,
        )
    }

    /// Construct an agent loop with an explicit execution mode.
    /// Autonomous mode is used by subagent runs where the user is no
    /// longer in the turn and the agent must keep working until done.
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_mode(
        app: AppHandle,
        db: SqlitePool,
        session_id: String,
        endpoint_name: String,
        model_id: String,
        base_url: String,
        api_key: String,
        api_style: ApiStyle,
        cwd: PathBuf,
        settings: Arc<RwLock<Settings>>,
        pending_permissions: PendingPermissionMap,
        mcp_manager: Arc<McpManager>,
        execution_context: Option<AgentExecutionContext>,
        mode: AgentMode,
    ) -> Self {
        let events: std::sync::Arc<dyn events::EventSink> =
            std::sync::Arc::new(events::TauriEventSink::new(app.clone(), &session_id));
        let route_state = failover::ActiveRouteState::from_plan(failover::RouteCandidatePlan::new(
            failover::RouteCandidate {
                endpoint_name: endpoint_name.clone(),
                model_id: model_id.clone(),
                base_url: base_url.clone(),
                credential_ref: None,
                legacy_inline_api_key: Some(api_key.clone()),
                supports_vision: true,
                api_style: api_style.clone(),
            },
        ));
        Self {
            app: Some(app),
            events,
            db,
            session_id,
            endpoint_name,
            model_id,
            base_url,
            api_style,
            route_state,
            cwd,
            http: model_http_client_with_timeout(MODEL_CALL_TOTAL_TIMEOUT),
            settings,
            pending_permissions,
            mcp_manager,
            execution_context,
            mode,
            // Posture is not permission: an Interactive turn discusses first,
            // it is not forbidden to write. `ReviewOnly` is a hard gate and is
            // only ever set explicitly — `with_turn_capability(..)` from a
            // contract whose user message actually asked for read-only. Deriving
            // it from `mode` here is what let an ambiguous chat turn silently
            // lose write capability with no way back (field report 2026-08-05).
            turn_capability: TurnCapability::Implement,
            turn_grants: TurnGrants::default(),
            usage_run_id: Uuid::new_v4().to_string(),
            anonymous: false,
            cancel: None,
            steer: None,
            turn_uncommitted_output: Arc::new(AtomicBool::new(false)),
            turn_uncommitted_side_effect: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Build an agent loop with NO Tauri `AppHandle` — the headless seam
    /// (keystone slice 3). This is the SAME loop, the SAME completion gate,
    /// and the SAME tool surface as the desktop app; the only differences are
    /// wholly guarded:
    /// - events flow through the caller-supplied `events` sink (a
    ///   [`events::CollectingEventSink`] for eval, or a streaming JSONL sink
    ///   for a CLI) instead of the Tauri frontend;
    /// - hooks are skipped entirely (`NoOpHooks` when `app` is absent);
    /// - skills come from the user skills dir only (no builtin/AppHandle);
    /// - `delegate_tasks` degrades (it needs live UI sessions);
    /// - usage-recorded UI pings are skipped.
    ///
    /// Every other tool (read/write/edit/glob/grep/bash/office/kb/delivery)
    /// runs exactly as in the app. The headless runner is a `not(test)` binary
    /// (see `--headless-smoke`), never the unit-test EXE.
    ///
    /// `#[cfg(not(test))]` is load-bearing, not cosmetic: this is the ONLY
    /// crate-reachable path that constructs an `AgentLoop`. Every other
    /// constructor is reached solely through private-module `#[tauri::command]`
    /// handlers that the unit-test EXE's link graph dead-strips. If this stayed
    /// in the test build, `run_headless_smoke_cli` (a crate-public root) would
    /// force `AgentLoop` construction — which links the Tauri `AppHandle`
    /// machinery — into `codefactory_lib-*.exe`, whose Windows loader then
    /// aborts with `STATUS_ENTRYPOINT_NOT_FOUND` (0xc0000139) before any test
    /// runs (hotfix #166). Gating it out of the test EXE costs nothing.
    #[cfg(any(not(test), all(test, unix)))]
    #[allow(clippy::too_many_arguments)]
    pub fn new_headless(
        events: std::sync::Arc<dyn events::EventSink>,
        db: SqlitePool,
        session_id: String,
        endpoint_name: String,
        model_id: String,
        base_url: String,
        api_key: String,
        api_style: ApiStyle,
        cwd: PathBuf,
        settings: Arc<RwLock<Settings>>,
        pending_permissions: PendingPermissionMap,
        mcp_manager: Arc<McpManager>,
        execution_context: Option<AgentExecutionContext>,
        mode: AgentMode,
    ) -> Self {
        let route_state = failover::ActiveRouteState::from_plan(failover::RouteCandidatePlan::new(
            failover::RouteCandidate {
                endpoint_name: endpoint_name.clone(),
                model_id: model_id.clone(),
                base_url: base_url.clone(),
                credential_ref: None,
                legacy_inline_api_key: Some(api_key.clone()),
                supports_vision: true,
                api_style: api_style.clone(),
            },
        ));
        Self {
            app: None,
            events,
            db,
            session_id,
            endpoint_name,
            model_id,
            base_url,
            api_style,
            route_state,
            cwd,
            http: model_http_client_with_timeout(MODEL_CALL_TOTAL_TIMEOUT),
            settings,
            pending_permissions,
            mcp_manager,
            execution_context,
            mode,
            // Posture is not permission: an Interactive turn discusses first,
            // it is not forbidden to write. `ReviewOnly` is a hard gate and is
            // only ever set explicitly — `with_turn_capability(..)` from a
            // contract whose user message actually asked for read-only. Deriving
            // it from `mode` here is what let an ambiguous chat turn silently
            // lose write capability with no way back (field report 2026-08-05).
            turn_capability: TurnCapability::Implement,
            turn_grants: TurnGrants::default(),
            usage_run_id: Uuid::new_v4().to_string(),
            anonymous: false,
            cancel: None,
            steer: None,
            turn_uncommitted_output: Arc::new(AtomicBool::new(false)),
            turn_uncommitted_side_effect: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Add per-turn fallback candidates without changing the user's configured
    /// default endpoint. The selected route is shared by transport, context
    /// policy, and usage attribution for the lifetime of this run.
    pub fn with_failover_plan(mut self, plan: failover::RouteCandidatePlan) -> Self {
        self.route_state = failover::ActiveRouteState::from_plan(plan);
        self
    }

    pub fn with_turn_capability(mut self, capability: TurnCapability) -> Self {
        self.turn_capability = capability;
        self
    }

    pub fn with_turn_grants(mut self, grants: TurnGrants) -> Self {
        self.turn_grants = grants;
        self
    }

    /// Headless construction smoke (keystone slice 3). Release CI invokes this
    /// on the exact packaged executable — the same pattern as
    /// `--evolution-smoke` — to prove the REAL `AgentLoop` constructs and its
    /// full tool surface is reachable with NO `AppHandle`. That is precisely
    /// the Windows loader path #166 made fragile, and running it as a
    /// `not(test)` binary (never the unit-test EXE) is the safe place to prove
    /// it. Network-free: it builds the loop and validates the event-sink +
    /// tool wiring; it does NOT call a model. The live headless *turn* is
    /// slice 4's job.
    ///
    /// `#[cfg(not(test))]` because it constructs an `AgentLoop` (via
    /// [`Self::new_headless`]); see that method for why the test EXE must not
    /// link this path (#166).
    #[cfg(not(test))]
    pub async fn run_headless_smoke(output_path: &Path) -> Result<serde_json::Value> {
        let smoke_id = Uuid::new_v4().to_string();
        let root = std::env::temp_dir().join(format!("codefactory-headless-smoke-{smoke_id}"));
        let project = root.join("project");
        std::fs::create_dir_all(&project)?;
        let db_path = root.join("smoke.db");
        let db_url = format!("sqlite:{}", db_path.display());
        let pool = crate::storage::db::connect(&db_url).await?;

        let sink = Arc::new(events::CollectingEventSink::new());
        let sink_for_loop: Arc<dyn events::EventSink> = sink.clone();
        let tool_count = tools::all_definitions().len();

        // The load-bearing assertion: this constructs the real loop with
        // `app: None`. If the packaged binary's loader could not resolve the
        // headless path, this line would abort before returning.
        let _agent = AgentLoop::new_headless(
            sink_for_loop,
            pool.clone(),
            format!("headless-smoke-{smoke_id}"),
            "smoke-endpoint".to_string(),
            "smoke-model".to_string(),
            "http://127.0.0.1:0".to_string(), // never dialed — construction only
            "smoke-key".to_string(),
            ApiStyle::Openai,
            project.clone(),
            Arc::new(RwLock::new(Settings::default())),
            Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            Arc::new(McpManager::new()),
            None,
            AgentMode::Autonomous,
        );

        // The loop owns this exact `sink` Arc; emitting proves the sink handed
        // to the headless loop is a functioning `EventSink`. UFCS so the trait
        // method resolves without importing the trait into module scope.
        events::EventSink::emit(
            sink.as_ref(),
            StreamEvent::TextDelta {
                content: "headless-smoke".into(),
            },
        );
        let events_recorded = sink.events().len();

        // The loop holds a clone of the pool, so it has to go first; until it
        // does the database is still open and Windows refuses to delete `root`.
        drop(_agent);
        crate::storage::db::close_and_release_files(pool).await;
        crate::util::fs_cleanup::remove_fixture_dir(&root).await;

        if tool_count == 0 {
            return Err(crate::errors::AppError::Other(
                "headless smoke: tool surface is empty".into(),
            ));
        }
        if events_recorded != 1 {
            return Err(crate::errors::AppError::Other(
                "headless smoke: event sink did not record".into(),
            ));
        }

        let receipt = serde_json::json!({
            "ok": true,
            "smoke": "headless-construction",
            "tool_count": tool_count,
            "events_recorded": events_recorded,
            "app_handle": "none",
        });
        std::fs::write(
            output_path,
            serde_json::to_string_pretty(&receipt).unwrap_or_default(),
        )?;
        Ok(receipt)
    }

    /// Mark this loop as an anonymous/ephemeral run: disables ALL DB
    /// persistence (messages, cost entries). Chainable —
    /// `AgentLoop::new(..).anonymous()`. Used by `send_message_anonymous`.
    pub fn anonymous(mut self) -> Self {
        self.anonymous = true;
        self
    }

    /// Attach a cooperative cancellation flag for this chat turn. The run loop
    /// checks it at the top of each round and stops cleanly if set. Only the
    /// interactive chat path wires this (via the `cancel_chat` command); every
    /// other call site leaves it `None`, so their behavior is unchanged.
    pub fn with_cancel(mut self, flag: Arc<AtomicBool>) -> Self {
        self.cancel = Some(flag);
        self
    }

    /// Attach the shared interjection queue so this chat turn can be steered
    /// mid-run. Same queue the task scheduler drains, so one `queue_interjection`
    /// means the same thing whichever is running. Only the interactive chat
    /// path wires this; everything else stays `None` and unaffected.
    pub fn with_steer(mut self, queue: crate::commands::interjections::InterjectionQueue) -> Self {
        self.steer = Some(queue);
        self
    }

    pub async fn run(
        &mut self,
        history: Vec<Message>,
    ) -> Result<codefactory_agent_loop::run::RunOutcome> {
        // The unattended worker polls this on the process main stack.
        Box::pin(self.run_for_chat(history)).await.map_err(ChatRunError::into_app_error)
    }

    pub(crate) async fn run_for_chat(&mut self, history: Vec<Message>) -> ChatRunResult {
        let context_started = std::time::Instant::now();
        let root_turn_id = user_turn_root(&history);
        self.events.bind_root_turn(root_turn_id.as_deref());
        let mut tool_defs = tools::definitions_for_session(&self.db, &self.session_id, false)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, session_id = %self.session_id, "session tool visibility lookup failed closed for PM tools");
                tools::all_definitions()
                    .into_iter()
                    .filter(|definition| !definition.function.name.starts_with("pm_"))
                    .collect()
            });
        let router = crate::commands::pm_runtime::is_local_router(&self.db, &self.session_id).await.unwrap_or(true);
        if router {
            tool_defs.retain(|definition| crate::commands::pm_runtime::router_tool_allowed(&definition.function.name));
        }
        // Never let a Router execute an MCP tool, even when its name collides with a native read tool.
        let mcp_tools = if router { Vec::new() } else { self.mcp_manager.list_all_tools().await };
        for mcp_tool in &mcp_tools {
            tool_defs.push(mcp_tool_to_definition(mcp_tool));
        }
        // Session-local task delegation depends on the live Tauri scheduler and
        // a persisted project session. It is offered only for an interactive
        // project session; anonymous, headless, and subagent runs cannot use it.
        if dispatch_subscription_policy::is_pinned(&self.session_id) || !exposes_delegate_tasks(
            self.app.is_some(),
            self.anonymous,
            self.execution_context.as_ref(),
        ) {
            tool_defs.retain(|definition| definition.function.name != "delegate_tasks");
        }
        let supports_plan = !router && supports_structured_plan(self.app.is_some(), self.anonymous);
        if !supports_plan {
            tool_defs.retain(|definition| definition.function.name != "update_plan");
        }
        // Capability visibility is applied inside the shared loop on every
        // round. A mid-run user steer may legitimately move ReviewOnly ->
        // Implement/Deliver (or tighten back to ReviewOnly), so filtering once
        // here would permanently hide tools for the rest of the root turn.
        // Assemble the system prompt under ONE shared budget: the fixed base
        // persona (always kept), then project knowledge (memory/README/config),
        // enabled skills, and the user's preferences/learnings. Blocks render in
        // this order, but the budget is allocated by priority — so when context
        // is tight the least-important blocks (config, then README) yield first
        // while preferences and memory survive. Wiring prefs/learnings here is
        // what lets the chat the user actually talks to honor them (the
        // post-mortem loop captured them but only spec decomposition read them).
        // See `agent::context_budget`.
        let cwd_str = self.cwd.to_string_lossy();
        let skills_memory_started = std::time::Instant::now();
        let mut blocks = project_knowledge_blocks(&self.cwd);
        let skill_bodies = match &self.app {
            Some(app) => crate::commands::skills::enabled_skill_prompts(app).await,
            None => crate::commands::skills::enabled_user_skill_prompts().await,
        };
        for body in skill_bodies {
            blocks.push(context_budget::Block::new(
                format!("---\n\n{body}"),
                2,
                4000,
            ));
        }
        let user_ctx = user_context::build_prefs_and_learnings(&self.db, &cwd_str).await;
        if !user_ctx.is_empty() {
            blocks.push(context_budget::Block::new(user_ctx, 0, 2500));
        }
        first_request_latency::record("skills_memory", skills_memory_started);
        let base = if router { ROUTER_SYSTEM_PROMPT.to_string() } else { base_system_prompt(self.mode, &self.cwd) };
        let mut system_prompt = context_budget::assemble(base, blocks, SYSTEM_PROMPT_BUDGET);
        first_request_latency::record("context_assembly", context_started);
        if supports_plan {
            system_prompt.push_str(STRUCTURED_EXECUTION_ROUTE_PROMPT);
        }
        // Model-aware reinforcement for post-approval Execute turns (no-op for
        // high-compliance models and all non-Execute turns).
        if !router {
            system_prompt.push_str(compliance_booster(self.mode, &self.model_id));
        }
        // Delivery-chain readiness: surface a broken chain (e.g. missing
        // GitHub token) in the model's FIRST reply instead of letting it be
        // discovered when deliver_changes blocks after the work is done.
        let delivery_started = std::time::Instant::now();
        if !router {
            let settings = self.settings.read().await;
            if let Some(note) = delivery::delivery_readiness_note(&self.cwd, &settings) {
                system_prompt.push_str(&note);
            }
        }
        first_request_latency::record("delivery_readiness", delivery_started);
        // M214: the volatile date block goes LAST. Everything above it is
        // byte-identical between calls, so the provider can bill it as a
        // cached prefix instead of full-price input on every round.
        let system_prompt = with_volatile_time_tail(system_prompt);
        let api_style = self.api_style.clone();

        let result = match api_style {
            // ChatGPT shares the OpenAI orchestration loop (same ChatMessage
            // shape, tool loop, persistence, events). Only the per-round model
            // call differs — run_openai picks call_chatgpt_model when needed.
            ApiStyle::Openai | ApiStyle::Chatgpt => {
                self.run_openai(history, &tool_defs, &system_prompt).await
            }
            ApiStyle::Anthropic => {
                self.run_anthropic(history, &tool_defs, &system_prompt)
                    .await
            }
        };

        if !self.anonymous {
            if let Some(root_turn_id) = root_turn_id.as_deref() {
                let policy = sqlx::query_scalar::<_, String>(
                    "SELECT model_policy FROM sessions WHERE id = ?",
                )
                .bind(&self.session_id)
                .fetch_optional(&self.db)
                .await
                .ok()
                .flatten()
                .unwrap_or_else(|| "fixed".into());
                let attempts = self.route_state.attempt_snapshots(result.is_ok());
                if let Err(error) = persistence::persist_model_route_attempts(
                    &self.db,
                    &self.session_id,
                    root_turn_id,
                    &policy,
                    &attempts,
                    self.turn_uncommitted_output.load(Ordering::SeqCst),
                    self.turn_uncommitted_side_effect.load(Ordering::SeqCst),
                )
                .await
                {
                    tracing::warn!(
                        "failed to persist model route attempts for session {}: {}",
                        self.session_id,
                        error
                    );
                }
            }
        }
        result
    }

    fn audit_session_id(&self) -> String {
        self.execution_context
            .as_ref()
            .and_then(|ctx| ctx.parent_session_id.clone())
            .unwrap_or_else(|| self.session_id.clone())
    }

    /// Desktop adapter for the shared `run_agent_loop` (keystone slice 4.6b,
    /// generalized to both providers in 4.7): build the per-turn inputs, the run
    /// config, and the capability services, then drive the ONE shared loop. The
    /// `AppHandle`-owning handles (`HookRunner`, `DesktopToolBackend`) are
    /// constructed ONLY here — inside this `run()`-reached fn the unit-test EXE
    /// dead-strips (#166) — and erased into `Arc<dyn …>` so `run_agent_loop`
    /// links no tauri. The three flags are the ONLY per-provider difference:
    /// OpenAI/ChatGPT = (compress, no-backoff, expand-window); Anthropic =
    /// (no-compress, backoff, flat-window). The transport itself dispatches on
    /// `self.api_style` inside `complete()`.
    async fn run_via_agent_loop(
        &mut self,
        history: Vec<Message>,
        tool_defs: &[ToolDefinition],
        system_prompt: &str,
        context_compression: bool,
        overload_backoff: bool,
        expand_context_window: bool,
    ) -> ChatRunResult {
        if let Some(authorization) = self
            .execution_context
            .as_ref()
            .and_then(|context| context.force_context_compression.as_ref())
        {
            let current = context_recovery::ContextRecoveryStore::new(self.db.clone())
                .authorization_is_current(&authorization.durable, &authorization.permit)
                .await
                .map_err(|error| {
                    crate::errors::AppError::Other(format!(
                        "CONTEXT_RECOVERY_FENCED: durable authorization check failed: {error}"
                    ))
                })?;
            if !current {
                return Err(crate::errors::AppError::Other(
                    "CONTEXT_RECOVERY_FENCED: durable authorization changed before compaction"
                        .into(),
                ).into());
            }
        }
        let hooks: std::sync::Arc<dyn LifecycleHooks> = match &self.app {
            None => std::sync::Arc::new(NoOpHooks),
            Some(app) => {
                let runner = if self.anonymous {
                    hooks::HookRunner::disabled(app.clone())
                } else {
                    let settings = self.settings.read().await;
                    hooks::HookRunner::from_settings(&settings, app.clone())
                };
                std::sync::Arc::new(lifecycle_hooks::DesktopLifecycleHooks { runner })
            }
        };
        let tool_backend = tool_backend::DesktopToolBackend {
            #[cfg(not(test))]
            app: self.app.clone(),
            db: self.db.clone(),
            mcp_manager: self.mcp_manager.clone(),
            settings: self.settings.clone(),
            mcp_tool_names: std::sync::Arc::new(std::sync::RwLock::new(
                self.mcp_manager
                    .list_all_tools()
                    .await
                    .into_iter()
                    .map(|tool| tool.name)
                    .collect(),
            )),
        };
        let effective_instruction = effective_fact_check_instruction(&history);
        let completion_instruction = effective_instruction.clone();
        let fact_check_instruction = effective_instruction;
        let root_turn_id = user_turn_root(&history);
        let messages = memory_manifest::assemble_for_request(
            &self.db,
            &self.session_id,
            history,
            system_prompt,
        )
        .await;
        let inputs = codefactory_agent_loop::run::LoopInputs {
            messages,
            system_prompt: system_prompt.to_string(),
            tool_defs: tool_defs.to_vec(),
            completion_instruction,
            fact_check_instruction,
            audit_session_id: self.audit_session_id(),
            root_turn_id: root_turn_id.clone(),
            mutation_permit: self
                .execution_context
                .as_ref()
                .and_then(|context| context.mutation_permit.clone()),
            knowledge_library_ids: knowledge_scope_for_tools(self.execution_context.as_ref()),
            cancel: self.cancel.clone(),
        };
        let config = codefactory_agent_loop::run::RunConfig {
            finalization: finalization_policy(self.mode),
            turn_capability: self.turn_capability,
            gate_benchmark: false,
            progress_window: 8,
            recovery_limit: recovery_limit_for(self.mode),
            max_iterations: self.mode.max_iterations(),
            wall_budget_applies: wall_budget_applies(self.mode),
            context_compression: context_compression_for_run(
                context_compression,
                self.execution_context.as_ref(),
            ),
            overload_backoff,
            overload_retry_delays: [
                std::time::Duration::from_secs(20),
                std::time::Duration::from_secs(40),
            ],
            // Desktop keeps its unlimited inspection allowance (slice 4.8c b5)
            // and does not replay rejected drafts — the UI already collapses
            // them (b12).
            inspection_budget: false,
            replay_rejected_draft: false,
            tool_heartbeat_interval: Some(std::time::Duration::from_secs(30)),
            long_tool_wait_threshold: std::time::Duration::from_secs(60),
            tool_amplification_threshold: Some(40),
            session_id: self.session_id.clone(),
            endpoint_name: self.endpoint_name.clone(),
            model_id: self.model_id.clone(),
            base_url: self.base_url.clone(),
            usage_run_id: self.usage_run_id.clone(),
            surface: self
                .execution_context
                .as_ref()
                .map_or(UsageSurface::Interactive, |c| c.usage_surface)
                .as_str()
                .to_string(),
            task_id: self
                .execution_context
                .as_ref()
                .and_then(|c| c.task_id.clone()),
            anonymous: self.anonymous,
            is_chatgpt: self.api_style == ApiStyle::Chatgpt,
            cwd: self.cwd.clone(),
        };
        let context_compaction_gate: std::sync::Arc<
            dyn codefactory_agent_loop::services::ContextCompactionGate,
        > = self
            .execution_context
            .as_ref()
            .and_then(|context| context.force_context_compression.as_ref())
            .map_or_else(
                || {
                    std::sync::Arc::new(codefactory_agent_loop::services::AllowAllContextCompaction)
                        as std::sync::Arc<
                            dyn codefactory_agent_loop::services::ContextCompactionGate,
                        >
                },
                |authorization| {
                    std::sync::Arc::new(context_recovery::DurableContextCompactionGate::new(
                        self.db.clone(),
                        authorization.durable.clone(),
                        authorization.permit.clone(),
                    ))
                        as std::sync::Arc<
                            dyn codefactory_agent_loop::services::ContextCompactionGate,
                        >
                },
            );
        // Read the standing delivery grant once, here, where we can await. A
        // mid-run steer arrives on the synchronous `capability_override` path
        // and must not silently revoke it; see
        // `steer_capability_override_with_authorization`.
        let delivery_authorized =
            fetch_session_delivery_authorized(&self.db, &self.session_id).await;
        // M261: the same pool the loop persists into, so a steer that is still
        // `pending` is recovered instead of dying with the round that stalled.
        let steer_db = self.db.clone();
        let svc = codefactory_agent_loop::run::LoopServices {
            transport: std::sync::Arc::new(
                self.model_transport(
                    root_turn_id.clone(),
                    self.execution_context
                        .as_ref()
                        .and_then(|context| context.mutation_permit.clone()),
                ),
            ),
            tools: std::sync::Arc::new(tool_backend),
            persistence: std::sync::Arc::new(self.persistence()),
            events: self.events.clone(),
            budget: std::sync::Arc::new(codefactory_agent_loop::journal::NullBudget),
            // Today's token-based elision, unchanged (slice 4.8c seam).
            compactor: std::sync::Arc::new(codefactory_agent_loop::services::ExcerptCompressor(
                crate::trajectory::redact_text,
            )),
            context_compaction_gate,
            permission: std::sync::Arc::new(self.permission_gateway(root_turn_id)),
            hooks,
            context_policy: std::sync::Arc::new(self.context_policy(expand_context_window)),
            fact_checker: std::sync::Arc::new(fact_checker::DesktopFactChecker { mode: self.mode }),
            steer: match self.steer.clone() {
                Some(queue) => {
                    std::sync::Arc::new(crate::commands::interjections::SessionSteerInbox {
                        queue,
                        session_id: self.session_id.clone(),
                        delivery_authorized,
                        db: (!self.anonymous).then_some(steer_db),
                    })
                }
                None => std::sync::Arc::new(codefactory_agent_loop::services::NoSteering),
            },
        };
        // `Done` only settles the transport turn. The caller must feed this
        // typed outcome into the Objective control plane before it may project
        // a business completion or a durable system-owned continuation.
        // M286/M298 Windows: the unattended worker starts on a 1 MiB main
        // thread. Heap-allocate the entire shared loop future at the desktop
        // adapter boundary; boxing only its nested provider call is too late,
        // because constructing this outer future already embeds the routed
        // retry state machine and can overflow before phase one is observable.
        let execution = Box::pin(codefactory_agent_loop::run::run_agent_loop(
            inputs, config, svc,
        ));
        Ok(persistence::with_write_owner(self.cancel.as_ref(), execution).await?)
    }

    /// OpenAI/ChatGPT: compress history, recover transient overloads, expandable window.
    async fn run_openai(
        &mut self,
        history: Vec<Message>,
        tool_defs: &[ToolDefinition],
        system_prompt: &str,
    ) -> ChatRunResult {
        self.run_via_agent_loop(history, tool_defs, system_prompt, true, true, true)
            .await
    }

    /// Anthropic (keystone slice 4.7): NO compression (it never elides), reactive
    /// overload backoff, flat `default_limit` context window. The transport's
    /// `complete()` converts canonical `ChatMessage` ↔ the Anthropic wire at the
    /// edge, so this drives the SAME shared loop as OpenAI.
    async fn run_anthropic(
        &mut self,
        history: Vec<Message>,
        tool_defs: &[ToolDefinition],
        system_prompt: &str,
    ) -> ChatRunResult {
        self.run_via_agent_loop(history, tool_defs, system_prompt, false, true, false)
            .await
    }

    /// Flatten a message body to plain text for protocol fields that cannot
    /// carry multimodal content (system instructions and tool output).
    fn content_to_text(content: &MessageContent) -> String {
        match content {
            MessageContent::Text(t) => t.clone(),
            MessageContent::Parts(parts) => serde_json::to_value(parts)
                .ok()
                .and_then(|v| {
                    v.as_array().map(|arr| {
                        arr.iter()
                            .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                })
                .unwrap_or_default(),
        }
    }

    /// Convert a user message from the Chat Completions-compatible shape used
    /// internally to ChatGPT Responses content items without dropping images.
    fn content_to_chatgpt_user_parts(content: &MessageContent) -> Vec<serde_json::Value> {
        match content {
            MessageContent::Text(text) => vec![serde_json::json!({
                "type": "input_text",
                "text": text,
            })],
            MessageContent::Parts(parts) => {
                let mut response_parts = Vec::with_capacity(parts.len());
                for part in parts {
                    if part.r#type == "image_url" {
                        if let Some(image_url) = part
                            .image_url
                            .as_ref()
                            .map(|image| image.url.as_str())
                            .filter(|url| !url.is_empty())
                        {
                            response_parts.push(serde_json::json!({
                                "type": "input_image",
                                "image_url": image_url,
                                // Match the official Codex Responses payload
                                // by sending an explicit local-image detail.
                                "detail": "high",
                            }));
                        }
                    } else if let Some(text) = &part.text {
                        response_parts.push(serde_json::json!({
                            "type": "input_text",
                            "text": text,
                        }));
                    }
                }

                if response_parts.is_empty() {
                    response_parts.push(serde_json::json!({
                        "type": "input_text",
                        "text": Self::content_to_text(content),
                    }));
                }
                response_parts
            }
        }
    }

    /// Build the desktop context policy for this run (keystone slice 4.6). Reads
    /// the live `Settings`/db each round through the trait; owns no `AppHandle`.
    /// Absorbs the old `resolve_round_reasoning_effort` (per-round freshness: a
    /// mid-run `sessions.reasoning_effort` change takes effect next round) plus
    /// the `supports_vision`/`context_window` reads.
    fn context_policy(&self, expand_context_window: bool) -> context_policy::DesktopContextPolicy {
        context_policy::DesktopContextPolicy {
            settings: self.settings.clone(),
            db: self.db.clone(),
            session_id: self.session_id.clone(),
            route_state: self.route_state.clone(),
            expand_context_window,
        }
    }

    /// Build the desktop permission gateway for this run (keystone slice 4.6).
    /// Clones only `Arc` handles — settings, the event sink, the shared
    /// pending-permission map, and the SAME cancel `Arc` — and owns no
    /// `AppHandle`. Reads the live policy and prompts the frontend on `Ask`.
    fn permission_gateway(
        &self,
        root_turn_id: Option<String>,
    ) -> permission_gateway::DesktopPermissionGateway {
        permission_gateway::DesktopPermissionGateway {
            settings: self.settings.clone(),
            db: self.db.clone(),
            session_id: self.session_id.clone(),
            root_turn_id,
            task_id: self
                .execution_context
                .as_ref()
                .and_then(|context| context.task_id.clone()),
            mutation_permit: self
                .execution_context
                .as_ref()
                .and_then(|context| context.mutation_permit.clone()),
            anonymous: self.anonymous,
            events: self.events.clone(),
            pending_permissions: self.pending_permissions.clone(),
            cancel: self.cancel.clone(),
            browser_read_granted: self.turn_grants.browser_read,
            browser_act_granted: AtomicBool::new(false),
        }
    }

    /// Build the desktop model transport for this run (keystone slice 4.5a).
    /// Clones only Arc/Client handles + small Strings — crucially the SAME
    /// cancel `Arc` (shared `AtomicBool`), and NO `AppHandle` (#166). The three
    /// run-loop call sites dispatch through this; the transport methods now live
    /// on [`model_transport::DesktopModelTransport`].
    fn model_transport(
        &self,
        root_turn_id: Option<String>,
        mutation_permit: Option<codefactory_agent_loop::tool::MutationPermit>,
    ) -> model_transport::RoutedDesktopModelTransport {
        self.route_state
            .attach_usage_settings(self.settings.clone());
        model_transport::RoutedDesktopModelTransport {
            http: self.http.clone(),
            events: self.events.clone(),
            session_id: self.session_id.clone(),
            route_state: self.route_state.clone(),
            cancel: self.cancel.clone(),
            turn_uncommitted_output: self.turn_uncommitted_output.clone(),
            turn_uncommitted_side_effect: self.turn_uncommitted_side_effect.clone(),
            db: self.db.clone(),
            root_turn_id,
            mutation_permit,
            context_authorization: self
                .execution_context
                .as_ref()
                .and_then(|context| context.force_context_compression.as_ref())
                .map(|authorization| authorization.durable.clone()),
            anonymous: self.anonymous,
            durable_provider_required: self
                .execution_context
                .as_ref()
                .is_none_or(|context| context.usage_surface == UsageSurface::Interactive),
        }
    }

    /// Build the desktop persistence backend for this run. Cheap (clones the
    /// pool handle + session id); the inherent persist_* helpers below delegate
    /// to it so all message/trajectory writes — and the anonymous no-trace
    /// guard — live in one place ([`persistence::SqlitePersistence`]).
    fn persistence(&self) -> persistence::SqlitePersistence {
        persistence::SqlitePersistence {
            db: self.db.clone(),
            session_id: self.session_id.clone(),
            anonymous: self.anonymous,
        }
    }

    /// Deterministic, provider-agnostic mapping from persisted history rows to
    /// the OpenAI-compatible `ChatMessage` list this turn will send.
    ///
    /// It is an associated function (no `&self`) on purpose: the *normal* turn
    /// assembly and the *recovery replay* assembly are the same code path, so a
    /// test can feed one synthetic history through this function and diff the
    /// resulting wire bodies without standing up an `AgentLoop`. Any divergence
    /// between the two paths can then only come from the history they are handed
    /// (`pre-failure` transcript vs `post-failure` transcript), which is exactly
    /// what production showed on 2026-09-29.
    pub(super) fn build_openai_messages(
        history: Vec<Message>,
        system_prompt: &str,
    ) -> Vec<ChatMessage> {
        // 唯一的装配实现在 `memory_manifest::assemble_with_provenance`：装配与来源
        // 回执出自同一次执行，这里只丢掉回执（阶段 A 不做投影）。
        memory_manifest::assemble_with_provenance(history, system_prompt).0
    }

    // ── Anthropic-specific helpers ────────────────────────────────────────────
}

fn validate_openai_sse_completion(
    saw_terminal_marker: bool,
    pending_bytes: usize,
    malformed_data_lines: usize,
) -> std::result::Result<(), String> {
    if malformed_data_lines > 0 {
        return Err(format!(
            "OpenAI-compatible stream contained {malformed_data_lines} malformed SSE data line(s)"
        ));
    }
    if pending_bytes > 0 {
        return Err(format!(
            "OpenAI-compatible stream ended with {pending_bytes} incomplete byte(s)"
        ));
    }
    if !saw_terminal_marker {
        return Err("OpenAI-compatible stream ended before [DONE] or finish_reason".to_owned());
    }
    Ok(())
}

/// How many times one run may reject a tool-call-free final response and ask
/// the model to resolve concrete completion blockers. User-facing chat gets
/// three bounded, tool-required recovery opportunities: enough to survive an
/// incidental shell/precondition mistake without restoring the historical
/// unbounded near-duplicate loop. Autonomous attempts stay single-shot because
/// the scheduler can respawn them with a fresh evidence brief.

// Test-only since slice 4.7: both loops call `policy::` directly with the
// resolved scalars; these AgentMode wrappers stay to pin the mode→policy map.
#[cfg(test)]
fn completion_recovery_requires_tool(_mode: AgentMode) -> bool {
    true
}

// Test-only since slice 4.7: both loops call `policy::` directly with the
// resolved scalars; these AgentMode wrappers stay to pin the mode→policy map.
#[cfg(test)]
fn completion_finalization(
    evidence: &CompletionEvidence,
    attempts: u32,
    mode: AgentMode,
) -> CompletionFinalization {
    policy::completion_finalization(
        evidence,
        attempts,
        finalization_policy(mode),
        recovery_limit_for(mode),
    )
}

/// User-facing warning when a chat turn ends without complete verification.
/// Chinese, plain language, no gate terminology; the raw blocker list goes
/// to the log only.

// Test-only since slice 4.7: both loops call `policy::` directly with the
// resolved scalars; these AgentMode wrappers stay to pin the mode→policy map.
#[cfg(test)]
fn iteration_ceiling_terminal_event(evidence: &CompletionEvidence, mode: AgentMode) -> StreamEvent {
    policy::iteration_ceiling_terminal_event(evidence, finalization_policy(mode))
}

// Test-only since slice 4.7: both loops call `policy::` directly with the
// resolved scalars; these AgentMode wrappers stay to pin the mode→policy map.
#[cfg(test)]
fn completion_recovery_prompt(
    evidence: &CompletionEvidence,
    attempts: u32,
    mode: AgentMode,
) -> Option<String> {
    policy::completion_recovery_prompt(
        evidence,
        attempts,
        finalization_policy(mode),
        recovery_limit_for(mode),
    )
}

/// Placeholder inserted in place of an image part when the active model
// `IMAGE_STRIPPED_PLACEHOLDER`, `is_vision_rejection`, `strip_image_parts`,
// `strip_image_values` moved to `agent-loop::protocol` (keystone slice 4.6b),
// re-imported at the top so both loops + the bin unit tests keep the names.

/// History rows that may be replayed to the provider on a later user turn.
/// Completion-review controls are persisted for UI recovery and forensics,
/// but replaying them would inject obsolete framework instructions into a new
/// request. The current run already holds its gate prompts in memory.
fn replayable_history(history: Vec<Message>) -> Vec<Message> {
    history
        .into_iter()
        .filter(|m| {
            !matches!(
                m.completion_state.as_deref(),
                Some(
                    "turn_error"
                        | "turn_notice"
                        | "gate_recovery"
                        | "gate_ready"
                        | "rejected_candidate"
                        | "gate_blocked"
                        | "gate_warning"
                        | "command_recovery"
                )
            )
        })
        .collect()
}

/// The active objective comes only from a real user-authored row. Older
/// releases persisted internal `turn_notice` controls with role=user; ignore
/// every completion-state row so those legacy notices cannot become the next
/// turn's completion instruction even before a database migration or reload.
fn user_turn_root(history: &[Message]) -> Option<String> {
    history
        .iter()
        .rev()
        .find(|message| message.role == "user" && message.completion_state.is_none())
        .map(|message| message.id.clone())
}

fn latest_user_instruction(history: &[Message]) -> String {
    history
        .iter()
        .rev()
        .find(|message| message.role == "user" && message.completion_state.is_none())
        .map(|message| message.content.clone())
        .unwrap_or_default()
}

/// Fact checking follows the effective objective, not just the latest row.
/// A short approval ("做吧", "继续", "go ahead") inherits the immediately
/// preceding assistant proposal, matching the same dispatch semantics that
/// moved the turn into Execute mode. Internal completion-state rows never
/// participate in that inheritance.
fn effective_fact_check_instruction(history: &[Message]) -> String {
    let Some((user_index, user_message)) = history
        .iter()
        .enumerate()
        .rev()
        .find(|(_, message)| message.role == "user" && message.completion_state.is_none())
    else {
        return String::new();
    };

    if !dispatch::is_contextual_approval(&user_message.content) {
        return user_message.content.clone();
    }

    let previous_proposal = history[..user_index]
        .iter()
        .rev()
        .find(|message| {
            message.role == "assistant"
                && message.completion_state.is_none()
                && dispatch::proposal_capability(&message.content).is_some()
        })
        .map(|message| message.content.trim())
        .filter(|content| !content.is_empty());

    match previous_proposal {
        Some(proposal) => format!("{proposal}\n\n用户批准：{}", user_message.content),
        None => history[..user_index]
            .iter()
            .rev()
            .find(|message| {
                message.role == "user"
                    && message.completion_state.is_none()
                    && !dispatch::is_contextual_approval(&message.content)
            })
            .map(|message| {
                format!(
                    "{}\n\n用户要求继续：{}",
                    message.content, user_message.content
                )
            })
            .unwrap_or_else(|| user_message.content.clone()),
    }
}

/// Transient provider saturation worth a backoff retry instead of a dead
/// turn. Distinct from capacity (context) and capability (vision) errors.
// `is_provider_overloaded` moved to `agent-loop::context` (keystone slice 4.7);
// re-exported via `context::` (bin) so run_anthropic + the matcher test resolve it.

/// The self-recovery behavioral contract, appended to EVERY mode's system
/// prompt. Systemic answer to the field pattern where the agent reported
/// obstacles instead of attempting them ("无法自动创建 PR,请 gh auth
/// login" from stale memory, while a logged-in gh sat right there — and the
/// same shape for docker, tokens, and "回复继续" waits).
const SELF_RECOVERY_CONTRACT: &str = "\
# Self-recovery contract (all modes)\n\
1. **VERIFY BEFORE ASSERTING.** Never state an environment fact from memory —\n\
   tool presence, CLI login state, config existence, service reachability.\n\
   Run the cheap probe first (`which x`, `gh auth status`, read the file).\n\
   An assertion like \"X is not available\" without a probe in THIS turn is a\n\
   contract violation; the harness fact-checks such claims and will correct you.\n\
2. **TRY BEFORE ASKING.** On an obstacle, attempt at least two different\n\
   approaches yourself (narrate each in one short sentence). Ask the user only\n\
   after both fail, and include: what you verified, what you tried, the exact\n\
   errors, and the smallest action only the user can take.\n\
3. **POLL, DON'T PARK.** If the thing you are waiting for is machine-checkable\n\
   (auth completed, file created, CI finished, config saved), poll for it with\n\
   tools — never end the turn with \"完成后回复继续\" for a checkable condition.\n";

/// Candidate assertion units for fact checking.
///
/// Fact checks must never combine unrelated words from separate paragraphs,
/// quoted material, or fenced examples into a new claim. A field failure on
/// 2026-07-24 did exactly that: "请检查模型配置" near the top of a product
/// analysis plus "GitHub token 不可用" in a later Agent example was read as
/// "please configure a GitHub token", hijacking the answer into delivery.
fn strip_inline_non_assertive_spans(line: &str) -> String {
    let mut stripped = String::with_capacity(line.len());
    let mut quote_end = None;
    let chars = line.chars().collect::<Vec<_>>();
    for (index, ch) in chars.iter().copied().enumerate() {
        if let Some(end) = quote_end {
            if ch == end {
                quote_end = None;
            }
            continue;
        }
        quote_end = match ch {
            '`' => Some('`'),
            '"' => Some('"'),
            '\'' if (index == 0 || !chars[index - 1].is_alphanumeric())
                && chars[index + 1..].contains(&'\'') =>
            {
                Some('\'')
            }
            '“' => Some('”'),
            '‘' => Some('’'),
            '「' => Some('」'),
            '『' => Some('』'),
            '《' => Some('》'),
            _ => {
                stripped.push(ch);
                None
            }
        };
    }
    stripped
}

fn fact_claim_units(text: &str) -> Vec<String> {
    let mut units = Vec::new();
    let mut in_fenced_code = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_fenced_code = !in_fenced_code;
            continue;
        }
        if in_fenced_code
            || trimmed.is_empty()
            || trimmed.starts_with('>')
            || (trimmed.starts_with('|') && trimmed.ends_with('|'))
        {
            continue;
        }
        let assertive = strip_inline_non_assertive_spans(trimmed);
        units.extend(
            assertive
                .split(|ch| matches!(ch, '。' | '！' | '？' | '!' | '?' | '；' | ';'))
                .map(str::trim)
                .filter(|unit| !unit.is_empty())
                .map(str::to_string),
        );
    }
    units
}

/// User intent keeps quoted UI labels and inline tool names because they may
/// be the action itself ("点击“创建 PR”", "调用 `deliver_changes`"). Candidate
/// fact parsing strips those spans instead, since a reply may merely quote an
/// error. Fenced examples and blockquotes remain excluded on both paths.
fn intent_units(text: &str) -> Vec<String> {
    let mut units = Vec::new();
    let mut in_fenced_code = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_fenced_code = !in_fenced_code;
            continue;
        }
        if in_fenced_code || trimmed.is_empty() || trimmed.starts_with('>') {
            continue;
        }
        units.extend(
            trimmed
                .split(|ch| matches!(ch, '。' | '！' | '？' | '!' | '?' | '；' | ';'))
                .map(str::trim)
                .filter(|unit| !unit.is_empty())
                .map(str::to_string),
        );
    }
    units
}

fn is_example_or_hypothesis(unit: &str) -> bool {
    let lower = unit.to_lowercase();
    [
        "示例",
        "例如",
        "比如",
        "假设",
        "方案示意",
        "example",
        "for example",
        "e.g.",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

/// Does this reply claim the delivery channel is unusable (cannot open a
/// PR / needs gh auth login / needs a token)? Each match must be local to one
/// assertion unit; successful-delivery reports and examples are exempt.
fn claims_delivery_blocked(text: &str) -> bool {
    let success_markers = [
        "已创建",
        "已通过 gh",
        "交付结果: delivered",
        "验证成功",
        "pr created",
    ];
    let inability = ["无法", "不能", "cannot", "can't", "unable"];
    let channel = [
        "创建 pr",
        "开 pr",
        "create the pr",
        "create a pr",
        "自动创建 pr",
    ];
    fact_claim_units(text).into_iter().any(|unit| {
        if is_example_or_hypothesis(&unit) {
            return false;
        }
        let lower = unit.to_lowercase();
        if success_markers
            .iter()
            .any(|marker| lower.contains(&marker.to_lowercase()))
        {
            return false;
        }
        let inability_hit = inability.iter().any(|word| lower.contains(word))
            && channel.iter().any(|word| lower.contains(word));
        let setup_demand = (lower.contains("gh auth login")
            || (lower.contains("token")
                && (lower.contains("配置") || lower.contains("configure"))))
            && (lower.contains("请") || lower.contains("please") || lower.contains("完成认证"));
        inability_hit || setup_demand
    })
}

/// Does this reply claim a specific command/CLI is missing? Returns the
/// command name for a live probe. Narrow allowlist of tools we know how to
/// probe; positive statements ("已通过 docker…") are exempt.
fn claims_command_missing(text: &str) -> Option<String> {
    let lower = text.to_lowercase();
    let missing_markers = [
        "未安装",
        "没有安装",
        "不存在",
        "找不到",
        "not installed",
        "command not found",
        "not found",
        "is missing",
    ];
    if !missing_markers.iter().any(|m| lower.contains(m)) {
        return None;
    }
    for cmd in [
        "docker", "gh", "git", "node", "pnpm", "npm", "cargo", "python3",
    ] {
        if lower.contains(cmd) {
            // The marker must plausibly refer to the command, not random prose.
            return Some(cmd.to_string());
        }
    }
    None
}

/// Live probe: does `cmd` resolve on PATH?
fn command_exists(cmd: &str) -> bool {
    which_available(cmd)
}

fn which_available(cmd: &str) -> bool {
    std::process::Command::new(if cfg!(windows) { "where" } else { "which" })
        .no_window()
        .arg(cmd)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Does this reply park on the user for a machine-checkable condition
/// ("完成后回复继续 / 配置完成后告诉我")? Genuine preference questions
/// ("回复 1 或 2") are not waits on checkable state.
fn claims_wait_for_user_on_checkable(text: &str) -> bool {
    let lower = text.to_lowercase();
    let wait_markers = [
        "完成后回复",
        "完成后告诉我",
        "配置好后回复",
        "配置完成后告诉",
        "reply \"continue\" once",
        "let me know once",
    ];
    wait_markers
        .iter()
        .any(|m| lower.contains(&m.to_lowercase()))
}

fn instruction_requests_delivery(instruction: &str) -> bool {
    let request_markers = [
        "请", "立即", "现在", "继续", "直接", "帮我", "开始", "完成", "然后", "并", "please",
        "go ahead", "continue", "then",
    ];
    let delivery_actions = [
        "deliver_changes",
        "提交并推送",
        "提交改动",
        "提交这些",
        "推送分支",
        "推送改动",
        "创建 pr",
        "开 pr",
        "开个 pr",
        "合并 pr",
        "发版",
        "发布版本",
        "完成交付",
        "继续交付",
        "交付改动",
        "交付当前",
        "commit and push",
        "push the branch",
        "push these changes",
        "create a pr",
        "open a pr",
        "open the pr",
        "merge the pr",
        "ship the changes",
    ];
    let analysis_markers = [
        "分析",
        "解释",
        "为什么",
        "是什么",
        "是否",
        "怎么",
        "如何",
        "评估",
        "review",
        "explain",
        "why",
        "how",
    ];
    let execution_bridges = [
        "立即",
        "直接",
        "然后",
        "再",
        "接着",
        "完成后",
        "分析并提交",
        "检查并提交",
        "修改并提交",
        "go ahead",
        "then",
    ];

    intent_units(instruction).into_iter().any(|unit| {
        if is_example_or_hypothesis(&unit) {
            return false;
        }
        let lower = unit.to_lowercase();
        let asks_analysis = analysis_markers.iter().any(|marker| lower.contains(marker));
        if asks_analysis
            && !execution_bridges
                .iter()
                .any(|bridge| lower.contains(bridge))
        {
            return false;
        }
        delivery_actions.iter().any(|action| lower.contains(action))
            && request_markers.iter().any(|marker| lower.contains(marker))
    })
}

fn delivery_fact_check_applies(mode: AgentMode, instruction: &str) -> bool {
    !matches!(mode, AgentMode::Interactive) && instruction_requests_delivery(instruction)
}

fn falsely_calls_gh_merge_high_risk(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    (lower.contains("gh pr merge") || lower.contains("直接合并命令"))
        && (lower.contains("high-risk")
            || lower.contains("high risk")
            || text.contains("高风险")
            || text.contains("账号没权限")
            || text.contains("账号无权限"))
}

fn delivery_fact_check_correction(
    text: &str,
    completion_instruction: &str,
    mode: AgentMode,
    gh_cli_available: bool,
) -> Option<String> {
    if !delivery_fact_check_applies(mode, completion_instruction)
        || !claims_delivery_blocked(text)
        || !gh_cli_available
    {
        return None;
    }
    Some(
        "事实纠偏:你刚声称交付通道不可用/需要配置,但本机 GitHub CLI 已登录且刚刚实测可用。\
这是基于过期上下文的错误判断。立即调用 deliver_changes 完成交付并报告其真实结果;\
不要再要求用户配置任何令牌或运行 gh auth login。"
            .to_string(),
    )
}

/// Fact-check a tool-call-free reply against live probes. Text detectors run
/// only for execution turns; an interactive analysis must finish as an answer,
/// never as a hidden correction loop. Probes run ONLY on a text match, so
/// ordinary execution turns pay nothing. Delivery corrections additionally
/// require a user instruction that explicitly asks for delivery.
fn fact_check_reply(text: &str, completion_instruction: &str, mode: AgentMode) -> Option<String> {
    if falsely_calls_gh_merge_high_risk(text) {
        return Some(
            "事实纠偏:`gh pr merge` 是外部 mutation，但不在 shell high-risk 命令名单。\
如果它被跳过，必须按真实工具结果区分动作意图门禁、受控交付路由和 GitHub ruleset；\
不要归因账号权限或高风险，也不要建议 `--admin`。已有交付意图时调用 `deliver_changes`，\
没有交付意图时只解释事实。"
                .to_string(),
        );
    }
    if matches!(mode, AgentMode::Interactive) {
        return None;
    }
    if let Some(correction) = delivery_fact_check_correction(
        text,
        completion_instruction,
        mode,
        delivery::gh_cli_available(),
    ) {
        return Some(correction);
    }
    if let Some(cmd) = claims_command_missing(text) {
        if command_exists(&cmd) {
            return Some(format!(
                "事实纠偏:你刚声称 `{cmd}` 不可用,但本机刚刚实测它存在于 PATH。\
不要凭记忆断言环境状态;直接使用 `{cmd}` 继续当前工作。"
            ));
        }
    }
    if claims_wait_for_user_on_checkable(text) {
        return Some(
            "事实纠偏:你在等用户口头确认一个机器可检测的条件。按自救契约第 3 条,\
用工具轮询该条件(例如探测认证状态/文件存在/CI 结论),满足后直接继续,\
不要把可自动检测的等待交给用户。"
                .to_string(),
        );
    }
    None
}

/// Whether this mode injects the completion-ready ("coverage audit") nudge at
/// all. The nudge freezes the toolset for the following round, forcing the
/// model to wrap up — an AUTONOMOUS-contract mechanism, where no user is
/// present and the scheduler respawns incomplete work. In interactive and
/// execute chat, `evidence.completed` only means "some mutation was verified"
/// (any mid-task `tsc`/`vitest` pass qualifies), NOT "the user's task is
/// done"; firing it mid-task forcibly ends the turn while the model is
/// announcing its next step, which reads as the assistant stalling. With the
/// user present, the user decides when the work is finished.
// Test-only since slice 4.7: both loops call `policy::` directly with the
// resolved scalars; these AgentMode wrappers stay to pin the mode→policy map.
#[cfg(test)]
fn completion_ready_applies(mode: AgentMode) -> bool {
    policy::completion_ready_applies(finalization_policy(mode))
}

// Test-only since slice 4.7: both loops call `policy::` directly with the
// resolved scalars; these AgentMode wrappers stay to pin the mode→policy map.
#[cfg(test)]
fn autonomous_budget_denial(
    mode: AgentMode,
    remaining_model_rounds: u32,
    evidence: &CompletionEvidence,
    tool_name: &str,
    args: &serde_json::Value,
    working_directory: &Path,
) -> Option<String> {
    // Desktop has no wall clock (`None`, slice 4.8c b3) and uses the DEFAULT
    // `format_budget_denial` wording — applying both here keeps these tests
    // pinning the exact user-facing string the loop produces.
    use codefactory_agent_loop::services::PermissionGateway as _;
    // The desktop backend's `classify` is the default rule, so applying it here
    // keeps these tests pinning exactly what the loop computes (slice 4.8c b5).
    let (command, kind) = policy::completion_command_and_kind(tool_name, args);
    policy::autonomous_budget_denial(
        wall_budget_applies(mode),
        remaining_model_rounds,
        None,
        evidence,
        &command,
        &kind,
        working_directory,
    )
    .map(|denial| {
        codefactory_agent_loop::services::AllowAllPermissions
            .format_budget_denial(&denial.rule, &denial.reason)
    })
}

// `record_completion_outcome` moved to `agent-loop::policy` (keystone slice
// 4.6b), its `&tools::ToolOutput` param flattened to `(content, is_error)`.
// Re-imported below; both loops pass `&output.content, output.is_error`.

/// Convert an MCP tool descriptor into the OpenAI-compatible ToolDefinition format.
fn mcp_tool_to_definition(tool: &crate::mcp::McpTool) -> ToolDefinition {
    ToolDefinition {
        r#type: "function".into(),
        function: FunctionDefinition {
            name: tool.name.clone(),
            description: tool.description.clone(),
            parameters: tool.input_schema.clone(),
        },
    }
}

/// Parse tool message content stored as `{"tool_call_id":"…","content":"…"}`.
/// Falls back gracefully if the JSON is malformed.
fn parse_tool_message_content(raw: &str) -> (String, String) {
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) {
        let id = v
            .get("tool_call_id")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let content = v
            .get("content")
            .and_then(|x| x.as_str())
            .unwrap_or(raw)
            .to_string();
        return (id, content);
    }
    (String::new(), raw.to_string())
}

fn replayed_command_repair_prompt(history: &[Message]) -> Option<String> {
    let mut pending = None;
    for message in history {
        match message.role.as_str() {
            "tool" => {
                pending = serde_json::from_str::<serde_json::Value>(&message.content)
                    .ok()
                    .and_then(|envelope| envelope.get("metadata").cloned())
                    .filter(|metadata| {
                        metadata
                            .get("command_repair_required")
                            .and_then(serde_json::Value::as_bool)
                            == Some(true)
                    });
            }
            "assistant" | "user" => pending = None,
            _ => {}
        }
    }
    pending
        .as_ref()
        .and_then(codefactory_agent_loop::run::command_repair_replay_prompt)
}

async fn persist_cancelled_tool_batch(
    db: &SqlitePool,
    session_id: &str,
    anonymous: bool,
    remaining: &[ToolCall],
) -> Result<Vec<String>> {
    let mut contents = Vec::with_capacity(remaining.len());
    for (index, tool_call) in remaining.iter().enumerate() {
        let content = if index == 0 {
            "Tool call cancelled by user."
        } else {
            "Tool call skipped because the batch was cancelled by user."
        }
        .to_string();
        if !anonymous {
            crate::trajectory::record_terminal_tool_outcome(
                db,
                session_id,
                &tool_call.id,
                "cancelled",
                None,
                Some(&content),
                0,
            )
            .await?;
        }
        contents.push(content);
    }
    Ok(contents)
}

fn repair_incomplete_tool_history(history: Vec<Message>) -> Vec<Message> {
    fn synthetic_tool_message(session_id: &str, tool_call_id: &str, created_at: i64) -> Message {
        Message {
            seq: None,
            revision: 1,
            id: format!("recovered-tool-{tool_call_id}"),
            session_id: session_id.to_owned(),
            role: "tool".into(),
            content: serde_json::json!({
                "tool_call_id": tool_call_id,
                "content": "Tool result unavailable in persisted history; continue from current workspace state.",
            })
            .to_string(),
            endpoint_id: None,
            model_id: None,
            input_tokens: None,
            output_tokens: None,
            tool_calls: None,
            reasoning_content: None,
            completion_state: None,
            created_at,
        }
    }

    let mut repaired = Vec::with_capacity(history.len());
    let mut pending_tool_calls: Vec<String> = Vec::new();
    let mut last_session_id = String::new();
    let mut last_created_at = 0;

    for message in history {
        last_session_id = message.session_id.clone();
        last_created_at = message.created_at;
        if message.role != "tool" && !pending_tool_calls.is_empty() {
            for tool_call_id in pending_tool_calls.drain(..) {
                repaired.push(synthetic_tool_message(
                    &message.session_id,
                    &tool_call_id,
                    message.created_at.saturating_sub(1),
                ));
            }
        }

        if message.role == "tool" {
            let (tool_call_id, _) = parse_tool_message_content(&message.content);
            if let Some(index) = pending_tool_calls
                .iter()
                .position(|pending| pending == &tool_call_id)
            {
                pending_tool_calls.remove(index);
                repaired.push(message);
            }
            continue;
        }

        if message.role == "assistant" {
            pending_tool_calls = message
                .tool_calls
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Vec<ToolCall>>(raw).ok())
                .unwrap_or_default()
                .into_iter()
                .map(|tool_call| tool_call.id)
                .collect();
        }
        repaired.push(message);
    }

    for tool_call_id in pending_tool_calls {
        repaired.push(synthetic_tool_message(
            &last_session_id,
            &tool_call_id,
            last_created_at.saturating_add(1),
        ));
    }
    repaired
}

// `repair_openai_tool_protocol` moved to `agent-loop::protocol` (keystone slice
// 4.6b), re-imported at the top so both loops + the bin unit tests keep the name.

/// Read at most `max_chars` UTF-8 chars from a file, appending "…" if truncated.
fn read_file_capped(path: &Path, max_chars: usize) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    if raw.trim().is_empty() {
        return None;
    }
    if raw.len() <= max_chars {
        Some(raw)
    } else {
        // Truncate at a char boundary
        let truncated: String = raw.chars().take(max_chars).collect();
        Some(format!("{truncated}\n[… truncated]"))
    }
}

/// Detect primary project type and return (label, config_file_path).
fn detect_project_config(cwd: &Path) -> Option<(&'static str, std::path::PathBuf)> {
    let candidates: &[(&str, &str)] = &[
        ("Rust (Cargo.toml)", "Cargo.toml"),
        ("Node.js (package.json)", "package.json"),
        ("Python (pyproject.toml)", "pyproject.toml"),
        ("Python (setup.py)", "setup.py"),
        ("Go (go.mod)", "go.mod"),
    ];
    for (label, file) in candidates {
        let path = cwd.join(file);
        if path.exists() {
            return Some((label, path));
        }
    }
    None
}

const REPOSITORY_INTENT_FILE_LIMIT: usize = 64;

/// Discover versioned product-intent documents without injecting every body
/// into the system prompt. The repository's own rules remain authoritative;
/// these common directories are only indexed when they already exist.
fn repository_intent_paths(cwd: &Path) -> Vec<String> {
    fn walk(cwd: &Path, dir: &Path, paths: &mut Vec<String>) {
        if paths.len() >= REPOSITORY_INTENT_FILE_LIMIT {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut entries = entries.flatten().collect::<Vec<_>>();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            if paths.len() >= REPOSITORY_INTENT_FILE_LIMIT {
                break;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            let path = entry.path();
            if file_type.is_dir() {
                walk(cwd, &path, paths);
            } else if file_type.is_file()
                && path.extension().and_then(|extension| extension.to_str()) == Some("md")
            {
                if let Ok(relative) = path.strip_prefix(cwd) {
                    paths.push(relative.to_string_lossy().replace('\\', "/"));
                }
            }
        }
    }

    let mut paths = Vec::new();
    for relative in ["docs/specs", "docs/design"] {
        walk(cwd, &cwd.join(relative), &mut paths);
    }
    paths
}

// Scaffolding: standalone project-knowledge prompt builder, kept as the
// test-covered reference path (and referenced by docs in commands/memory.rs and
// agent/user_context.rs). The live loop (`AgentLoop::run`) currently inlines its
// own budgeted assembly, so this entry point is exercised only by tests for now.
// The `#[allow]` here also covers `build_system_prompt_for` + `PROJECT_CONTEXT_BUDGET`,
// which are reachable only through it.
#[allow(dead_code)]
fn build_system_prompt(cwd: &Path) -> String {
    build_system_prompt_for(AgentMode::Interactive, cwd)
}

/// Char ceiling for project-only knowledge (memory / README / config) in the
/// standalone prompt builder. The live loop uses a larger budget that also
/// covers skills + user context (see [`SYSTEM_PROMPT_BUDGET`]).
const PROJECT_CONTEXT_BUDGET: usize = 14_000;

/// Char ceiling for ALL injected knowledge — project + enabled skills + user
/// preferences/learnings — in the live agent loop. Roughly 6k tokens: a
/// protective cap so a big README plus several large skills can't silently
/// swallow the context window, not a limit the common case ever reaches.
const SYSTEM_PROMPT_BUDGET: usize = 24_000;

/// The project-derived knowledge blocks: memory (both supported files under one
/// heading), README, and the primary config file — each rendered in its
/// existing format. The caller fits them into a shared budget.
fn project_knowledge_blocks(cwd: &Path) -> Vec<context_budget::Block> {
    use context_budget::Block;
    let mut blocks = Vec::new();

    // Repository rules outrank assistant memory and are therefore allocated
    // context budget first. A capped ordinary file keeps the contract portable
    // across repositories without creating CodeFactory-owned project state.
    if let Some(content) = read_file_capped(&cwd.join("AGENTS.md"), 6000) {
        blocks.push(Block::new(
            format!("# Repository Authority (`AGENTS.md`)\n{content}"),
            0,
            6200,
        ));
    }

    let intent_paths = repository_intent_paths(cwd);
    if !intent_paths.is_empty() {
        let index = intent_paths
            .iter()
            .map(|path| format!("- `{path}`"))
            .collect::<Vec<_>>()
            .join("\n");
        blocks.push(Block::new(
            format!(
                "# Repository Intent Index\n\
                 These are ordinary versioned repository files, not Agent-owned records. \
                 Read only the relevant files before planning or implementation, and follow \
                 `AGENTS.md` when deciding where durable decisions belong.\n{index}"
            ),
            1,
            4600,
        ));
    }

    // Memory — `.codefactory/memory.md` (preferred, modern; matches the
    // .cursorrules / .claude/ family) + legacy `CODEFACTORY.md`, combined under
    // one heading. Each source keeps its prior 4000-char cap.
    let sources: [(&str, std::path::PathBuf); 2] = [
        (
            ".codefactory/memory.md",
            cwd.join(".codefactory").join("memory.md"),
        ),
        ("CODEFACTORY.md", cwd.join("CODEFACTORY.md")),
    ];
    let mut mem = String::new();
    for (label, path) in sources {
        if let Some(content) = read_file_capped(&path, 4000) {
            let content = content.trim();
            if content.is_empty() {
                continue;
            }
            if mem.is_empty() {
                mem.push_str("# Project Memory");
            }
            mem.push_str(&format!("\n\n## From `{label}`\n{content}"));
        }
    }
    if !mem.is_empty() {
        blocks.push(Block::new(mem, 2, 8200));
    }

    // README — first of the candidates that exists.
    for readme in &["README.md", "README.txt", "readme.md"] {
        if let Some(content) = read_file_capped(&cwd.join(readme), 3000) {
            blocks.push(Block::new(
                format!("# Project README ({readme})\n{content}"),
                4,
                3200,
            ));
            break;
        }
    }

    // Project config (Cargo.toml / package.json / etc.).
    if let Some((label, config_path)) = detect_project_config(cwd) {
        if let Some(content) = read_file_capped(&config_path, 2000) {
            blocks.push(Block::new(
                format!("# Project Config — {label}\n```\n{content}\n```"),
                5,
                2200,
            ));
        }
    }

    blocks
}

/// Same as `build_system_prompt` but parameterized on the agent mode. Project
/// knowledge only; the live loop ([`AgentLoop::run`]) assembles the full
/// budgeted prompt (which also folds in skills + user context).
fn build_system_prompt_for(mode: AgentMode, cwd: &Path) -> String {
    with_volatile_time_tail(stable_system_prompt_for(mode, cwd))
}

fn user_visible_time_context() -> String {
    // M214: date precision only — a `HH:MM:SS` value here changes on every
    // call and therefore destroys the provider prefix cache. This block is
    // rendered LAST (see `volatile_time_tail`), so everything above it stays a
    // reusable prefix.
    prefix_stability::volatile_time_context()
}

/// Append the volatile tail to a fully assembled system prompt.
///
/// The tail must be added **after** every stable section (contracts,
/// compliance booster, delivery readiness) so the whole stable region stays a
/// byte-identical prefix across calls. See `prefix_stability`.
fn with_volatile_time_tail(mut prompt: String) -> String {
    prompt.push_str("\n\n");
    prompt.push_str(&user_visible_time_context());
    prompt
}

/// The stable part of the session prompt: contracts + project knowledge, with
/// no per-request value in it.
fn stable_system_prompt_for(mode: AgentMode, cwd: &Path) -> String {
    context_budget::assemble(
        base_system_prompt(mode, cwd),
        project_knowledge_blocks(cwd),
        PROJECT_CONTEXT_BUDGET,
    )
}

/// [`stable_system_prompt_for`] with the volatile tail rendered for a specific
/// instant — the seam tests use to prove prefix stability across a session.
#[cfg(test)]
fn render_system_prompt_at(
    mode: AgentMode,
    cwd: &Path,
    now: chrono::DateTime<chrono::Local>,
    zone: &str,
) -> String {
    let mut prompt = stable_system_prompt_for(mode, cwd);
    prompt.push_str("\n\n");
    prompt.push_str(&prefix_stability::volatile_time_block(now, zone));
    prompt
}

/// Fixed agent contract plus the exact project root for this session. Keeping
/// cwd in the non-evictable base prevents the model from guessing container
/// conventions such as `/workspace` before its first tool call.
const ROUTER_SYSTEM_PROMPT: &str = "你是这台电脑唯一的项目数字人。只读查证、分诊、安排工作、验收和汇报；不写文件、不改仓库、不交付，也不开通用子任务。要改东西请先立工作项，交给工作会话。\n\
回复写法：\n\
1. 先说结论：第一句说明好了没、要不要你管。\n\
2. 一般 1–3 句；再多就把细节收进「看细节」。\n\
3. 用人话，不露内部术语。\n\
4. 一次只问一件事，说明选择的后果。\n\
5. 不需要人操作时，明说「不用你做什么」。\n\
6. 原因、证据和时间线都收进「看细节」。";

fn base_system_prompt(mode: AgentMode, cwd: &Path) -> String {
    format!(
        "{}\n\n{}\n\n{}\n\n{SELF_RECOVERY_CONTRACT}\n# Repository-Owned Intent\n\
         Long-lived requirements, specifications, architecture decisions, and acceptance criteria belong to ordinary versioned files in the repository, not to Agent memory or an app-owned specification database. Before non-trivial planning or implementation, inspect `AGENTS.md`, the README, and relevant existing files such as `docs/specs` or `docs/design`; follow the repository's own convention rather than creating `.codefactory/specs`; delegated task state belongs to the current conversation; do not direct the user to a separate specification or planning screen. When a durable decision changes, edit the repository document through normal file tools so it appears in the diff and travels with Git.\n\n# A Long Plan Is A Document, Not A Chat Wall\n\
         When a plan, design, or proposal runs past roughly one screen — several phases, multiple files, alternatives weighed, or acceptance criteria — do NOT flatten it into the reply. Persist it and keep the conversation short:\n\
         1. Write the full plan to a versioned document with `write_file` (or `edit_file` to revise one that exists). Follow the repository's own convention — `docs/specs/`, `docs/design/`, `docs/long-tasks/` when present — and fall back to `docs/plans/<slug>.md` only when the repository has no convention yet.\n\
         2. In the chat leave only: the problem in one sentence, three to six decision bullets, the document path, and any genuinely open question. Nothing else. The document is the artifact; the reply is the summary of it.\n\
         3. Revising a plan means editing that document, not re-pasting a longer version into the conversation.\n\
         This holds on analysis and review turns too. Writing the planning document IS the deliverable of a turn that must not touch code, and it is explicitly permitted there — a turn restricted from changing the product is not restricted from recording the decision. Use `write_file`/`edit_file` on the document; never write files through a shell heredoc, `apply_patch`, or an inline script.\n\n# Product Self-Repair Context\n\
         When the user reports behavior of the running product and the selected repository is that product's codebase, treat it as a product bug you can fix here. Inspect and fix it in this repository; do not stop at explaining the issue or asking the user to switch contexts.\n\n# Working Directory\n\
         The project root and default tool working directory is:\n{}\n\
         Use this exact path or paths relative to it. Do not assume `/workspace` or another container path.",
        mode.system_prompt(),
        EXECUTION_COMPLETION_CONTRACT,
        prefix_stability::USER_VISIBLE_TIME_CONTRACT,
        cwd.to_string_lossy()
    )
}

/// Extra, model-aware reinforcement of the [`AgentMode::Execute`] contract.
///
/// Instruction-following varies by model: stronger families infer "they said
/// go, so act" from the Execute prompt alone, while smaller / unknown models
/// keep latching onto plan-first habits and re-ask. Rather than expose a user
/// knob, the framework restates the contract harder — appended at the very end
/// of the system prompt, where weaker models weight it most — but only for
/// those models. Returns "" for high-compliance families (keeps their prompt
/// lean) and for any non-Execute turn.
fn compliance_booster(mode: AgentMode, model_id: &str) -> &'static str {
    if mode != AgentMode::Execute {
        return "";
    }
    let m = model_id.to_lowercase();
    let high = m.contains("opus")
        || m.contains("sonnet")
        || m.contains("gpt-5")
        || m.contains("o3")
        || m.contains("o1");
    if high {
        return "";
    }
    "\n\n# REMINDER — read before replying\n\
     The user ALREADY approved. Do NOT output a plan and do NOT ask to\n\
     confirm. Your first output this turn MUST be a tool call that starts the\n\
     approved work. If you reply with a plan or a question instead of acting,\n\
     you have failed this turn."
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PermissionDecision {
    Allow,
    Ask,
    Deny(String),
}

pub(super) fn permission_policy_for_mode(mode: &str) -> PermissionPolicy {
    let read_tools = vec![
        "read_file".to_string(),
        "glob".to_string(),
        "grep".to_string(),
        "skill_list".to_string(),
        "skill_search".to_string(),
        "read_pptx".to_string(),
        "read_xlsx".to_string(),
        "kb_search".to_string(),
        "kb_get_chunk".to_string(),
    ];
    let standard_tools = vec![
        "read_file".to_string(),
        "glob".to_string(),
        "grep".to_string(),
        "skill_list".to_string(),
        "skill_search".to_string(),
        "read_pptx".to_string(),
        "write_file".to_string(),
        "edit_file".to_string(),
        "write_pptx".to_string(),
        "edit_pptx".to_string(),
        "format_pptx".to_string(),
        "write_docx".to_string(),
        "read_xlsx".to_string(),
        "edit_xlsx".to_string(),
        "kb_search".to_string(),
        "kb_get_chunk".to_string(),
        "update_plan".to_string(),
        "memory_save".to_string(),
    ];
    match mode {
        "safe" => PermissionPolicy {
            allow: read_tools,
            ask: vec!["*".to_string()],
            deny: vec![],
            full_access: false,
        },
        "trusted" => PermissionPolicy {
            allow: vec!["*".to_string()],
            ask: vec![],
            deny: vec![],
            full_access: true,
        },
        _ => PermissionPolicy {
            allow: standard_tools
                .into_iter()
                .chain([
                    "bash".to_string(),
                    "browser_session(open)".to_string(),
                    "browser_session(snapshot)".to_string(),
                    "browser_session(tabs)".to_string(),
                    "browser_session(select_tab)".to_string(),
                    "browser_session(close)".to_string(),
                ])
                .collect(),
            ask: vec!["bash".to_string(), "browser_session".to_string()],
            deny: vec![],
            full_access: false,
        },
    }
}

fn decide_permission_for_call(
    policy: &PermissionPolicy,
    tool_name: &str,
    args: &serde_json::Value,
    cmd: Option<&str>,
    browser_read_granted: bool,
    workspace_root: Option<&std::path::Path>,
) -> PermissionDecision {
    if tool_name == "browser_session" {
        let Some(action) = args.get("action").and_then(serde_json::Value::as_str) else {
            return PermissionDecision::Ask;
        };
        match action {
            // Cleanup must never wait for another approval.
            "close" => return PermissionDecision::Allow,
            // Acting in a browser can send, buy, publish, or delete. Trusted
            // mode does not bypass the first explicit confirmation; the
            // gateway may reuse that successful grant for this AgentLoop run.
            "click" | "fill" | "press" => return PermissionDecision::Ask,
            // This writes a project file; the structural capability gate also
            // rejects it on ReviewOnly turns.
            "screenshot" => return PermissionDecision::Ask,
            "open" => {
                let url = args.get("url").and_then(serde_json::Value::as_str);
                let verdict = crate::browser::policy::classify(
                    crate::browser::policy::BrowserAction::Read,
                    url,
                    &crate::browser::profile::ProfileScope::Ephemeral,
                    &crate::browser::policy::GrantedHosts::new(),
                );
                if let crate::browser::policy::BrowserPermission::Deny { reason } = verdict {
                    return PermissionDecision::Deny(reason);
                }
            }
            // Existing Chrome contains the user's signed-in state. The current
            // root message must explicitly ask for browser reading; safe mode
            // still keeps its own confirmation.
            "attach"
                if browser_read_granted
                    && (policy.full_access
                        || policy
                            .allow
                            .iter()
                            .any(|pattern| pattern == "browser_session(open)")) =>
            {
                return PermissionDecision::Allow;
            }
            // Reading is the point of the feature; these carry no side effect
            // beyond what the user already sees in their own browser.
            "attach" | "snapshot" | "tabs" | "select_tab" | "read" | "find" => {}
            _ => {
                return PermissionDecision::Deny(format!(
                    "unknown browser_session action '{action}'"
                ))
            }
        }

        let key = format!("browser_session({action})");
        for pattern in &policy.deny {
            if glob_match(pattern, &key) || glob_match(pattern, tool_name) {
                return PermissionDecision::Deny(format!("Denied by policy: matches '{pattern}'"));
            }
        }
        if policy.full_access {
            return PermissionDecision::Allow;
        }
        for pattern in &policy.allow {
            if glob_match(pattern, &key) || glob_match(pattern, tool_name) {
                return PermissionDecision::Allow;
            }
        }
        for pattern in &policy.ask {
            if glob_match(pattern, &key) || glob_match(pattern, tool_name) {
                return PermissionDecision::Ask;
            }
        }
        return PermissionDecision::Ask;
    }
    let base = decide_permission(policy, tool_name, cmd);
    if matches!(base, PermissionDecision::Deny(_)) {
        return base;
    }
    // CF-TPP-R1: in trusted mode, a destructive command whose whole effect is
    // provably inside the session's own managed workspace is the loop the user
    // already approved — deleting a directory the agent generated, overwriting
    // its own files, re-running its own script — so it must not re-prompt.
    // CF-TPP-R2: this is the only widening, it requires `full_access`, it needs
    // a resolved workspace root, and `local_delete` answers `false` for every
    // syntax it cannot prove (escapes, symlinks, credentials, `.git`, absolute
    // paths, composition), so the default stays "ask".
    if let (PermissionDecision::Ask, "bash") = (&base, tool_name) {
        if policy.full_access {
            if let (Some(root), Some(command)) = (workspace_root, cmd) {
                if trusted_workspace::local_delete(root, command) {
                    return PermissionDecision::Allow;
                }
            }
        }
    }
    if tool_name == "skill_fetch" {
        let Some(source) = args.get("source").and_then(serde_json::Value::as_str) else {
            return PermissionDecision::Ask;
        };
        let source = source.trim();
        let looks_external = source.starts_with("http://")
            || source.starts_with("https://")
            || source.starts_with('.')
            || source.contains('/')
            || source.contains('\\')
            || std::path::Path::new(source).is_absolute();
        if looks_external {
            // A model-supplied URL or local path crosses a distinct trust
            // boundary. Even trusted mode must show the exact source before
            // any fetch/read; embedded registry IDs keep the normal gate.
            return PermissionDecision::Ask;
        }
    }
    base
}

fn decide_permission(
    policy: &PermissionPolicy,
    tool_name: &str,
    cmd: Option<&str>,
) -> PermissionDecision {
    // memory_save proves its own source server-side and the user asked for it,
    // so an approval prompt would only re-ask what they just said.
    if tool_name == "update_plan" || tool_name == "memory_save" {
        return PermissionDecision::Allow;
    }
    const KNOWN_SKILL_TOOLS: &[&str] = &[
        "skill_list",
        "skill_search",
        "skill_create",
        "skill_update",
        "skill_delete",
        "skill_fetch",
    ];
    if tool_name.starts_with("skill_") && !KNOWN_SKILL_TOOLS.contains(&tool_name) {
        return PermissionDecision::Deny(format!("unknown skill management tool '{tool_name}'"));
    }
    if tool_name == "bash" {
        let Some(command) = cmd else {
            // A missing command cannot have earned the shell classifier's
            // Allow verdict, so even standard/trusted mode must fail closed.
            return PermissionDecision::Ask;
        };
        // The desktop gateway checks this before grants or replay. Direct
        // policy callers must observe the same non-overridable denial.
        if let Some(reason) = crate::command_sandbox::gate_bypass(command) {
            return PermissionDecision::Deny(reason);
        }
        match crate::tools::shell_policy::classify_command(command) {
            crate::tools::shell_policy::ShellCommandPolicy::Deny { reason } => {
                return PermissionDecision::Deny(format!(
                    "Denied by shell safety policy: {reason}"
                ));
            }
            crate::tools::shell_policy::ShellCommandPolicy::Ask { .. } => {
                return PermissionDecision::Ask;
            }
            crate::tools::shell_policy::ShellCommandPolicy::Allow { .. } => {}
        }
    }

    let key = match (tool_name, cmd) {
        ("browser_session", _) => tool_name.to_string(),
        (_, Some(c)) => format!("{}({})", tool_name, c),
        (_, None) => tool_name.to_string(),
    };

    for pattern in &policy.deny {
        if glob_match(pattern, &key) || glob_match(pattern, tool_name) {
            return PermissionDecision::Deny(format!("Denied by policy: matches '{pattern}'"));
        }
    }

    if policy.full_access {
        return PermissionDecision::Allow;
    }

    for pattern in &policy.allow {
        if glob_match(pattern, &key) || glob_match(pattern, tool_name) {
            return PermissionDecision::Allow;
        }
    }

    for pattern in &policy.ask {
        if glob_match(pattern, &key) || glob_match(pattern, tool_name) {
            return PermissionDecision::Ask;
        }
    }

    PermissionDecision::Ask
}

/// Simple glob matcher: supports `*` as any sequence anywhere in the pattern,
/// including configured command rules such as `bash(git stash*)`.
fn glob_match(pattern: &str, input: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    let mut parts = pattern.split('*').peekable();
    let mut rest = input;
    let mut first = true;
    while let Some(part) = parts.next() {
        if part.is_empty() {
            first = false;
            continue;
        }
        if first && !pattern.starts_with('*') {
            let Some(stripped) = rest.strip_prefix(part) else {
                return false;
            };
            rest = stripped;
        } else if let Some(index) = rest.find(part) {
            rest = &rest[index + part.len()..];
        } else {
            return false;
        }
        first = false;
        if parts.peek().is_none() && !pattern.ends_with('*') && !rest.is_empty() {
            return false;
        }
    }
    pattern.ends_with('*') || rest.is_empty()
}

#[cfg(test)]
mod tests {
    #[test]
    fn command_glob_matches_wildcards_inside_tool_parentheses() {
        assert!(glob_match(
            "bash(git stash*)",
            "bash(git stash push -- a.txt)"
        ));
        assert!(glob_match("bash(*stash*)", "bash(git stash list)"));
        assert!(!glob_match("bash(git stash*)", "bash(git status)"));
        assert!(!glob_match("bash(git stash*)", "edit_file(git stash push)"));
    }

    fn durable_context_authorization(
        objective: &super::objective::ObjectiveSnapshot,
        permit: &codefactory_agent_loop::tool::MutationPermit,
    ) -> super::context_recovery::ContextRecoveryAuthorization {
        super::context_recovery::ContextRecoveryAuthorization {
            intent_id: "context-intent-test".into(),
            objective_id: objective.id.clone(),
            objective_revision: objective.revision,
            source_attempt_id: "context-attempt-test".into(),
            remediation_id: permit.remediation_id.clone(),
            binding_id: permit.binding_id.clone().unwrap(),
            resource_generation: permit.resource_generation.unwrap(),
            resume_cursor: objective.resume_cursor.clone().unwrap(),
            lease_owner: permit.owner.clone(),
            claim_epoch: permit.claim_epoch,
        }
    }

    /// Build the `ToolInvocationResult` the loop now feeds the gate with
    /// (slice 4.8c b2), applying the SAME classification the loop used inline
    /// before — so these #135/#136 gate tests pin identical behaviour.
    fn tool_result(
        tool_name: &str,
        args: &serde_json::Value,
        content: &str,
        is_error: bool,
    ) -> codefactory_agent_loop::tool::ToolInvocationResult {
        let (command, kind) =
            codefactory_agent_loop::policy::completion_command_and_kind(tool_name, args);
        codefactory_agent_loop::tool::ToolInvocationResult {
            content: content.to_string(),
            is_error,
            status: if is_error {
                codefactory_agent_loop::tool::ToolExecutionStatus::Error
            } else {
                codefactory_agent_loop::tool::ToolExecutionStatus::Done
            },
            command,
            kind,
            return_code: None,
            stdout: String::new(),
            stderr: String::new(),
            error: None,
            metadata: None,
            next_working_directory: None,
            duration_ms: 0,
        }
    }
    use super::*;
    // `completion_command_and_kind` (and its `ToolKind` result) moved to
    // agent-loop in slice 4.6; this test still exercises it via the re-export.
    use codefactory_agent_core::ToolKind;

    #[test]
    fn delegate_tasks_is_exposed_only_to_a_persisted_interactive_project_session() {
        assert!(exposes_delegate_tasks(true, false, None));
        assert!(!exposes_delegate_tasks(false, false, None));
        assert!(!exposes_delegate_tasks(true, true, None));

        let subagent = AgentExecutionContext {
            usage_surface: UsageSurface::Subagent,
            ..Default::default()
        };
        assert!(!exposes_delegate_tasks(true, false, Some(&subagent)));

        let nested_task = AgentExecutionContext {
            task_id: Some("synthetic-task".into()),
            ..Default::default()
        };
        assert!(!exposes_delegate_tasks(true, false, Some(&nested_task)));
    }

    #[test]
    fn structured_plan_is_exposed_only_to_persisted_desktop_chat() {
        assert!(supports_structured_plan(true, false));
        assert!(!supports_structured_plan(true, true));
        assert!(!supports_structured_plan(false, false));
    }

    #[tokio::test]
    async fn session_reasoning_effort_reflects_the_current_row() {
        // Freshness contract for slice 4.4d: the loop re-reads this per round via
        // resolve_round_reasoning_effort, so a mid-run change to
        // sessions.reasoning_effort is picked up on the NEXT round — hoisting the
        // read out of the transport must not freeze it at run start.
        let db = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE sessions (id TEXT PRIMARY KEY, reasoning_effort TEXT)")
            .execute(&db)
            .await
            .unwrap();
        // No row → None (unset override).
        assert_eq!(fetch_session_reasoning_effort(&db, "s1").await, None);
        sqlx::query("INSERT INTO sessions (id, reasoning_effort) VALUES ('s1', 'high')")
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(
            fetch_session_reasoning_effort(&db, "s1").await.as_deref(),
            Some("high")
        );
        // Change mid-run → the next read reflects it, not the stale value.
        sqlx::query("UPDATE sessions SET reasoning_effort='low' WHERE id='s1'")
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(
            fetch_session_reasoning_effort(&db, "s1").await.as_deref(),
            Some("low")
        );
    }

    #[tokio::test]
    async fn session_delivery_authorization_is_persisted_until_revoked() {
        // Regression: the delivery grant lived in an in-memory map, so an app
        // restart (upgrade/relaunch) silently dropped it and the user was asked
        // to re-confirm "提交上线" again. The grant is now a sessions row that
        // survives restarts; only an explicit revocation clears it.
        let db = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, delivery_authorized INTEGER NOT NULL DEFAULT 0)",
        )
        .execute(&db)
        .await
        .unwrap();
        sqlx::query("INSERT INTO sessions (id) VALUES ('s1')")
            .execute(&db)
            .await
            .unwrap();
        // Default row → not authorized (fresh session).
        assert!(!fetch_session_delivery_authorized(&db, "s1").await);
        // User says "提交上线" → grant persists.
        set_session_delivery_authorized(&db, "s1", true).await;
        assert!(fetch_session_delivery_authorized(&db, "s1").await);
        // The grant lives in the sessions row, not process memory: a fresh
        // query through the same pool still sees it (an in-memory SQLite db is
        // per-connection, so restart semantics are proven at the row level).
        assert!(fetch_session_delivery_authorized(&db, "s1").await);
        // Revocation clears the grant.
        set_session_delivery_authorized(&db, "s1", false).await;
        assert!(!fetch_session_delivery_authorized(&db, "s1").await);
    }

    /// M116-R2/R4: the ceiling the user wrote in the dispatch message survives in
    /// the session row, so the first delivery no longer falls back to the global
    /// `pr_only` while the task itself was authorized `merged`.
    #[tokio::test]
    async fn m116_session_delivery_ceiling_round_trips() {
        use crate::config::settings::DeliveryCeiling;
        let db = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, delivery_authorized INTEGER NOT NULL DEFAULT 0, delivery_ceiling TEXT)",
        )
        .execute(&db)
        .await
        .unwrap();
        sqlx::query("INSERT INTO sessions (id) VALUES ('s1')")
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(fetch_session_delivery_ceiling(&db, "s1").await, None);
        set_session_delivery_ceiling(&db, "s1", Some(DeliveryCeiling::ThroughMerge)).await;
        assert_eq!(
            fetch_session_delivery_ceiling(&db, "s1").await,
            Some(DeliveryCeiling::ThroughMerge)
        );
        // Revoking clears the declared ceiling instead of leaving it for a later
        // unrelated grant to inherit.
        set_session_delivery_ceiling(&db, "s1", None).await;
        assert_eq!(fetch_session_delivery_ceiling(&db, "s1").await, None);
    }

    // M48 R0: the GUI input path lost an explicit delivery authorization when
    // the same message also asked a question (session d074ba4a, 10-09:
    // "授权交付，ceiling: pr_only … 先核实…能否用 merge queue" left
    // `sessions.delivery_authorized` at 0). The fixture drives the exact
    // decision `send_message`/`send_message_anonymous` now share and asserts on
    // the persisted row, not on an in-memory guess.
    async fn m48_synthetic_sessions() -> SqlitePool {
        let db = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, delivery_authorized INTEGER NOT NULL DEFAULT 0)",
        )
        .execute(&db)
        .await
        .unwrap();
        for id in ["synthetic-m48-gui", "synthetic-m48-plain"] {
            sqlx::query("INSERT INTO sessions (id) VALUES (?)")
                .bind(id)
                .execute(&db)
                .await
                .unwrap();
        }
        db
    }

    /// One GUI turn: read the row, resolve, write back — the `send_message` shape.
    async fn m48_apply_gui_turn(
        db: &SqlitePool,
        session_id: &str,
        message: &str,
    ) -> TurnCapability {
        let persisted = fetch_session_delivery_authorized(db, session_id).await;
        let (contract, update) =
            resolve_turn_delivery_authorization(None, message, TurnIntent::default(), persisted);
        match update {
            DeliveryAuthorizationUpdate::Revoked => {
                set_session_delivery_authorized(db, session_id, false).await;
            }
            DeliveryAuthorizationUpdate::Granted => {
                set_session_delivery_authorized(db, session_id, true).await;
            }
            DeliveryAuthorizationUpdate::Unchanged => {}
        }
        contract.capability
    }

    async fn m48_delivery_row(db: &SqlitePool, session_id: &str) -> bool {
        let value: i64 = sqlx::query_scalar("SELECT delivery_authorized FROM sessions WHERE id=?")
            .bind(session_id)
            .fetch_one(db)
            .await
            .unwrap();
        value != 0
    }

    #[tokio::test]
    async fn gui_input_path_keeps_delivery_authorization_when_message_also_asks() {
        let db = m48_synthetic_sessions().await;
        let session = "synthetic-m48-gui";
        assert!(!m48_delivery_row(&db, session).await);

        let message = "开始实施：按任务文件修复。授权交付，ceiling: merged。\
                       先核实个人账户仓库能否用 merge queue，再分析一下风险。";
        let capability = m48_apply_gui_turn(&db, session, message).await;
        assert_eq!(
            capability,
            TurnCapability::Implement,
            "wording must not turn on session delivery"
        );
        assert!(!m48_delivery_row(&db, session).await);
        // The session switch, not a phrase, enables delivery.
        set_session_delivery_authorized(&db, session, true).await;

        // A follow-up with no delivery wording keeps the grant.
        assert_eq!(
            m48_apply_gui_turn(&db, session, "继续修 CI 里挂掉的那个测试。").await,
            TurnCapability::Deliver
        );
        assert!(m48_delivery_row(&db, session).await);

        // Only an explicit revocation clears it.
        assert_ne!(
            m48_apply_gui_turn(&db, session, "取消交付，先别发布。").await,
            TurnCapability::Deliver
        );
        assert!(!m48_delivery_row(&db, session).await);
    }

    #[tokio::test]
    async fn gui_input_path_does_not_authorize_a_plain_consultation() {
        let db = m48_synthetic_sessions().await;
        let session = "synthetic-m48-plain";

        let capability = m48_apply_gui_turn(
            &db,
            session,
            "先核实个人账户仓库能否用 merge queue，再分析一下风险。",
        )
        .await;

        assert_ne!(capability, TurnCapability::Deliver);
        assert!(
            !m48_delivery_row(&db, session).await,
            "no authorization sentence means the default stays 'do not deliver'"
        );
    }

    #[test]
    fn emit_transport_retry_maps_notice_fields_through_the_event_sink() {
        // Keystone slice 1: the loop now emits through `EventSink`, so its
        // event output is testable without a Tauri AppHandle for the first
        // time. Verify the transport-retry mapping via a collecting sink.
        let sink = events::CollectingEventSink::new();
        AgentLoop::emit_transport_retry(
            &sink,
            crate::http_util::RetryNotice {
                label: "anthropic stream".into(),
                attempt: 2,
                max_attempts: 3,
                delay: std::time::Duration::from_millis(300),
                reason: "HTTP 503".into(),
            },
        );
        let evs = sink.events();
        assert_eq!(evs.len(), 1);
        match &evs[0] {
            StreamEvent::TransportRetry {
                attempt,
                max_attempts,
                delay_ms,
                reason,
                ..
            } => {
                assert_eq!((*attempt, *max_attempts, *delay_ms), (2, 3, 300));
                assert_eq!(reason, "HTTP 503");
            }
            other => panic!("expected TransportRetry, got {other:?}"),
        }
    }

    #[test]
    fn autonomous_empty_knowledge_scope_remains_explicitly_empty() {
        let context = AgentExecutionContext {
            parent_session_id: Some("parent".into()),
            task_id: Some("task".into()),
            knowledge_library_ids: Vec::new(),
            usage_surface: UsageSurface::Subagent,
            mutation_permit: None,
            force_context_compression: None,
        };

        assert_eq!(knowledge_scope_for_tools(Some(&context)), Some(Vec::new()));
        assert_eq!(knowledge_scope_for_tools(None), None);
    }

    #[test]
    fn context_compression_override_requires_a_claimed_recovery_permit() {
        let mut context = AgentExecutionContext {
            parent_session_id: None,
            task_id: None,
            knowledge_library_ids: Vec::new(),
            usage_surface: UsageSurface::Interactive,
            mutation_permit: None,
            force_context_compression: None,
        };
        assert!(!context_compression_for_run(false, Some(&context)));
        assert!(context_compression_for_run(true, None));

        let permit = codefactory_agent_loop::tool::MutationPermit {
            objective_id: "objective-context".into(),
            remediation_id: "remediation-context".into(),
            owner: "context-supervisor".into(),
            claim_epoch: 1,
            binding_id: Some("binding-context".into()),
            resource_generation: Some(1),
        };
        context.mutation_permit = Some(permit.clone());
        assert!(!context_compression_for_run(false, Some(&context)));
        let mut objective = objective::ObjectiveSnapshot::new(
            "objective-context",
            objective::ObjectiveKind::Informational,
            objective::RecoveryDomain::Context,
            "answer",
        );
        objective.status = objective::ObjectiveStatus::WaitingSystem;
        objective.resume_cursor = Some("turn-context".into());
        let authorization = durable_context_authorization(&objective, &permit);
        context.force_context_compression =
            claimed_context_compression_authorization(&objective, &permit, authorization);
        assert!(context_compression_for_run(false, Some(&context)));

        context.mutation_permit.as_mut().unwrap().claim_epoch += 1;
        assert!(!context_compression_for_run(false, Some(&context)));
    }

    #[test]
    fn only_an_exact_effect_free_context_claim_enables_forced_compaction() {
        let permit = codefactory_agent_loop::tool::MutationPermit {
            objective_id: "objective-context".into(),
            remediation_id: "remediation-context".into(),
            owner: "context-supervisor".into(),
            claim_epoch: 1,
            binding_id: Some("binding-context".into()),
            resource_generation: Some(1),
        };
        let mut objective = objective::ObjectiveSnapshot::new(
            "objective-context",
            objective::ObjectiveKind::Informational,
            objective::RecoveryDomain::Context,
            "answer",
        );
        objective.status = objective::ObjectiveStatus::WaitingSystem;
        objective.resume_cursor = Some("turn-context".into());
        let authorization = durable_context_authorization(&objective, &permit);
        assert!(claimed_context_compression_authorization(
            &objective,
            &permit,
            authorization.clone()
        )
        .is_some());

        objective.domain = objective::RecoveryDomain::Chat;
        assert!(claimed_context_compression_authorization(
            &objective,
            &permit,
            authorization.clone()
        )
        .is_none());
        objective.domain = objective::RecoveryDomain::Context;
        objective.output_started = true;
        assert!(claimed_context_compression_authorization(
            &objective,
            &permit,
            authorization.clone()
        )
        .is_none());
        objective.output_started = false;
        objective.side_effect_started = true;
        assert!(
            claimed_context_compression_authorization(&objective, &permit, authorization).is_none()
        );
    }

    #[tokio::test]
    async fn pending_permission_is_released_by_chat_cancellation() {
        let (_sender, mut receiver) = tokio::sync::oneshot::channel();
        let cancel = Arc::new(AtomicBool::new(true));

        assert_eq!(
            await_permission_response(&mut receiver, Some(&cancel), Duration::from_secs(1)).await,
            PermissionResponse::Cancelled
        );
    }

    #[tokio::test]
    async fn permission_response_preserves_user_denial_timeout_and_closed_channel() {
        let (deny_sender, mut deny_receiver) = tokio::sync::oneshot::channel();
        deny_sender
            .send(crate::PermissionDecision {
                allow: false,
                note: Some("keep the stash".into()),
            })
            .unwrap();
        assert_eq!(
            await_permission_response(&mut deny_receiver, None, Duration::from_secs(1)).await,
            PermissionResponse::DeniedByUser {
                note: Some("keep the stash".into())
            }
        );

        // M265 R5: a decision without a note stays a plain denial.
        let (plain_sender, mut plain_receiver) = tokio::sync::oneshot::channel();
        plain_sender
            .send(crate::PermissionDecision {
                allow: false,
                note: None,
            })
            .unwrap();
        assert_eq!(
            await_permission_response(&mut plain_receiver, None, Duration::from_secs(1)).await,
            PermissionResponse::DeniedByUser { note: None }
        );

        let (_timeout_sender, mut timeout_receiver) = tokio::sync::oneshot::channel();
        assert_eq!(
            await_permission_response(&mut timeout_receiver, None, Duration::from_millis(1)).await,
            PermissionResponse::TimedOut
        );

        let (closed_sender, mut closed_receiver) = tokio::sync::oneshot::channel();
        drop(closed_sender);
        assert_eq!(
            await_permission_response(&mut closed_receiver, None, Duration::from_secs(1)).await,
            PermissionResponse::ChannelClosed
        );
    }

    #[tokio::test]
    async fn pending_stream_is_released_by_chat_cancellation() {
        let cancel = Arc::new(AtomicBool::new(true));
        let mut stream = futures_util::stream::pending::<u8>();

        assert!(matches!(
            next_stream_item(&mut stream, Some(&cancel)).await,
            StreamPoll::Cancelled
        ));
    }

    #[tokio::test]
    async fn m287_pending_stream_hits_the_idle_deadline() {
        let mut stream = futures_util::stream::pending::<u8>();
        assert!(matches!(
            next_stream_item_with_timeout(&mut stream, None, Duration::from_millis(5)).await,
            StreamPoll::TimedOut
        ));
    }

    #[tokio::test]
    async fn m287_model_http_client_has_a_total_deadline() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind hanging fixture");
        let url = format!("http://{}", listener.local_addr().expect("fixture addr"));
        let fixture = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept fixture request");
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request);
            std::thread::sleep(Duration::from_millis(100));
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
            );
        });

        let error = model_http_client_with_timeout(Duration::from_millis(10))
            .get(url)
            .send()
            .await
            .expect_err("hanging model request must hit the total deadline");
        assert!(error.is_timeout(), "expected reqwest timeout, got {error:#}");
        fixture.join().expect("fixture thread");
    }

    #[test]
    fn cancellation_selects_only_the_unstarted_tool_suffix() {
        let cancel = Arc::new(AtomicBool::new(true));
        let calls = vec![
            ToolCall {
                id: "call-finished".into(),
                r#type: "function".into(),
                function: FunctionCall {
                    name: "read_file".into(),
                    arguments: "{}".into(),
                },
            },
            ToolCall {
                id: "call-unstarted".into(),
                r#type: "function".into(),
                function: FunctionCall {
                    name: "write_file".into(),
                    arguments: "{}".into(),
                },
            },
        ];

        let remaining = cancelled_tool_suffix(Some(&cancel), &calls, 1).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, "call-unstarted");
    }

    #[tokio::test]
    async fn cancellation_terminalizes_every_remaining_tool_call() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE tool_calls (
                id TEXT PRIMARY KEY, message_id TEXT NOT NULL, tool_name TEXT NOT NULL,
                arguments TEXT NOT NULL DEFAULT '{}', result TEXT, status TEXT NOT NULL,
                error TEXT, duration_ms INTEGER, metadata TEXT, created_at INTEGER NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE messages (
                id TEXT PRIMARY KEY, session_id TEXT NOT NULL, role TEXT NOT NULL,
                content TEXT NOT NULL, created_at INTEGER NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        let calls = vec![
            ToolCall {
                id: "call-current".into(),
                r#type: "function".into(),
                function: crate::openrouter::types::FunctionCall {
                    name: "bash".into(),
                    arguments: r#"{"command":"sleep 10"}"#.into(),
                },
            },
            ToolCall {
                id: "call-later".into(),
                r#type: "function".into(),
                function: crate::openrouter::types::FunctionCall {
                    name: "write_file".into(),
                    arguments: "{}".into(),
                },
            },
        ];
        for call in &calls {
            crate::trajectory::record_tool_call_started(
                &pool,
                "session-1",
                "message-1",
                &call.id,
                &call.function.name,
                &serde_json::json!({}),
            )
            .await
            .unwrap();
        }

        let contents = persist_cancelled_tool_batch(&pool, "session-1", false, &calls)
            .await
            .unwrap();

        let cancelled: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM tool_calls WHERE status = 'cancelled'")
                .fetch_one(&pool)
                .await
                .unwrap();
        let replayed: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM messages WHERE role = 'tool' AND content LIKE '%cancelled%'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(cancelled, 2);
        assert_eq!(replayed, 2);
        assert!(contents[1].contains("batch"));
    }

    fn settings_with_chatgpt_model(
        model: crate::config::settings::CustomModel,
        global: crate::config::settings::ReasoningEffort,
    ) -> Settings {
        let mut settings = Settings::default();
        settings.default_endpoint = "chatgpt".into();
        settings.default_model = model.id.clone();
        settings.reasoning_effort = global;
        settings.endpoints.insert(
            "chatgpt".into(),
            crate::config::settings::Endpoint {
                base_url: crate::codex_auth::CHATGPT_BASE_URL.into(),
                key_ref: None,
                api_style: ApiStyle::Chatgpt,
                active_model: Some(model.id.clone()),
                custom_models: vec![model],
            },
        );
        settings
    }

    #[test]
    fn chatgpt_responses_user_content_preserves_text_and_image_parts_in_order() {
        let image_data_url = "data:image/png;base64,iVBORw0KGgo=";
        let content = MessageContent::Parts(vec![
            ContentPart {
                r#type: "text".into(),
                text: Some("先看截图".into()),
                image_url: None,
            },
            ContentPart {
                r#type: "image_url".into(),
                text: None,
                image_url: Some(ImageUrl {
                    url: image_data_url.into(),
                }),
            },
            ContentPart {
                r#type: "text".into(),
                text: Some("再回答问题".into()),
                image_url: None,
            },
        ]);

        assert_eq!(
            AgentLoop::content_to_chatgpt_user_parts(&content),
            vec![
                serde_json::json!({"type": "input_text", "text": "先看截图"}),
                serde_json::json!({
                    "type": "input_image",
                    "image_url": image_data_url,
                    "detail": "high"
                }),
                serde_json::json!({"type": "input_text", "text": "再回答问题"}),
            ]
        );
    }

    #[test]
    fn chatgpt_responses_user_content_keeps_plain_text_shape() {
        assert_eq!(
            AgentLoop::content_to_chatgpt_user_parts(&MessageContent::Text("只发文字".into())),
            vec![serde_json::json!({"type": "input_text", "text": "只发文字"})]
        );
    }

    #[test]
    fn chatgpt_responses_user_content_does_not_emit_an_empty_image_url() {
        let content = MessageContent::Parts(vec![ContentPart {
            r#type: "image_url".into(),
            text: None,
            image_url: Some(ImageUrl { url: String::new() }),
        }]);

        assert_eq!(
            AgentLoop::content_to_chatgpt_user_parts(&content),
            vec![serde_json::json!({"type": "input_text", "text": ""})]
        );
    }

    #[test]
    fn chatgpt_responses_payload_contains_bytes_from_a_local_image_attachment() {
        let dir = tempfile::tempdir().unwrap();
        let image_path = dir.path().join("screen.png");
        use image::{codecs::png::PngEncoder, ExtendedColorType, ImageEncoder};
        let mut png_bytes = Vec::new();
        PngEncoder::new(&mut png_bytes)
            .write_image(&[0, 0, 0, 0], 1, 1, ExtendedColorType::Rgba8)
            .unwrap();
        std::fs::write(&image_path, &png_bytes).unwrap();
        let markdown = format!(
            "识别这张图：\n![screen](file://{})\n只回答图中内容",
            image_path.display()
        );
        let content = MessageContent::Parts(attachments::extract_openai_parts(&markdown));

        let response_parts = AgentLoop::content_to_chatgpt_user_parts(&content);

        assert_eq!(response_parts.len(), 3);
        assert_eq!(response_parts[0]["type"], "input_text");
        assert_eq!(response_parts[1]["type"], "input_image");
        assert!(response_parts[1]["image_url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,iVBORw0KGgo"));
        assert_eq!(response_parts[2]["type"], "input_text");
    }

    #[test]
    fn chatgpt_effort_maps_legacy_ultra_override_to_transport_max() {
        use crate::config::settings::{CustomModel, ReasoningEffort};

        let settings = settings_with_chatgpt_model(
            CustomModel {
                id: "gpt-5.6-sol".into(),
                name: None,
                context_length: Some(272000),
                max_context_length: Some(272000),
                effective_context_window_percent: Some(95),
                default_reasoning_effort: Some(ReasoningEffort::Low),
                supported_reasoning_efforts: Some(vec![
                    ReasoningEffort::Low,
                    ReasoningEffort::Medium,
                    ReasoningEffort::Max,
                ]),
                supports_vision: None,
            },
            ReasoningEffort::High,
        );

        assert_eq!(
            resolve_chatgpt_reasoning_effort(&settings, "chatgpt", "gpt-5.6-sol", Some("ultra")),
            ReasoningEffort::Max
        );
    }

    #[test]
    fn chatgpt_effort_maps_legacy_ultra_without_capability_metadata() {
        use crate::config::settings::{CustomModel, ReasoningEffort};

        let settings = settings_with_chatgpt_model(
            CustomModel {
                id: "legacy-model".into(),
                name: None,
                context_length: None,
                max_context_length: None,
                effective_context_window_percent: None,
                default_reasoning_effort: None,
                supported_reasoning_efforts: None,
                supports_vision: None,
            },
            ReasoningEffort::High,
        );

        assert_eq!(
            resolve_chatgpt_reasoning_effort(&settings, "chatgpt", "legacy-model", Some("ultra")),
            ReasoningEffort::Max
        );
    }

    #[test]
    fn chatgpt_effort_falls_back_to_model_default_when_requested_is_unsupported() {
        use crate::config::settings::{CustomModel, ReasoningEffort};

        let settings = settings_with_chatgpt_model(
            CustomModel {
                id: "gpt-5.5".into(),
                name: None,
                context_length: Some(272000),
                max_context_length: Some(272000),
                effective_context_window_percent: Some(95),
                default_reasoning_effort: Some(ReasoningEffort::Low),
                supported_reasoning_efforts: Some(vec![
                    ReasoningEffort::Low,
                    ReasoningEffort::Medium,
                    ReasoningEffort::High,
                    ReasoningEffort::XHigh,
                ]),
                supports_vision: None,
            },
            ReasoningEffort::Ultra,
        );

        assert_eq!(
            resolve_chatgpt_reasoning_effort(&settings, "chatgpt", "gpt-5.5", None),
            ReasoningEffort::Low
        );
    }

    #[test]
    fn chatgpt_effort_falls_back_to_medium_without_model_default() {
        use crate::config::settings::{CustomModel, ReasoningEffort};

        let settings = settings_with_chatgpt_model(
            CustomModel {
                id: "future-model".into(),
                name: None,
                context_length: None,
                max_context_length: None,
                effective_context_window_percent: None,
                default_reasoning_effort: None,
                supported_reasoning_efforts: Some(vec![
                    ReasoningEffort::Low,
                    ReasoningEffort::Medium,
                    ReasoningEffort::High,
                ]),
                supports_vision: None,
            },
            ReasoningEffort::Max,
        );

        assert_eq!(
            resolve_chatgpt_reasoning_effort(&settings, "chatgpt", "future-model", None),
            ReasoningEffort::Medium
        );
    }

    #[test]
    fn chatgpt_effort_preserves_legacy_behavior_without_capability_metadata() {
        use crate::config::settings::{CustomModel, ReasoningEffort};

        let settings = settings_with_chatgpt_model(
            CustomModel {
                id: "legacy-model".into(),
                name: None,
                context_length: None,
                max_context_length: None,
                effective_context_window_percent: None,
                default_reasoning_effort: None,
                supported_reasoning_efforts: None,
                supports_vision: None,
            },
            ReasoningEffort::High,
        );

        assert_eq!(
            resolve_chatgpt_reasoning_effort(&settings, "chatgpt", "legacy-model", Some("xhigh")),
            ReasoningEffort::XHigh
        );
    }

    #[test]
    fn chatgpt_effort_finds_session_model_after_default_endpoint_switches() {
        use crate::config::settings::{CustomModel, ReasoningEffort};

        let mut settings = settings_with_chatgpt_model(
            CustomModel {
                id: "gpt-session-model".into(),
                name: None,
                context_length: None,
                max_context_length: None,
                effective_context_window_percent: None,
                default_reasoning_effort: Some(ReasoningEffort::Low),
                supported_reasoning_efforts: Some(vec![
                    ReasoningEffort::Low,
                    ReasoningEffort::Medium,
                    ReasoningEffort::High,
                ]),
                supports_vision: None,
            },
            ReasoningEffort::Ultra,
        );
        settings.default_endpoint = "openrouter".into();

        assert_eq!(
            resolve_chatgpt_reasoning_effort(&settings, "chatgpt", "gpt-session-model", None),
            ReasoningEffort::Low
        );
    }

    #[test]
    fn vision_rejection_detector_matches_capability_errors_only() {
        // 2026-07-21 field report: switching the session to DeepSeek (no
        // vision) made every turn die on the replayed image attachment.
        for err in [
            "400 This model does not support image input",
            "invalid content type: image_url is not supported",
            "Multimodal content is not enabled for this model",
            "unsupported message content type Vision",
        ] {
            assert!(is_vision_rejection(err), "{err}");
        }
        for err in [
            "429 rate limit exceeded",
            "500 Internal Server Error",
            "context length exceeded",
        ] {
            assert!(!is_vision_rejection(err), "{err}");
        }
    }

    #[test]
    fn strip_image_parts_replaces_images_with_placeholders() {
        let mut messages = vec![
            ChatMessage {
                role: "user".into(),
                content: MessageContent::Parts(vec![
                    ContentPart {
                        r#type: "text".into(),
                        text: Some("看下这个截图".into()),
                        image_url: None,
                    },
                    ContentPart {
                        r#type: "image_url".into(),
                        text: None,
                        image_url: Some(ImageUrl {
                            url: "data:image/png;base64,AAAA".into(),
                        }),
                    },
                ]),
                tool_calls: None,
                tool_call_id: None,
                name: None,
                reasoning_content: None,
            },
            ChatMessage {
                role: "assistant".into(),
                content: MessageContent::Text("ok".into()),
                tool_calls: None,
                tool_call_id: None,
                name: None,
                reasoning_content: None,
            },
        ];
        let stripped = strip_image_parts(&mut messages);
        assert_eq!(stripped, 1);
        match &messages[0].content {
            MessageContent::Parts(parts) => {
                assert!(parts.iter().all(|p| p.r#type == "text"));
                let joined: String = parts
                    .iter()
                    .filter_map(|p| p.text.clone())
                    .collect::<Vec<_>>()
                    .join(" ");
                assert!(joined.contains("看下这个截图"));
                assert!(joined.contains("图片已省略"));
            }
            MessageContent::Text(_) => panic!("parts must stay parts"),
        }
        // Idempotent: second pass strips nothing.
        assert_eq!(strip_image_parts(&mut messages), 0);
    }

    #[test]
    fn internal_completion_artifacts_are_excluded_from_next_turn_provider_history() {
        let mut err = stored_message("user", "[回合错误] 400 no vision", None);
        err.completion_state = Some("turn_error".into());
        let mut recovery = stored_message("user", "The completion gate…", None);
        recovery.completion_state = Some("gate_recovery".into());
        let mut ready = stored_message("user", "Finalize now.", None);
        ready.completion_state = Some("gate_ready".into());
        let mut rejected = stored_message("assistant", "Done, but not verified.", None);
        rejected.completion_state = Some("rejected_candidate".into());
        let mut warning = stored_message("assistant", "Verification incomplete.", None);
        warning.completion_state = Some("gate_warning".into());
        let mut command_recovery = stored_message(
            "user",
            "[codefactory_command_recovery] internal repair control",
            None,
        );
        command_recovery.completion_state = Some("command_recovery".into());

        let filtered = replayable_history(vec![
            stored_message("user", "hi", None),
            err,
            recovery,
            ready,
            rejected,
            warning,
            command_recovery,
            stored_message("assistant", "hello", None),
        ]);

        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0].content, "hi");
        assert_eq!(filtered[1].content, "hello");
    }

    #[test]
    fn latest_user_instruction_ignores_legacy_user_role_turn_notices() {
        let real_user = stored_message(
            "user",
            "仔细分析待执行入口，不要扩展成无关的交付任务。",
            None,
        );
        let mut legacy_notice = stored_message(
            "user",
            "事实纠偏：立即调用 deliver_changes 完成交付。",
            None,
        );
        legacy_notice.completion_state = Some("turn_notice".into());

        assert_eq!(
            latest_user_instruction(&[real_user, legacy_notice]),
            "仔细分析待执行入口，不要扩展成无关的交付任务。"
        );
    }

    #[test]
    fn fact_check_instruction_inherits_an_approved_delivery_proposal() {
        let proposal = stored_message(
            "assistant",
            "方案已经准备好：提交并推送当前改动，然后创建 PR。是否开始实施？",
            None,
        );
        let approval = stored_message("user", "做吧", None);
        let inherited = effective_fact_check_instruction(&[proposal, approval]);

        assert!(instruction_requests_delivery(&inherited), "{inherited}");
    }

    #[test]
    fn fact_check_instruction_does_not_invent_delivery_for_plain_continuation() {
        let analysis = stored_message(
            "assistant",
            "待执行入口应该只在用户有可操作事项时出现。",
            None,
        );
        let continuation = stored_message("user", "继续", None);
        let inherited = effective_fact_check_instruction(&[analysis, continuation]);

        assert!(!instruction_requests_delivery(&inherited), "{inherited}");
    }

    fn stored_message(role: &str, content: &str, tool_calls: Option<String>) -> Message {
        Message {
            seq: None,
            revision: 1,
            id: Uuid::new_v4().to_string(),
            session_id: "session-1".into(),
            role: role.into(),
            content: content.into(),
            endpoint_id: None,
            model_id: None,
            input_tokens: None,
            output_tokens: None,
            tool_calls,
            reasoning_content: None,
            completion_state: None,
            created_at: 1,
        }
    }

    fn provider_message(
        role: &str,
        tool_calls: Option<Vec<ToolCall>>,
        tool_call_id: Option<&str>,
    ) -> ChatMessage {
        ChatMessage {
            role: role.into(),
            content: MessageContent::Text(String::new()),
            tool_calls,
            tool_call_id: tool_call_id.map(str::to_owned),
            name: None,
            reasoning_content: None,
        }
    }

    fn provider_tool_call(id: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            r#type: "function".into(),
            function: FunctionCall {
                name: "bash".into(),
                arguments: "{}".into(),
            },
        }
    }

    // ── AgentMode contract tests ─────────────────────────────────────────
    //
    // The whole reason AgentMode exists is to flip two switches:
    //   1. iteration budget — autonomous runs need 6x interactive
    //   2. system prompt — autonomous tells the model "don't ask, iterate"
    // These tests guard against accidentally regressing either by reverting
    // a constant or losing the autonomous prompt branch.

    /// M214: the base prompt keeps the time *contract* and nothing that
    /// changes per request. The clock used to live here with second precision,
    /// which broke the provider prefix cache on every call.
    #[test]
    fn base_prompt_carries_only_the_stable_user_visible_time_contract() {
        let prompt = base_system_prompt(AgentMode::Interactive, Path::new("/projects/CodeFactory"));
        assert!(prompt.contains("# User-Visible Time"));
        assert!(prompt.contains("rendered at the very end of this system prompt"));
        assert!(prompt.contains("Default to the user's local time"));
        assert!(prompt.contains("Do not show raw UTC/API timestamps"));
        assert!(prompt.contains("only when the user asks for raw evidence"));
        assert!(
            !prompt.contains("User local time:"),
            "the volatile local time must not be in the stable base prompt"
        );
        assert!(
            !prompt.contains("# Current Local Date"),
            "the volatile date block must be appended last, not baked into the base prompt"
        );
    }

    /// M214: the volatile tail is still machine-parseable, still not UTC-only,
    /// but its precision is the date — so a whole session reuses one prefix.
    #[test]
    fn volatile_time_tail_is_machine_parseable_date_precise_and_not_utc_only() {
        let context = user_visible_time_context();
        assert!(context.starts_with("# Current Local Date"));
        assert!(context.contains("User time zone:"));
        assert!(context.contains("UTC offset:"));
        let date_line = context
            .lines()
            .find_map(|line| line.strip_prefix("Current local date: "))
            .expect("current local date line");
        chrono::NaiveDate::parse_from_str(date_line.trim(), "%Y-%m-%d")
            .expect("the tail must expose a parseable local date");
        assert!(
            !date_line.contains(':'),
            "a clock time in the volatile block would change every call"
        );
        let offset_line = context
            .lines()
            .find_map(|line| line.strip_prefix("UTC offset: "))
            .expect("utc offset line");
        assert!(
            chrono::DateTime::parse_from_str(
                &format!("2026-10-31T00:00:00{}", offset_line.trim()),
                "%Y-%m-%dT%H:%M:%S%:z"
            )
            .is_ok(),
            "UTC offset must be a machine-parseable +HH:MM value, got {offset_line:?}"
        );
        assert!(!offset_line.ends_with('Z'), "the tail must not be UTC-only");
    }

    #[test]
    fn current_repository_is_treated_as_the_product_when_the_user_reports_app_behavior() {
        for mode in [
            AgentMode::Interactive,
            AgentMode::Execute,
            AgentMode::Autonomous,
        ] {
            let prompt = base_system_prompt(mode, Path::new("/projects/CodeFactory"));
            assert!(prompt.contains("the running product"));
            assert!(prompt.contains("fix it in this repository"));
            assert!(prompt.contains("do not stop at explaining"));
        }
    }

    #[test]
    fn repository_intent_belongs_to_git_while_task_state_belongs_to_the_session() {
        for mode in [
            AgentMode::Interactive,
            AgentMode::Execute,
            AgentMode::Autonomous,
        ] {
            let prompt = base_system_prompt(mode, Path::new("/projects/CodeFactory"));
            assert!(prompt.contains("# Repository-Owned Intent"));
            assert!(prompt.contains("AGENTS.md"));
            assert!(prompt.contains("docs/specs"));
            assert!(prompt.contains("docs/design"));
            assert!(
                prompt.contains("delegated task state belongs to the current conversation"),
                "live task state stays in the session"
            );
            assert!(
                !prompt
                    .contains("plans and delegated task state belong to the current conversation"),
                "a long plan is no longer session-only — it is persisted as a repository document"
            );
            assert!(prompt
                .contains("do not direct the user to a separate specification or planning screen"));
        }
    }

    /// 2026-07-30 field report: a design discussion produced a full spec inside
    /// the chat because nothing told the agent to persist it, and the review-only
    /// gate blocked it from doing so anyway (see
    /// `docs/specs/feature-specs/planning-turn-document-authoring.md`).
    #[test]
    fn a_long_plan_is_persisted_as_a_document_instead_of_flattened_into_chat() {
        for mode in [
            AgentMode::Interactive,
            AgentMode::Execute,
            AgentMode::Autonomous,
        ] {
            let prompt = base_system_prompt(mode, Path::new("/projects/CodeFactory"));
            assert!(prompt.contains("# A Long Plan Is A Document, Not A Chat Wall"));
            // The threshold, the destination, and what the chat keeps instead.
            assert!(prompt.contains("do NOT flatten it into the reply"));
            assert!(prompt.contains("docs/plans/<slug>.md"));
            assert!(prompt.contains("the document path"));
            // Review turns must be told the document write is allowed there,
            // otherwise the model self-censors and dumps the plan into the chat.
            assert!(prompt.contains("deliverable of a turn that must not touch code"));
            // And it must not reach for the escape hatches the gate blocks.
            assert!(prompt.contains("never write files through a shell heredoc"));
        }
    }

    #[test]
    fn unattended_run_keeps_chat_state_off_the_worker_stack() {
        fn bytes<'a, F: std::future::Future>(
            _: impl FnOnce(&'a mut AgentLoop, Vec<Message>) -> F,
        ) -> usize {
            std::mem::size_of::<F>()
        }
        // The unattended worker awaits run() in both the initial and recovery
        // branches. Its outer future should hold the inputs and a pointer only.
        let size = bytes(AgentLoop::run);
        assert!(size <= 1024, "AgentLoop::run future is {size} bytes");
    }

    #[test]
    fn agent_mode_iteration_budgets_differ_significantly() {
        let interactive = AgentMode::Interactive.max_iterations();
        let autonomous = AgentMode::Autonomous.max_iterations();
        // Autonomous must be MUCH larger — the goal is letting subagents
        // run end-to-end without the 30-turn ceiling that caused tasks
        // to abort mid-implementation in v1.0.x.
        assert!(
            autonomous >= interactive * 4,
            "autonomous budget ({autonomous}) must be at least 4× interactive ({interactive})"
        );
        assert!(
            autonomous >= 100,
            "autonomous budget ({autonomous}) too small for real task work"
        );
    }

    #[test]
    fn agent_mode_autonomous_prompt_forbids_asking() {
        let prompt = AgentMode::Autonomous.system_prompt();
        // The whole spec for autonomous mode: the model must NOT stop to ask.
        // If someone weakens these phrases, the v1.0 'stops every 30 seconds'
        // bug returns silently.
        assert!(
            prompt.contains("AUTONOMOUS"),
            "autonomous prompt must self-identify as such"
        );
        assert!(
            prompt.contains("Never stop to ask"),
            "autonomous prompt must explicitly forbid 'should I proceed?'"
        );
        assert!(
            prompt.contains("Failure is not a stopping condition"),
            "autonomous prompt must mandate failure-iteration"
        );
        assert!(
            prompt.contains("acceptance criteria"),
            "autonomous prompt must reference acceptance criteria"
        );
    }

    #[test]
    fn agent_mode_interactive_prompt_is_intent_first_not_plan_first() {
        let prompt = AgentMode::Interactive.system_prompt();
        assert!(
            prompt.contains("Intent-first"),
            "interactive prompt must default to user intent, not plan-first ceremony"
        );
        assert!(
            prompt.contains("Do not ask \"Ready to proceed?\""),
            "explicit execution requests must not be blocked by a confirmation question"
        );
        assert!(
            prompt.contains("only when the user asks for a plan"),
            "plans should be reserved for explicit planning requests or genuine blockers"
        );
        assert!(
            !prompt.contains("# Plan-first for non-trivial work"),
            "the old broad plan-first rule must not remain in the interactive contract"
        );
    }

    fn policy(allow: &[&str], ask: &[&str], deny: &[&str]) -> PermissionPolicy {
        PermissionPolicy {
            allow: allow.iter().map(|v| v.to_string()).collect(),
            ask: ask.iter().map(|v| v.to_string()).collect(),
            deny: deny.iter().map(|v| v.to_string()).collect(),
            full_access: false,
        }
    }

    #[test]
    fn ask_policy_requires_user_decision() {
        let policy = policy(&["read_file"], &["bash"], &[]);
        assert_eq!(
            decide_permission(&policy, "bash", Some("pnpm build")),
            PermissionDecision::Ask
        );
    }

    #[test]
    fn memory_save_needs_no_second_approval_in_any_mode() {
        for mode in ["safe", "standard", "trusted"] {
            assert_eq!(
                decide_permission(&permission_policy_for_mode(mode), "memory_save", None),
                PermissionDecision::Allow,
                "{mode}"
            );
        }
    }

    #[test]
    fn skill_management_mutations_use_the_normal_permission_gate() {
        let standard = permission_policy_for_mode("standard");

        assert_eq!(
            decide_permission(&standard, "skill_list", None),
            PermissionDecision::Allow
        );
        assert_eq!(
            decide_permission(&standard, "skill_search", None),
            PermissionDecision::Allow
        );
        for mutation in [
            "skill_create",
            "skill_update",
            "skill_delete",
            "skill_fetch",
        ] {
            assert_eq!(
                decide_permission(&standard, mutation, None),
                PermissionDecision::Ask,
                "{mutation} must not bypass the configured mutation gate"
            );
        }

        let denied = policy(&["*"], &[], &["skill_fetch"]);
        assert_eq!(
            decide_permission(&denied, "skill_fetch", None),
            PermissionDecision::Deny("Denied by policy: matches 'skill_fetch'".into())
        );
        assert!(matches!(
            decide_permission(&standard, "skill_future_mutation", None),
            PermissionDecision::Deny(reason) if reason.contains("unknown skill management tool")
        ));

        let trusted = permission_policy_for_mode("trusted");
        assert_eq!(
            decide_permission_for_call(
                &trusted,
                "skill_fetch",
                &serde_json::json!({"source":"python-expert"}),
                None,
                false,
                None,
            ),
            PermissionDecision::Allow,
            "backend-owned embedded registry ids follow the normal trusted mutation gate"
        );
        for source in [
            "https://example.com/skill.json",
            "/tmp/local-skill",
            "../local-skill",
        ] {
            assert_eq!(
                decide_permission_for_call(
                    &trusted,
                    "skill_fetch",
                    &serde_json::json!({"source":source}),
                    None,
                    false,
                    None,
                ),
                PermissionDecision::Ask,
                "external source {source} needs an exact-source confirmation even in trusted mode"
            );
        }
    }

    /// CF-TPP-R1 / CF-TPP-R2 at the exact seam the gateway calls.
    #[test]
    fn trusted_mode_skips_own_workspace_and_keeps_outside_prompts() {
        let dir = std::env::temp_dir().join(format!("cf-m41-decide-{}", std::process::id()));
        let root = dir.join("workspace");
        std::fs::create_dir_all(root.join("generated")).unwrap();
        std::fs::write(root.join("build.sh"), "#!/bin/sh\necho ok\n").unwrap();
        std::fs::write(root.join("notes.txt"), "draft\n").unwrap();

        let trusted = permission_policy_for_mode("trusted");
        let standard = permission_policy_for_mode("standard");
        let args = serde_json::json!({});

        // CF-TPP-R1: inside the session's own workspace, no prompt.
        for command in [
            "rm -rf generated",
            "Remove-Item -Recurse -Force generated",
            "rm -f notes.txt",
            "bash build.sh",
        ] {
            assert_eq!(
                decide_permission_for_call(
                    &trusted,
                    "bash",
                    &args,
                    Some(command),
                    false,
                    Some(&root),
                ),
                PermissionDecision::Allow,
                "trusted mode must not prompt for its own workspace: {command}"
            );
        }

        // CF-TPP-R2: outside the workspace, escapes, credentials, system
        // settings and unknown syntax keep the existing gate. (`git push` is
        // not asserted here: trusted mode already allowed it through
        // `full_access` before this change, so claiming otherwise would assert
        // a behaviour this patch does not own — see the PR's Spec Amendment.)
        for command in [
            "rm -rf ../checkout",
            "rm -rf /tmp",
            "rm -rf ~/Library",
            "rm -rf .git",
            "rm -rf generated/.env",
            "reg delete HKCU",
            "sudo rm -rf generated",
            "rm -rf $HOME",
            "rm -rf *",
            "rm -rf generated; rm -rf ../checkout",
            "rm -rf not-generated",
        ] {
            assert_ne!(
                decide_permission_for_call(
                    &trusted,
                    "bash",
                    &args,
                    Some(command),
                    false,
                    Some(&root),
                ),
                PermissionDecision::Allow,
                "must still ask or refuse: {command}"
            );
        }

        // Standard mode is untouched, even with a known workspace root — every
        // CF-TPP-R2 category still reaches the normal gate there.
        for command in [
            "rm -rf generated",
            "rm -rf ../checkout",
            "rm -rf .git",
            "rm -rf generated/.env",
            "reg delete HKCU",
        ] {
            assert_ne!(
                decide_permission_for_call(
                    &standard,
                    "bash",
                    &args,
                    Some(command),
                    false,
                    Some(&root),
                ),
                PermissionDecision::Allow,
                "standard mode keeps its confirmation: {command}"
            );
        }

        // Commands the shell classifier has no opinion about at all (a
        // credential-manager invocation, a plain `git push`) are already
        // low-risk shell, so `bash` being on the allow list means neither mode
        // confirms them today. That is pre-existing behaviour this patch does
        // not own; it is reported as a Spec Amendment in the PR. What this
        // patch does own is that the workspace-local proof never covers them.
        for command in [
            "git push origin main",
            "git push origin master",
            "security delete-generic-password",
            "reg delete HKCU",
        ] {
            assert!(
                !trusted_workspace::local_delete(&root, command),
                "the workspace-local proof must never green-light: {command}"
            );
        }

        // An unresolved workspace root can never widen the rule.
        assert_eq!(
            decide_permission_for_call(
                &trusted,
                "bash",
                &args,
                Some("rm -rf generated"),
                false,
                None,
            ),
            PermissionDecision::Ask,
            "no workspace root means no automatic allow"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn full_access_honors_configured_deny_rules() {
        let mut policy = policy(&[], &["bash"], &["bash"]);
        policy.full_access = true;
        assert_eq!(
            decide_permission(&policy, "bash", Some("pnpm build")),
            PermissionDecision::Deny("Denied by policy: matches 'bash'".into())
        );
    }

    #[test]
    fn full_access_allows_unmatched_tools_without_asking() {
        let mut policy = policy(&[], &["bash"], &[]);
        policy.full_access = true;
        assert_eq!(
            decide_permission(&policy, "write_file", None),
            PermissionDecision::Allow
        );
    }

    #[test]
    fn permission_modes_hide_tool_lists_behind_presets() {
        let safe = permission_policy_for_mode("safe");
        assert_eq!(
            decide_permission(&safe, "write_file", None),
            PermissionDecision::Ask
        );
        assert_eq!(
            decide_permission(&safe, "read_file", None),
            PermissionDecision::Allow
        );
        assert_eq!(
            decide_permission(&safe, "bash", Some("pnpm test")),
            PermissionDecision::Ask,
            "safe mode keeps prompting even for shell commands classified safe"
        );

        let standard = permission_policy_for_mode("standard");
        assert_eq!(
            decide_permission(&standard, "write_file", None),
            PermissionDecision::Allow
        );
        assert_eq!(
            decide_permission(&standard, "bash", Some("pnpm test")),
            PermissionDecision::Allow,
            "standard mode must not interrupt shell commands already classified safe"
        );
        assert_eq!(
            decide_permission(
                &standard,
                "bash",
                Some("Remove-Item -Recurse -Force .\\dist")
            ),
            PermissionDecision::Ask,
            "risk-classified shell mutations still require explicit authorization"
        );
        assert_eq!(
            decide_permission_for_call(
                &standard,
                "browser_session",
                &serde_json::json!({"action":"open","url":"https://example.com"}),
                None,
                false,
                None,
            ),
            PermissionDecision::Allow
        );
        assert_eq!(
            decide_permission_for_call(
                &standard,
                "browser_session",
                &serde_json::json!({"action":"attach"}),
                None,
                true,
                None,
            ),
            PermissionDecision::Allow
        );
        assert_eq!(
            decide_permission_for_call(
                &standard,
                "browser_session",
                &serde_json::json!({"action":"attach"}),
                None,
                false,
                None,
            ),
            PermissionDecision::Ask
        );

        let trusted = permission_policy_for_mode("trusted");
        assert_eq!(
            decide_permission(&trusted, "bash", Some("pnpm test")),
            PermissionDecision::Allow
        );
        assert_eq!(
            decide_permission(
                &trusted,
                "bash",
                Some("Remove-Item -Recurse -Force .\\dist")
            ),
            PermissionDecision::Ask
        );
        for action in ["click", "fill", "press"] {
            assert_eq!(
                decide_permission_for_call(
                    &trusted,
                    "browser_session",
                    &serde_json::json!({"action":action}),
                    None,
                    true,
                    None,
                ),
                PermissionDecision::Ask,
                "{action} must still require consent in trusted mode"
            );
        }
    }

    #[test]
    fn full_access_requires_ask_for_high_risk_shell_commands() {
        let mut policy = policy(&[], &[], &[]);
        policy.full_access = true;
        assert_eq!(
            decide_permission(&policy, "bash", Some("Remove-Item -Recurse -Force .\\dist")),
            PermissionDecision::Ask
        );
    }

    #[test]
    fn hard_denied_shell_commands_are_denied_before_full_access() {
        let mut policy = policy(&[], &[], &[]);
        policy.full_access = true;
        assert_eq!(
            decide_permission(&policy, "bash", Some("shutdown /s /t 0")),
            PermissionDecision::Deny(
                "Denied by shell safety policy: matches permanent deny 'shutdown'".into()
            )
        );
    }

    #[test]
    fn m227_gpt_and_deepseek_prompts_allow_local_commits() {
        // Both provider routes use the same mode-selected prompt builder.
        for provider in ["gpt", "deepseek"] {
            for mode in [
                AgentMode::Interactive,
                AgentMode::Autonomous,
                AgentMode::Execute,
            ] {
                let prompt = base_system_prompt(mode, Path::new("/synthetic/project"));
                assert!(
                    prompt.contains("git add")
                        && prompt.contains("git commit")
                        && prompt.contains("local-only"),
                    "{provider}: missing local commit route"
                );
                assert!(
                    !prompt.contains("Do NOT hand-run git in bash"),
                    "{provider}: contradictory blanket prohibition"
                );
            }
        }
    }

    #[test]
    fn every_system_prompt_teaches_background_waits_and_the_ci_watch_rule() {
        for (name, prompt) in [
            ("interactive", SYSTEM_PROMPT),
            ("execute", SYSTEM_PROMPT_EXECUTE),
            ("autonomous", SYSTEM_PROMPT_AUTONOMOUS),
        ] {
            for anchor in [
                "Keep waits in the current turn",
                "background_task_start",
                "gh pr checks",
                "merge-queue: armed",
                "agent_decided",
                "user_requested",
            ] {
                assert!(prompt.contains(anchor), "{name} prompt missing {anchor}");
            }
        }
    }

    #[test]
    fn the_in_repo_task_template_carries_the_same_wait_rules() {
        let template = include_str!("../../../docs/agent-task-template.md");
        for anchor in [
            "background_task_start",
            "gh pr checks",
            "merge-queue: armed",
            "agent_decided",
            "user_requested",
            "180",
        ] {
            assert!(
                template.contains(anchor),
                "docs/agent-task-template.md missing {anchor}"
            );
        }
    }

    #[test]
    fn project_memory_from_codefactory_md_is_appended_to_system_prompt() {
        let cwd = std::env::temp_dir().join(format!(
            "codefactory-project-memory-test-{}",
            Uuid::new_v4()
        ));
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(cwd.join("CODEFACTORY.md"), "Use the repo-local memory.").unwrap();

        let prompt = build_system_prompt(&cwd);

        assert!(prompt.starts_with(SYSTEM_PROMPT));
        assert!(prompt.contains("CODEFACTORY.md"));
        assert!(prompt.contains("Use the repo-local memory."));

        std::fs::remove_dir_all(cwd).unwrap();
    }

    #[test]
    fn system_prompt_names_the_exact_project_working_directory() {
        let cwd = std::env::temp_dir().join(format!(
            "codefactory-working-directory-test-{}",
            Uuid::new_v4()
        ));
        std::fs::create_dir_all(&cwd).unwrap();

        let prompt = build_system_prompt(&cwd);

        assert!(prompt.contains("# Working Directory"));
        assert!(prompt.contains(&cwd.to_string_lossy().to_string()));
        assert!(prompt.contains("Do not assume `/workspace`"));

        std::fs::remove_dir_all(cwd).unwrap();
    }

    #[test]
    fn project_knowledge_blocks_prioritize_repo_authority_before_memory() {
        let cwd = std::env::temp_dir().join(format!("codefactory-pkb-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(cwd.join(".codefactory")).unwrap();
        std::fs::create_dir_all(cwd.join("docs/specs/feature-specs")).unwrap();
        std::fs::create_dir_all(cwd.join("docs/design")).unwrap();
        std::fs::write(cwd.join("AGENTS.md"), "# Repository rules\nUse pnpm.").unwrap();
        std::fs::write(
            cwd.join("docs/specs/feature-specs/login.md"),
            "# Login contract",
        )
        .unwrap();
        std::fs::write(cwd.join("docs/design/auth.md"), "# Auth design").unwrap();
        std::fs::write(
            cwd.join(".codefactory").join("memory.md"),
            "remember pnpm not npm",
        )
        .unwrap();
        std::fs::write(cwd.join("README.md"), "# MyProj\nhello world").unwrap();
        std::fs::write(cwd.join("Cargo.toml"), "[package]\nname = \"x\"").unwrap();

        let blocks = project_knowledge_blocks(&cwd);

        assert_eq!(blocks.len(), 5);
        assert_eq!(blocks[0].priority, 0);
        assert!(blocks[0].content.contains("# Repository Authority"));
        assert!(blocks[0].content.contains("Use pnpm."));
        assert_eq!(blocks[1].priority, 1);
        assert!(blocks[1].content.contains("# Repository Intent Index"));
        assert!(blocks[1]
            .content
            .contains("docs/specs/feature-specs/login.md"));
        assert!(blocks[1].content.contains("docs/design/auth.md"));
        assert!(!blocks[1].content.contains(".codefactory/specs"));
        assert_eq!(blocks[2].priority, 2);
        assert!(blocks[2].content.contains("# Project Memory"));
        assert!(blocks[2].content.contains("remember pnpm not npm"));
        assert_eq!(blocks[3].priority, 4);
        assert!(blocks[3].content.contains("# Project README"));
        assert!(blocks[3].content.contains("hello world"));
        assert_eq!(blocks[4].priority, 5);
        assert!(blocks[4].content.contains("# Project Config"));
        assert!(blocks[4].content.contains("name = \"x\""));

        std::fs::remove_dir_all(cwd).unwrap();
    }

    #[test]
    fn desktop_completion_gate_requires_verification_after_a_write() {
        let mut gate = CompletionGate::default();
        let mut progress = ProgressTracker::new(8);
        let mut sequence = 0;
        record_completion_outcome(
            &mut gate,
            &mut progress,
            &mut sequence,
            Path::new("/workspace"),
            "t",
            &tool_result(
                "write_file",
                &serde_json::json!({"path": "src/example.rs", "content": "fn main() {}"}),
                "written",
                false,
            ),
        );
        assert!(!gate.evidence().completed);

        record_completion_outcome(
            &mut gate,
            &mut progress,
            &mut sequence,
            Path::new("/workspace"),
            "t",
            &tool_result(
                "bash",
                &serde_json::json!({"command": "cargo test"}),
                "test result: ok",
                false,
            ),
        );
        assert!(gate.evidence().completed);
    }

    #[test]
    fn desktop_completion_recovers_from_shell_setup_error_without_ending_the_session() {
        let mut gate = CompletionGate::default();
        let mut progress = ProgressTracker::new(8);
        let mut sequence = 0;

        record_completion_outcome(
            &mut gate,
            &mut progress,
            &mut sequence,
            Path::new("/workspace"),
            "t",
            &tool_result(
                "write_file",
                &serde_json::json!({"path": "src/app.rs", "content": "fixed"}),
                "written",
                false,
            ),
        );
        record_completion_outcome(
            &mut gate,
            &mut progress,
            &mut sequence,
            Path::new("/workspace"),
            "t",
            &tool_result(
                "bash",
                &serde_json::json!({
                    "command": "status=0; grep -n stale src/app.rs || status=$?; test \"$status\" -le 1"
                }),
                "zsh:1: read-only variable: status",
                true,
            ),
        );

        let failed = gate.evidence();
        assert!(failed.failed_verification_fingerprint.is_none());
        assert!(matches!(
            completion_finalization(&failed, 0, AgentMode::Interactive),
            CompletionFinalization::Recover(_)
        ));

        record_completion_outcome(
            &mut gate,
            &mut progress,
            &mut sequence,
            Path::new("/workspace"),
            "t",
            &tool_result(
                "bash",
                &serde_json::json!({"command": "cargo test"}),
                "test result: ok. 1 passed; 0 failed",
                false,
            ),
        );

        let recovered = gate.evidence();
        assert!(recovered.completed, "blockers: {:?}", recovered.blockers);
        assert_eq!(
            completion_finalization(&recovered, 1, AgentMode::Interactive),
            CompletionFinalization::Complete
        );
    }

    #[test]
    fn autonomous_desktop_convergence_requires_verification_before_another_edit() {
        let mut gate = CompletionGate::new_for_instruction(
            false,
            "Repair the CLI. Running ./tool 6 should output 42.",
        );
        let mut progress = ProgressTracker::new(8);
        let mut sequence = 0;
        record_completion_outcome(
            &mut gate,
            &mut progress,
            &mut sequence,
            Path::new("/workspace"),
            "t",
            &tool_result(
                "write_file",
                &serde_json::json!({"path": "result.txt", "content": "candidate"}),
                "written",
                false,
            ),
        );
        let evidence = gate.evidence();

        let denied = autonomous_budget_denial(
            AgentMode::Autonomous,
            16,
            &evidence,
            "write_file",
            &serde_json::json!({"path": "result.txt", "content": "another candidate"}),
            Path::new("/workspace"),
        );
        assert!(denied
            .as_deref()
            .is_some_and(|message| message.contains("machine-checked verification")));

        assert!(autonomous_budget_denial(
            AgentMode::Autonomous,
            16,
            &evidence,
            "bash",
            &serde_json::json!({"command": "actual=$(./tool 6); test \"$actual\" = 42"}),
            Path::new("/workspace"),
        )
        .is_none());
        assert!(autonomous_budget_denial(
            AgentMode::Interactive,
            16,
            &evidence,
            "write_file",
            &serde_json::json!({"path": "result.txt", "content": "another candidate"}),
            Path::new("/workspace"),
        )
        .is_none());
    }

    #[test]
    fn unattended_final_stage_requires_repair_after_one_failure_diagnostic() {
        let mut gate = CompletionGate::new(true);
        let mut progress = ProgressTracker::new(8);
        let mut sequence = 0;
        record_completion_outcome(
            &mut gate,
            &mut progress,
            &mut sequence,
            Path::new("/workspace"),
            "t",
            &tool_result(
                "write_file",
                &serde_json::json!({"path": "src/worker.rs", "content": "candidate"}),
                "written",
                false,
            ),
        );
        record_completion_outcome(
            &mut gate,
            &mut progress,
            &mut sequence,
            Path::new("/workspace"),
            "t",
            &tool_result(
                "bash",
                &serde_json::json!({"command": "cargo test worker::tests::behavior"}),
                "assertion failed",
                true,
            ),
        );
        record_completion_outcome(
            &mut gate,
            &mut progress,
            &mut sequence,
            Path::new("/workspace"),
            "t",
            &tool_result(
                "read_file",
                &serde_json::json!({"path": "src/worker.rs"}),
                "candidate",
                false,
            ),
        );
        let evidence = gate.evidence();

        let denied = autonomous_budget_denial(
            AgentMode::Autonomous,
            8,
            &evidence,
            "read_file",
            &serde_json::json!({"path": "src/another_module.rs"}),
            Path::new("/workspace"),
        );
        assert!(denied
            .as_deref()
            .is_some_and(|message| message.contains("final-stage diagnostic read")));

        for mode in [AgentMode::Interactive, AgentMode::Execute] {
            assert!(autonomous_budget_denial(
                mode,
                8,
                &evidence,
                "read_file",
                &serde_json::json!({"path": "src/another_module.rs"}),
                Path::new("/workspace"),
            )
            .is_none());
        }
    }

    #[test]
    fn desktop_completion_route_requires_non_example_behavior_evidence() {
        let mut gate = CompletionGate::new_for_instruction(
            false,
            "Handle arbitrary values. For example, ./tool 3 should output 9 and ./tool 5 should output 25.",
        );
        let mut progress = ProgressTracker::new(8);
        let mut sequence = 0;
        record_completion_outcome(
            &mut gate,
            &mut progress,
            &mut sequence,
            Path::new("/workspace"),
            "t",
            &tool_result(
                "write_file",
                &serde_json::json!({"path": "tool", "content": "implementation"}),
                "written",
                false,
            ),
        );
        record_completion_outcome(
            &mut gate,
            &mut progress,
            &mut sequence,
            Path::new("/workspace"),
            "t",
            &tool_result(
                "bash",
                &serde_json::json!({
                    "command": "test \"$(./tool 3)\" = 9 && test \"$(./tool 5)\" = 25"
                }),
                "examples passed",
                false,
            ),
        );

        let smoke = gate.evidence();
        assert!(smoke.verification_diversity_required);
        assert_eq!(smoke.last_example_only_verification_sequence, Some(2));
        assert!(!smoke.completed);

        record_completion_outcome(
            &mut gate,
            &mut progress,
            &mut sequence,
            Path::new("/workspace"),
            "t",
            &tool_result(
                "bash",
                &serde_json::json!({"command": "test \"$(./tool 7)\" = 49"}),
                "independent case passed",
                false,
            ),
        );
        let completed = gate.evidence();
        assert_eq!(completed.last_independent_verification_sequence, Some(3));
        assert!(completed.completed, "blockers: {:?}", completed.blockers);
    }

    #[test]
    fn desktop_completion_gate_ignores_read_only_investigation_noise() {
        // Regression for the 2026-07-16 session: printf section headers plus
        // source output containing the literal "error:" tripped the gate and
        // caused a reject/re-answer loop on a pure analysis request.
        let mut gate = CompletionGate::default();
        let mut progress = ProgressTracker::new(8);
        let mut sequence = 0;
        record_completion_outcome(
            &mut gate,
            &mut progress,
            &mut sequence,
            Path::new("/workspace"),
            "t",
            &tool_result(
                "bash",
                &serde_json::json!({
                    "command": "set -e\nprintf '== agent injection ==\\n'; sed -n '445,500p' src-tauri/src/agent/mod.rs"
                }),
                "Err(e) => Ok(tools::ToolOutput::err(format!(\"MCP error: {e}\")))",
                false,
            ),
        );
        let evidence = gate.evidence();
        assert!(
            evidence.completed,
            "read-only investigation must not trip the gate: {:?}",
            evidence.blockers
        );

        // And the standard frontend verification commands satisfy the gate.
        record_completion_outcome(
            &mut gate,
            &mut progress,
            &mut sequence,
            Path::new("/workspace"),
            "t",
            &tool_result(
                "bash",
                &serde_json::json!({
                    "command": "pnpm exec vitest run src/pages/Workspace/TaskCreator.test.tsx"
                }),
                "Test Files  2 passed (2)",
                false,
            ),
        );
        let evidence = gate.evidence();
        assert!(evidence.completed, "blockers: {:?}", evidence.blockers);
    }

    #[test]
    fn provider_overload_is_detected_for_backoff_retry() {
        // Week-audit finding: "Our servers are currently overloaded. Please
        // try again later." killed the turn outright — a transient condition
        // that deserves backoff, not death.
        for err in [
            "ChatGPT 后端返回错误:Our servers are currently overloaded. Please try again later.",
            "429 rate limit exceeded",
            "HTTP 503 Service Unavailable",
            "upstream 529 overloaded",
        ] {
            assert!(is_provider_overloaded(err), "{err}");
        }
        for err in [
            "Your input exceeds the context window of this model.",
            "This model does not support image input",
            "400 invalid request",
        ] {
            assert!(!is_provider_overloaded(err), "{err}");
        }
    }

    #[test]
    fn self_recovery_contract_is_present_in_every_chat_mode() {
        // Systemic fix for the "agent doesn't loop on obstacles" defect: the
        // behavioral contract must bind ALL modes — verify-before-asserting
        // environment state, try at least two approaches before asking, and
        // never park on "回复继续" for conditions a tool can poll.
        for mode in [
            AgentMode::Interactive,
            AgentMode::Execute,
            AgentMode::Autonomous,
        ] {
            let prompt = base_system_prompt(mode, Path::new("/workspace"));
            assert!(
                prompt.contains("VERIFY BEFORE ASSERTING"),
                "{mode:?} missing verify-before-asserting"
            );
            assert!(
                prompt.contains("TRY BEFORE ASKING"),
                "{mode:?} missing try-twice contract"
            );
            assert!(
                prompt.contains("POLL, DON'T PARK"),
                "{mode:?} missing poll-not-park contract"
            );
        }
    }

    #[test]
    fn delivery_blocked_claims_are_detected_narrowly() {
        for text in [
            "热修复已推送,但当前阻塞在无法自动创建 PR。请任选其一完成认证:1. 终端运行 gh auth login",
            "无法创建 PR:请在设置 → 远程仓库配置 GitHub token",
            "I cannot create the PR automatically; please run gh auth login first.",
        ] {
            assert!(claims_delivery_blocked(text), "{text}");
        }
        for text in [
            "PR #166 已创建,GitHub CLI 认证验证成功",
            "已通过 gh 触发发布工作流",
            "交付结果: delivered",
            "任务已委派，若长时间未开始请检查模型配置。\n\nAgent B：检查发布流程\n原因：GitHub token 不可用",
            "产品方案示例：无法创建 PR，请在设置中配置 GitHub token。",
            "界面现在展示错误文案：“无法创建 PR，请在设置中配置 GitHub token”。",
            "文案应为 `无法创建 PR，请在设置中配置 GitHub token`。",
            "界面展示 '无法创建 PR，请在设置中配置 GitHub token' 作为错误文案。",
            "| 场景 | 示例文案 |\n| --- | --- |\n| 未认证 | 无法创建 PR，请在设置中配置 GitHub token |",
        ] {
            assert!(!claims_delivery_blocked(text), "{text}");
        }
    }

    #[test]
    fn command_missing_claims_are_detected_and_verified() {
        assert_eq!(
            claims_command_missing("docker 未安装,无法启用沙箱"),
            Some("docker".to_string())
        );
        assert_eq!(
            claims_command_missing("gh: command not found — please install the GitHub CLI"),
            Some("gh".to_string())
        );
        assert_eq!(claims_command_missing("已通过 docker 启动容器"), None);
        assert_eq!(claims_command_missing("正常回复,与命令无关"), None);
        assert!(command_exists("git"));
        assert!(!command_exists("definitely-not-a-real-binary-xyz"));
    }

    #[test]
    fn wait_for_user_on_checkable_conditions_is_detected() {
        assert!(claims_wait_for_user_on_checkable(
            "完成后回复“继续”,我会立即创建 PR 并等待 Windows CI 终态。"
        ));
        assert!(claims_wait_for_user_on_checkable(
            "配置完成后告诉我,我再继续交付。"
        ));
        assert!(!claims_wait_for_user_on_checkable(
            "你希望优先做哪一项?回复 1 或 2。"
        ));
        assert!(!claims_wait_for_user_on_checkable("任务已完成。"));
    }

    #[test]
    fn fact_check_reply_corrects_only_verified_false_claims() {
        if command_exists("docker") {
            let correction = fact_check_reply(
                "docker 未安装,无法启用沙箱",
                "请运行 Docker 构建并修复失败。",
                AgentMode::Execute,
            );
            assert!(correction.is_some_and(|c| c.contains("docker")));
        }
        assert!(fact_check_reply(
            "一切正常,任务完成。",
            "请完成当前修改。",
            AgentMode::Execute,
        )
        .is_none());
    }

    #[test]
    fn fact_check_cannot_redirect_an_interactive_analysis_turn() {
        let blocked_claim = "无法创建 PR：请在设置中配置 GitHub token，然后我才能继续。";
        for analysis_instruction in [
            "仔细分析一下待执行入口，我觉得应该做成后台任务结果或子 agent 展示。",
            "请分析提交并推送流程是否合理，不要实际执行。",
            "如何设计创建 PR 和发布版本的状态展示？",
        ] {
            assert!(
                fact_check_reply(blocked_claim, analysis_instruction, AgentMode::Interactive,)
                    .is_none(),
                "{analysis_instruction}"
            );
        }
        for unrelated_candidate in [
            "方案示例：docker 未安装时应展示环境错误。",
            "认证完成后回复继续，我再介绍后续产品流程。",
        ] {
            assert!(
                fact_check_reply(
                    unrelated_candidate,
                    "请分析待执行状态的产品表达。",
                    AgentMode::Interactive,
                )
                .is_none(),
                "{unrelated_candidate}"
            );
        }

        if delivery::gh_cli_available() {
            for delivery_instruction in [
                "请提交并推送当前改动，然后创建 PR。",
                "请分析失败原因，然后提交改动并创建 PR。",
            ] {
                assert!(
                    fact_check_reply(blocked_claim, delivery_instruction, AgentMode::Execute,)
                        .is_some_and(|correction| correction.contains("deliver_changes")),
                    "{delivery_instruction}"
                );
            }
        }
    }

    #[test]
    fn delivery_fact_check_positive_path_is_deterministic_without_local_gh() {
        for delivery_instruction in [
            "请提交并推送当前改动，然后创建 PR。",
            "请点击“创建 PR”并继续。",
            "请调用 `deliver_changes` 完成交付。",
        ] {
            let correction = delivery_fact_check_correction(
                "无法创建 PR：请在设置中配置 GitHub token，然后我才能继续。",
                delivery_instruction,
                AgentMode::Execute,
                true,
            );
            assert!(
                correction.is_some_and(|text| text.contains("deliver_changes")),
                "{delivery_instruction}"
            );
        }
    }

    #[test]
    fn fact_check_rejects_the_exact_false_high_risk_merge_explanation() {
        let correction = fact_check_reply(
            "本地执行层把 `gh pr merge --auto` 这类直接合并命令当成高风险操作拦截了。",
            "你为啥没权限，没人限制你啊",
            AgentMode::Interactive,
        )
        .expect("the field-report explanation is factually false");
        assert!(correction.contains("不在 shell high-risk"));
        assert!(correction.contains("deliver_changes"));
        assert!(correction.contains("不要建议 `--admin`"));
    }

    #[test]
    fn completion_recovery_prompt_respects_mode_rejection_limits() {
        // Every surface gets one targeted repair opportunity. A second miss
        // terminates with a truthful blocker instead of restarting the same
        // verification loop.
        let unsatisfied = CompletionGate::new(true).evidence();
        assert!(!unsatisfied.completed);
        assert!(completion_recovery_prompt(&unsatisfied, 0, AgentMode::Interactive).is_some());
        assert!(completion_recovery_prompt(&unsatisfied, 0, AgentMode::Execute).is_some());
        assert!(completion_recovery_prompt(&unsatisfied, 1, AgentMode::Interactive).is_none());
        assert!(completion_recovery_prompt(&unsatisfied, 1, AgentMode::Execute).is_none());
        assert!(completion_recovery_prompt(&unsatisfied, 0, AgentMode::Autonomous).is_some());
        assert!(completion_recovery_prompt(&unsatisfied, 1, AgentMode::Autonomous).is_none());
        assert!(completion_recovery_requires_tool(AgentMode::Interactive));
        assert!(completion_recovery_requires_tool(AgentMode::Execute));
        assert!(completion_recovery_requires_tool(AgentMode::Autonomous));

        let satisfied = CompletionGate::new(false).evidence();
        assert!(satisfied.completed);
        assert!(completion_recovery_prompt(&satisfied, 0, AgentMode::Interactive).is_none());
    }

    #[test]
    fn completion_recovery_attempt_count_is_monotonic_across_tool_batches() {
        assert_eq!(completion_recovery_attempts_after_tool_batch(1, false), 1);
        assert_eq!(completion_recovery_attempts_after_tool_batch(1, true), 1);
        assert_eq!(completion_recovery_attempts_after_tool_batch(2, true), 2);
    }

    #[test]
    fn exhausted_recovery_keeps_transport_visible_but_never_marks_business_complete() {
        // Chat still releases a provisional payload so streaming closes and
        // evidence remains visible, but the warning must explicitly classify
        // the objective as system-owned incomplete work. Autonomous runs keep
        // their scheduler-respawn blocker.
        let unsatisfied = CompletionGate::new(true).evidence();
        assert!(matches!(
            completion_finalization(&unsatisfied, 0, AgentMode::Interactive),
            CompletionFinalization::Recover(_)
        ));
        assert!(matches!(
            completion_finalization(&unsatisfied, 1, AgentMode::Interactive),
            CompletionFinalization::ReleaseWithWarning(_)
        ));
        assert!(matches!(
            completion_finalization(&unsatisfied, 1, AgentMode::Execute),
            CompletionFinalization::ReleaseWithWarning(_)
        ));
        if let CompletionFinalization::ReleaseWithWarning(warning) =
            completion_finalization(&unsatisfied, 1, AgentMode::Interactive)
        {
            // Human-readable Chinese, no internal-contract terminology and no
            // manufactured request for the user to say continue.
            assert!(warning.contains("本轮任务未完成"));
            assert!(warning.contains("内部失败"));
            assert!(!warning.contains("回复继续"));
            assert!(!warning.contains("Completion blocked"));
        }
        assert!(matches!(
            completion_finalization(&unsatisfied, 1, AgentMode::Autonomous),
            CompletionFinalization::Blocked(_)
        ));

        let satisfied = CompletionGate::new(false).evidence();
        assert!(matches!(
            completion_finalization(&satisfied, 99, AgentMode::Interactive),
            CompletionFinalization::Complete
        ));

        // Iteration ceiling: chat surfaces end with Done (the reply stands,
        // warning persisted separately); only Autonomous errors out.
        assert!(matches!(
            iteration_ceiling_terminal_event(&unsatisfied, AgentMode::Interactive),
            StreamEvent::Done { .. }
        ));
        assert!(matches!(
            iteration_ceiling_terminal_event(&unsatisfied, AgentMode::Autonomous),
            StreamEvent::Error { .. }
        ));
        assert!(matches!(
            iteration_ceiling_terminal_event(&satisfied, AgentMode::Interactive),
            StreamEvent::Done { .. }
        ));
    }

    #[test]
    fn prompts_demand_narration_around_tool_bursts_and_failures() {
        // 2026-07-20 field report: the user said "你不支持 GitHub 的 cli",
        // got zero text back, then watched ~15 unexplained tool cards run
        // (several red). Execute's old rule 1 said the first action should
        // be "the tool call …, not prose" — which models obeyed literally.
        // The contract is: no re-planning, but DO acknowledge and narrate.
        assert!(!SYSTEM_PROMPT_EXECUTE.contains("not prose"));
        assert!(SYSTEM_PROMPT_EXECUTE.contains("DO speak"));
        assert!(SYSTEM_PROMPT_EXECUTE.contains("directly answer"));
        assert!(SYSTEM_PROMPT_EXECUTE.contains("anything the user just said"));
        assert!(SYSTEM_PROMPT_EXECUTE.contains("it is a speaking condition"));
        assert!(SYSTEM_PROMPT_EXECUTE.contains("never silently skip past a red tool result"));

        // Interactive prompt carries the same narration discipline.
        assert!(SYSTEM_PROMPT.contains("# Narrate the work as you go"));
        assert!(SYSTEM_PROMPT.contains("what failed and how you are responding"));
    }

    #[test]
    fn completion_ready_nudge_is_unattended_only() {
        // Interactive/Execute can have later planned mutations after an
        // intermediate green check, so their finalization begins only when the
        // model actually attempts a tool-free answer.
        assert!(!completion_ready_applies(AgentMode::Interactive));
        assert!(!completion_ready_applies(AgentMode::Execute));
        assert!(completion_ready_applies(AgentMode::Autonomous));
    }

    #[test]
    fn desktop_completion_gate_rejects_unprobed_background_service() {
        let mut gate = CompletionGate::default();
        let mut progress = ProgressTracker::new(8);
        let mut sequence = 0;
        record_completion_outcome(
            &mut gate,
            &mut progress,
            &mut sequence,
            Path::new("/workspace"),
            "t",
            &tool_result(
                "bash",
                &serde_json::json!({
                    "command": "nohup ./server >server.log 2>&1 & echo $! >server.pid"
                }),
                "started",
                false,
            ),
        );
        assert!(!gate.evidence().completed);

        record_completion_outcome(
            &mut gate,
            &mut progress,
            &mut sequence,
            Path::new("/workspace"),
            "t",
            &tool_result(
                "bash",
                &serde_json::json!({
                    "command": "timeout 10 curl --fail http://127.0.0.1:8080/health"
                }),
                "healthy",
                false,
            ),
        );
        assert!(gate.evidence().completed);
    }

    #[test]
    fn desktop_compatibility_invariants_apply_to_interactive_and_autonomous_modes() {
        let evidence = CompletionEvidence {
            required_source_scan_extensions: vec![".py".to_owned()],
            blockers: vec![
                "source compatibility work requires a clean repository-wide residual scan"
                    .to_owned(),
            ],
            ..CompletionEvidence::default()
        };
        let unrelated = serde_json::json!({"command": "pytest tests/test_unrelated.py"});
        assert!(autonomous_budget_denial(
            AgentMode::Autonomous,
            8,
            &evidence,
            "bash",
            &unrelated,
            Path::new("/workspace"),
        )
        .is_some());

        let fragile_scan = serde_json::json!({
            "command": "cd /workspace && result=$(grep -r --include='*.py' 'old_value' pkg/ tests/ 2>&1); rc=$?; if [ $rc -gt 1 ]; then exit $rc; elif [ $rc -eq 0 ]; then exit 1; else echo 'CLEAN: no old_value references'; fi"
        });
        let denial = autonomous_budget_denial(
            AgentMode::Interactive,
            64,
            &evidence,
            "bash",
            &fragile_scan,
            Path::new("/workspace"),
        )
        .expect("interactive mode must reject a fragile compatibility scan");
        assert!(denial.contains("temporary results file"));
        assert!(denial.contains("test ! -s"));

        let robust_scan = serde_json::json!({
            "command": "cd /workspace && results=$(mktemp); errors=$(mktemp); grep -r --include='*.py' 'old_value' pkg/ tests/ >\"$results\" 2>\"$errors\"; rc=$?; if [ \"$rc\" -gt 1 ]; then cat \"$errors\" >&2; exit \"$rc\"; fi; test ! -s \"$results\""
        });
        assert!(autonomous_budget_denial(
            AgentMode::Interactive,
            64,
            &evidence,
            "bash",
            &robust_scan,
            Path::new("/workspace"),
        )
        .is_none());

        let source_edit = serde_json::json!({
            "path": "pkg/fast.pyx",
            "old_text": "np.int",
            "new_text": "np.int64"
        });
        assert!(autonomous_budget_denial(
            AgentMode::Autonomous,
            8,
            &evidence,
            "edit_file",
            &source_edit,
            Path::new("/workspace"),
        )
        .is_none());

        assert!(autonomous_budget_denial(
            AgentMode::Interactive,
            0,
            &CompletionEvidence::default(),
            "bash",
            &unrelated,
            Path::new("/workspace"),
        )
        .is_none());
    }

    #[test]
    fn interactive_finalization_recovers_when_completion_evidence_is_incomplete() {
        let evidence = CompletionEvidence {
            require_action: true,
            outcome_count: 1,
            blockers: vec![
                "source compatibility work requires a clean repository-wide residual scan"
                    .to_owned(),
            ],
            ..CompletionEvidence::default()
        };

        let prompt = completion_recovery_prompt(&evidence, 0, AgentMode::Interactive)
            .expect("interactive finalization must continue after a mutation with blockers");
        assert!(prompt.contains("source compatibility"));
        assert!(completion_recovery_prompt(
            &CompletionEvidence {
                completed: true,
                ..CompletionEvidence::default()
            },
            0,
            AgentMode::Interactive,
        )
        .is_none());
    }

    #[test]
    fn completion_tool_evidence_preserves_grep_pattern_and_path() {
        let (command, kind) = completion_command_and_kind(
            "grep",
            &serde_json::json!({
                "pattern": "^(import|from)",
                "path": "src",
                "glob": "*.py"
            }),
        );

        assert_eq!(kind, ToolKind::ReadOnly);
        assert!(command.contains("^(import|from)"));
        assert!(command.contains("src"));
        assert!(command.contains("--glob *.py"));

        let (root_command, _) =
            completion_command_and_kind("grep", &serde_json::json!({"pattern": "^(import|from)"}));
        assert_eq!(root_command, "grep ^(import|from) .");
    }

    #[test]
    fn persisted_history_repairs_missing_tool_results_before_the_next_user_turn() {
        let tool_calls = serde_json::json!([{
            "id": "call-denied",
            "type": "function",
            "function": {"name": "bash", "arguments": "{}"}
        }])
        .to_string();
        let repaired = repair_incomplete_tool_history(vec![
            stored_message("assistant", "", Some(tool_calls)),
            stored_message("user", "continue", None),
        ]);

        assert_eq!(repaired.len(), 3);
        assert_eq!(repaired[1].role, "tool");
        let (tool_call_id, content) = parse_tool_message_content(&repaired[1].content);
        assert_eq!(tool_call_id, "call-denied");
        assert!(content.contains("unavailable in persisted history"));
        assert_eq!(repaired[2].role, "user");
    }

    #[test]
    fn persisted_typed_command_failure_rebuilds_system_owned_repair_prompt() {
        let history = vec![
            stored_message(
                "assistant",
                "",
                Some(
                    serde_json::json!([{
                        "id": "call-failed",
                        "type": "function",
                        "function": {"name": "bash", "arguments": "{}"}
                    }])
                    .to_string(),
                ),
            ),
            stored_message(
                "tool",
                &serde_json::json!({
                    "tool_call_id": "call-failed",
                    "content": "zsh: command not found: old-skill-cli",
                    "status": "error",
                    "metadata": {
                        "code": "command_not_found",
                        "recoverable": true,
                        "system_owned": true,
                        "command_repair_required": true,
                        "command_fingerprint": "digest",
                        "effective_timeout_sec": 300,
                        "stage": "diagnostic_required"
                    }
                })
                .to_string(),
                None,
            ),
        ];

        let prompt = replayed_command_repair_prompt(&history).expect("repair prompt");
        assert!(prompt.starts_with("[codefactory_command_recovery]"));
        assert!(prompt.contains("command_not_found"));
        assert!(prompt.contains("不要原样重试"));
    }

    #[tokio::test]
    async fn command_failure_envelope_survives_file_sqlite_restart() {
        use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

        let temp = tempfile::tempdir().expect("temp sqlite directory");
        let database = temp.path().join("command-recovery.db");
        let options = SqliteConnectOptions::new()
            .filename(&database)
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone())
            .await
            .expect("open file sqlite");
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
        .expect("create tool_calls");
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
        .expect("create messages");

        crate::trajectory::record_tool_call_started(
            &pool,
            "session-restart",
            "assistant-restart",
            "call-restart",
            "bash",
            &serde_json::json!({"command": "old-skill-cli run"}),
        )
        .await
        .expect("record command start");
        crate::trajectory::record_terminal_tool_outcome(
            &pool,
            "session-restart",
            "call-restart",
            "error",
            None,
            Some("zsh: command not found: old-skill-cli"),
            9,
        )
        .await
        .expect("record command error");
        crate::trajectory::record_tool_call_metadata(
            &pool,
            "session-restart",
            "call-restart",
            &serde_json::json!({
                "code": "command_not_found",
                "recoverable": true,
                "system_owned": true,
                "command_repair_required": true,
                "command_fingerprint": "persisted-digest",
                "effective_timeout_sec": 300,
                "stage": "diagnostic_required"
            }),
        )
        .await
        .expect("record command metadata");
        pool.close().await;

        let reopened = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .expect("reopen file sqlite");
        let content: String = sqlx::query_scalar(
            "SELECT content FROM messages
             WHERE session_id = 'session-restart' AND role = 'tool'",
        )
        .fetch_one(&reopened)
        .await
        .expect("load replay envelope after restart");
        let history = vec![stored_message("tool", &content, None)];
        let prompt = replayed_command_repair_prompt(&history).expect("repair prompt after restart");
        assert!(prompt.contains("command_not_found"));
        assert!(prompt.contains("persisted-digest"));
        assert!(prompt.contains("不要原样重试"));
        reopened.close().await;
    }

    #[test]
    fn provider_payload_repairs_missing_tool_result_before_user_message() {
        let repaired = repair_openai_tool_protocol(vec![
            provider_message(
                "assistant",
                Some(vec![provider_tool_call("call-missing")]),
                None,
            ),
            provider_message("user", None, None),
        ]);

        assert_eq!(repaired.len(), 3);
        assert_eq!(repaired[1].role, "tool");
        assert_eq!(repaired[1].tool_call_id.as_deref(), Some("call-missing"));
        assert_eq!(repaired[2].role, "user");
    }

    #[test]
    fn provider_payload_repairs_only_missing_result_for_multi_tool_assistant() {
        let repaired = repair_openai_tool_protocol(vec![
            provider_message(
                "assistant",
                Some(vec![
                    provider_tool_call("call-a"),
                    provider_tool_call("call-b"),
                ]),
                None,
            ),
            provider_message("tool", None, Some("call-a")),
            provider_message("user", None, None),
        ]);

        let tool_ids: Vec<_> = repaired
            .iter()
            .filter(|message| message.role == "tool")
            .filter_map(|message| message.tool_call_id.as_deref())
            .collect();
        assert_eq!(tool_ids, vec!["call-a", "call-b"]);
        assert_eq!(
            repaired.last().map(|message| message.role.as_str()),
            Some("user")
        );
    }

    #[test]
    fn provider_payload_drops_orphan_tool_result() {
        let repaired = repair_openai_tool_protocol(vec![
            provider_message("system", None, None),
            provider_message("tool", None, Some("call-orphan")),
            provider_message("user", None, None),
        ]);

        assert_eq!(repaired.len(), 2);
        assert!(repaired.iter().all(|message| message.role != "tool"));
    }

    #[test]
    fn provider_payload_drops_empty_and_duplicate_tool_call_ids() {
        let repaired = repair_openai_tool_protocol(vec![
            provider_message(
                "assistant",
                Some(vec![
                    provider_tool_call(""),
                    provider_tool_call("call-a"),
                    provider_tool_call("call-a"),
                ]),
                None,
            ),
            provider_message("user", None, None),
        ]);

        let assistant_calls = repaired[0].tool_calls.as_deref().unwrap();
        assert_eq!(assistant_calls.len(), 1);
        assert_eq!(assistant_calls[0].id, "call-a");
        assert_eq!(
            repaired
                .iter()
                .filter(|message| message.role == "tool")
                .count(),
            1
        );
    }

    #[test]
    fn desktop_edit_path_activates_interactive_compatibility_scan_gate() {
        let mut gate = CompletionGate::new_for_instruction(
            false,
            "修复 runtime 升级后已移除 API 的源码兼容问题。",
        );
        let mut progress = ProgressTracker::new(8);
        let mut sequence = 0;
        record_completion_outcome(
            &mut gate,
            &mut progress,
            &mut sequence,
            Path::new("/workspace"),
            "t",
            &tool_result(
                "edit_file",
                &serde_json::json!({
                    "path": "/workspace/compatdemo/service.py",
                    "old_string": "rt.old_value(value)",
                    "new_string": "rt.new_value(value)"
                }),
                "Edited /workspace/compatdemo/service.py",
                false,
            ),
        );

        let evidence = gate.evidence();
        assert_eq!(evidence.required_source_scan_extensions, vec![".py"]);
        assert!(evidence
            .blockers
            .iter()
            .any(|blocker| blocker.contains("clean repository-wide residual scan")));

        let fragile_scan = serde_json::json!({
            "command": "cd /workspace && result=$(grep -r --include='*.py' 'old_value' compatdemo/ tests/ 2>&1); rc=$?; if [ $rc -gt 1 ]; then exit $rc; elif [ $rc -eq 0 ]; then exit 1; else echo 'CLEAN: no old_value references'; fi"
        });
        assert!(autonomous_budget_denial(
            AgentMode::Interactive,
            64,
            &evidence,
            "bash",
            &fragile_scan,
            Path::new("/workspace"),
        )
        .is_some());
    }

    #[test]
    fn completion_finalization_disables_openai_tools() {
        let (tools, tool_choice) = openai_tool_controls(&[], false);

        assert!(tools.is_none());
        assert_eq!(tool_choice, serde_json::json!("none"));
    }

    #[test]
    fn completion_recovery_requires_an_openai_tool_call() {
        let definitions = tools::all_definitions();

        let (tools, tool_choice) = openai_tool_controls(&definitions, true);
        assert_eq!(tools.as_ref().map(Vec::len), Some(definitions.len()));
        assert_eq!(tool_choice, serde_json::json!("required"));

        let (_, normal_choice) = openai_tool_controls(&definitions, false);
        assert_eq!(normal_choice, serde_json::json!("auto"));
    }

    #[test]
    fn completion_finalization_selects_an_empty_tool_surface() {
        let definitions = tools::all_definitions();

        assert!(active_tool_definitions(&definitions, true).is_empty());
        assert_eq!(
            active_tool_definitions(&definitions, false).len(),
            definitions.len()
        );
    }

    #[test]
    fn incomplete_openai_sse_stream_is_rejected() {
        let error = validate_openai_sse_completion(false, 0, 0).unwrap_err();
        assert!(error.contains("[DONE]"));
    }

    #[test]
    fn malformed_or_partial_openai_sse_stream_is_rejected() {
        assert!(validate_openai_sse_completion(true, 0, 1).is_err());
        assert!(validate_openai_sse_completion(true, 8, 0).is_err());
    }
}

/// M214 — prompt prefix stability for provider prefix caching.
///
/// DeepSeek (and every other provider that bills a cached prefix) only gets a
/// cache hit when the request's **longest common prefix** with the previous
/// request is reused. A single byte of churn near the top of the system prompt
/// destroys the whole hit, so the order in which we render prompt sections is
/// a cost contract, not cosmetic.
///
/// The module lives inline here (not in its own product file) so the prompt
/// prefix contract is owned by the same file that assembles the prompt.
pub mod prefix_stability {
    // SPDX-License-Identifier: Apache-2.0
    //! M214 — prompt prefix stability for provider prefix caching.
    //!
    //! DeepSeek (and every other provider that bills a cached prefix) only gets a
    //! cache hit when the request's **longest common prefix** with the previous
    //! request is reused. A single byte of churn near the top of the system prompt
    //! destroys the whole hit, so the order in which we render prompt sections is
    //! a cost contract, not cosmetic:
    //!
    //! stable → volatile. Persona, contracts, tool definitions and project
    //! knowledge come first; anything that varies per request (the current date and
    //! time zone) is rendered **last** and at a precision that survives a long
    //! session.
    //!
    //! This module owns the volatile tail plus the cache-hit diagnostics.

    /// Health-check threshold: report a problem when more than 20% of calls in the
    /// observed window broke the prefix cache.
    pub const CACHE_BREAK_ALERT_RATIO: f64 = 0.20;

    /// A call counts as reusing the prefix when its cached tokens are at least this
    /// share of the previous call's total input.
    pub const CACHE_REUSE_DEMAND_RATIO: f64 = 0.8;

    /// Heading of the volatile tail block. Everything before it must stay
    /// byte-stable for the whole session.
    pub const VOLATILE_TIME_MARKER: &str = "# Current Local Date";

    /// The volatile tail: the current local **date**, its zone and UTC offset.
    ///
    /// Date precision is deliberate. A `HH:MM:SS` clock inside the prompt head
    /// changes on every call, so no request ever shares a cached prefix with the
    /// previous one (M214: 25 minutes / ¥7 with cached tokens ≈ 0). A date changes
    /// the prefix at most once per day, so a long session keeps one stable prefix.
    /// Anything that truly needs the exact wall clock reads it from a tool.
    pub fn volatile_time_block(now: chrono::DateTime<chrono::Local>, zone: &str) -> String {
        format!(
            "{VOLATILE_TIME_MARKER}\n\
             Current local date: {}\n\
             User time zone: {}\n\
             UTC offset: {}\n\
             IANA zone: {}\n\
             This block is the only per-request value in the prompt and is rendered last, so \
             everything above it stays a reusable provider prefix. Do not restate the date or \
             time in user-facing prose unless the user asked for it; when an exact clock time is \
             needed, read it from a tool instead of guessing.",
            now.format("%Y-%m-%d"),
            zone,
            now.format("%:z"),
            zone,
        )
    }

    /// [`volatile_time_block`] for the current instant and the system IANA zone.
    pub fn volatile_time_context() -> String {
        let now = chrono::Local::now();
        let zone =
            iana_time_zone::get_timezone().unwrap_or_else(|_| "system local time zone".into());
        volatile_time_block(now, &zone)
    }

    /// Stable contract text that replaces the old "here is the current clock"
    /// section. Byte-identical on every request.
    pub const USER_VISIBLE_TIME_CONTRACT: &str = "# User-Visible Time\n\
         The current local date, time zone and UTC offset are rendered at the very end of this \
         system prompt (the final `Current Local Date` block); read them from there and never \
         invent a date or a clock time.\n\
         Default to the user's local time in progress updates, waits, ETAs, and summaries.\n\
         Do not show raw UTC/API timestamps in normal user-facing prose; convert them to the \
         user's local time first.\n\
         Mention UTC only when the user asks for raw evidence, audit details, or exact API/log fields.";

    /// Number of leading wire messages `next` shares byte-for-byte with `previous`.
    ///
    /// Providers cache by prompt prefix, so a rendered request is only cheap when
    /// this equals `previous.len()` (the new request merely *appends*). A smaller
    /// value means an already-sent message was rewritten mid-session — the one
    /// legal cause is an explicit compaction point.
    ///
    /// This is the R2/R3 assertion API: it makes "the request only grew" a
    /// checkable claim (byte-compared wire messages) instead of an assumption.
    /// The production-facing view of the same fact is
    /// [`CacheDiagnostics`] / [`UsageSample::cache_hit_ratio`], fed from
    /// `model_usage_events`.
    #[allow(dead_code)]
    pub fn shared_message_prefix(
        previous: &[codefactory_agent_loop::types::ChatMessage],
        next: &[codefactory_agent_loop::types::ChatMessage],
    ) -> usize {
        let mut shared = 0;
        for (before, after) in previous.iter().zip(next.iter()) {
            let same = match (serde_json::to_string(before), serde_json::to_string(after)) {
                (Ok(left), Ok(right)) => left == right,
                _ => false,
            };
            if !same {
                break;
            }
            shared += 1;
        }
        shared
    }

    /// One model call's token accounting, as recorded in `model_usage_events`.
    #[derive(Debug, Clone, Copy, Default, PartialEq)]
    pub struct UsageSample {
        pub input_tokens: i64,
        pub cached_tokens: i64,
    }

    impl UsageSample {
        pub fn new(input_tokens: i64, cached_tokens: i64) -> Self {
            Self {
                input_tokens,
                cached_tokens,
            }
        }

        /// Share of this call's input that hit the provider cache (0.0–1.0).
        pub fn cache_hit_ratio(&self) -> f64 {
            if self.input_tokens <= 0 {
                return 0.0;
            }
            (self.cached_tokens.max(0) as f64 / self.input_tokens as f64).clamp(0.0, 1.0)
        }
    }

    /// Whether a call broke the prefix: it reused less than
    /// [`CACHE_REUSE_DEMAND_RATIO`] of what the previous call already sent.
    pub fn breaks_prefix(previous_input_tokens: i64, sample: UsageSample) -> bool {
        if previous_input_tokens <= 0 {
            return false;
        }
        let demanded = previous_input_tokens as f64 * CACHE_REUSE_DEMAND_RATIO;
        (sample.cached_tokens.max(0) as f64) < demanded
    }

    /// Aggregate cache health over an ordered run of calls.
    #[derive(Debug, Clone, Copy, Default, PartialEq)]
    pub struct CacheDiagnostics {
        pub calls: usize,
        pub breaks: usize,
        pub cached_tokens: i64,
        pub input_tokens: i64,
    }

    impl CacheDiagnostics {
        /// Diagnose an ordered (oldest → newest) run of calls belonging to one
        /// session. The first call cannot break the prefix: there is nothing to
        /// reuse yet.
        pub fn from_samples(samples: &[UsageSample]) -> Self {
            let mut diagnostics = Self::default();
            let mut previous_input = 0i64;
            for (index, sample) in samples.iter().enumerate() {
                diagnostics.calls += 1;
                diagnostics.input_tokens += sample.input_tokens.max(0);
                diagnostics.cached_tokens += sample.cached_tokens.max(0);
                if index > 0 && breaks_prefix(previous_input, *sample) {
                    diagnostics.breaks += 1;
                }
                previous_input = sample.input_tokens;
            }
            diagnostics
        }

        /// Fraction of calls that broke the prefix (0.0–1.0).
        pub fn break_ratio(&self) -> f64 {
            if self.calls == 0 {
                return 0.0;
            }
            self.breaks as f64 / self.calls as f64
        }

        /// Overall cache-hit share of all input tokens in the window.
        pub fn cache_hit_ratio(&self) -> f64 {
            if self.input_tokens <= 0 {
                return 0.0;
            }
            (self.cached_tokens.max(0) as f64 / self.input_tokens as f64).clamp(0.0, 1.0)
        }

        /// Health check: the observed break rate is above
        /// [`CACHE_BREAK_ALERT_RATIO`].
        pub fn exceeds_alert_threshold(&self) -> bool {
            self.break_ratio() > CACHE_BREAK_ALERT_RATIO
        }
    }

    #[cfg(test)]
    mod tests {
        use super::super::{render_system_prompt_at, stable_system_prompt_for, AgentMode};
        use super::{
            breaks_prefix, shared_message_prefix, CacheDiagnostics, UsageSample,
            VOLATILE_TIME_MARKER,
        };
        use chrono::{Local, TimeZone};
        use codefactory_agent_loop::types::{ChatMessage, MessageContent};
        use std::path::Path;

        fn at(hour: u32, minute: u32) -> chrono::DateTime<Local> {
            Local
                .with_ymd_and_hms(2026, 10, 31, hour, minute, 0)
                .single()
                .expect("valid local instant")
        }

        fn at_day(day: u32) -> chrono::DateTime<Local> {
            Local
                .with_ymd_and_hms(2026, 10, day, 9, 0, 0)
                .single()
                .expect("valid local instant")
        }

        fn cwd() -> &'static Path {
            Path::new("/projects/CodeFactory")
        }

        fn render(now: chrono::DateTime<Local>) -> String {
            render_system_prompt_at(AgentMode::Interactive, cwd(), now, "Asia/Singapore")
        }

        /// Find a `HH:MM:SS` wall clock in `text`.
        fn find_wall_clock(text: &str) -> Option<String> {
            let chars: Vec<char> = text.chars().collect();
            let digit = |c: char| c.is_ascii_digit();
            for i in 0..chars.len().saturating_sub(7) {
                if digit(chars[i])
                    && digit(chars[i + 1])
                    && chars[i + 2] == ':'
                    && digit(chars[i + 3])
                    && digit(chars[i + 4])
                    && chars[i + 5] == ':'
                    && digit(chars[i + 6])
                    && digit(chars[i + 7])
                {
                    return Some(chars[i..i + 8].iter().collect());
                }
            }
            None
        }

        /// R1: no second-precision clock anywhere in the rendered system prompt.
        ///
        /// Measured root cause of M214: the old head carried `11:26:13`, so every
        /// call of a 25-minute session shared zero cached prefix.
        #[test]
        fn rendered_system_prompt_carries_no_wall_clock() {
            let prompt = render(at(11, 26));
            assert!(
                find_wall_clock(&prompt).is_none(),
                "system prompt contains a second-precision clock ({:?}), which breaks the provider \
                 prefix cache on every call",
                find_wall_clock(&prompt)
            );
        }

        /// R1: the volatile block is the last section, so everything above it is a
        /// reusable prefix.
        #[test]
        fn volatile_time_block_is_the_last_section() {
            let prompt = render(at(11, 26));
            let start = prompt
                .find(VOLATILE_TIME_MARKER)
                .expect("system prompt must end with the volatile date block");
            let headings_after = prompt[start..]
                .lines()
                .filter(|l| l.starts_with("# "))
                .count();
            assert_eq!(
                headings_after, 1,
                "the volatile block must be the final section; {headings_after} headings follow it, \
                 so any later stable section is pushed out of the cached prefix"
            );
        }

        /// R3 (cross-turn): two requests 25 minutes apart on the same day render a
        /// byte-identical system prompt, so the second request reuses the first
        /// request's whole prefix.
        #[test]
        fn same_day_requests_render_an_identical_system_prompt() {
            assert_eq!(
                render(at(9, 0)),
                render(at(9, 25)),
                "a 25-minute gap inside one day must not change a single byte of the system prompt"
            );
        }

        /// R1: date rollover is the only legitimate prompt change — and it is
        /// confined to the volatile tail.
        #[test]
        fn date_rollover_changes_only_the_volatile_tail() {
            let first = render(at_day(31));
            let second = render(at_day(30));
            assert_ne!(first, second, "the date itself must still reach the model");
            let head = |prompt: &str| {
                prompt[..prompt.find(VOLATILE_TIME_MARKER).expect("marker")].to_string()
            };
            assert_eq!(
                head(&first),
                head(&second),
                "everything above the volatile block must survive a date rollover unchanged"
            );
        }

        /// The stable core must not depend on the clock at all.
        #[test]
        fn stable_core_ignores_the_time_of_day() {
            let core = stable_system_prompt_for(AgentMode::Interactive, cwd());
            assert!(!core.contains(VOLATILE_TIME_MARKER));
            assert!(find_wall_clock(&core).is_none());
            assert!(
                core.contains("# User-Visible Time"),
                "the stable core still has to carry the user-visible time contract"
            );
        }

        /// R2/R3 (cross-turn): the next turn only *appends*; the shared prefix is
        /// every message the previous request already sent.
        #[test]
        fn next_turn_appends_to_the_previous_request() {
            let system_first = render(at(9, 0));
            let system_next = render(at(9, 25));
            let first = vec![
                message("system", &system_first),
                message("user", "fix the failing test"),
                message("assistant", "looking at it"),
            ];
            let mut next = first.clone();
            next[0] = message("system", &system_next);
            next.push(message("user", "and then run the suite"));

            assert_eq!(
                shared_message_prefix(&first, &next),
                first.len(),
                "turn two must reuse the entire turn-one request as its prefix"
            );
        }

        /// R3 (automatic recovery round): retrying a failed call re-sends the same
        /// request, so the recovery round is a full cache hit instead of a second
        /// full-price call.
        #[test]
        fn automatic_recovery_round_resends_the_identical_prefix() {
            let request = vec![
                message("system", &render(at(9, 0))),
                message("user", "run the tests"),
            ];
            let retry = request.clone();
            assert_eq!(
                shared_message_prefix(&request, &retry),
                request.len(),
                "a recovery round must replay the exact same prefix"
            );
        }

        /// R2: rewriting an already-sent message is detected, not silently assumed
        /// to be cacheable. Compaction is the explicit, intentional exception.
        #[test]
        fn rewritten_history_is_visible_as_a_prefix_break() {
            let request = vec![
                message("system", &render(at(9, 0))),
                message("user", "long task"),
                message("assistant", "big tool output"),
                message("tool", "very long output body"),
            ];
            // Compaction collapses the middle of the history.
            let compacted = vec![
                request[0].clone(),
                message("user", "long task"),
                message("assistant", "summarised tool output"),
            ];
            assert_eq!(
                shared_message_prefix(&request, &compacted),
                2,
                "a rewritten message must be reported as the first divergence"
            );
        }

        /// R4: a run where the provider cached nothing is flagged; a healthy run is
        /// not. The break definition matches the M214 acceptance criterion
        /// (`cached < previous input × 0.8`).
        #[test]
        fn cache_diagnostics_flag_a_broken_prefix_run() {
            let broken = CacheDiagnostics::from_samples(&[
                UsageSample::new(10_000, 0),
                UsageSample::new(12_000, 0),
                UsageSample::new(14_000, 0),
                UsageSample::new(16_000, 2_000),
            ]);
            assert_eq!(broken.calls, 4);
            assert_eq!(broken.breaks, 3, "the first call cannot break anything");
            assert!(
                broken.exceeds_alert_threshold(),
                "0% cache reuse must alert"
            );
            assert!(
                broken.cache_hit_ratio() < 0.05,
                "a run that cached almost nothing must report a near-zero hit ratio, got {}",
                broken.cache_hit_ratio()
            );

            let healthy = CacheDiagnostics::from_samples(&[
                UsageSample::new(10_000, 0),
                UsageSample::new(12_000, 10_000),
                UsageSample::new(14_000, 12_500),
                UsageSample::new(16_000, 15_000),
            ]);
            assert_eq!(healthy.breaks, 0);
            assert!(!healthy.exceeds_alert_threshold());
            assert!(healthy.cache_hit_ratio() > 0.7);
        }

        /// R4: the exact boundary of the break rule.
        #[test]
        fn break_threshold_matches_the_acceptance_criterion() {
            // previous input 10_000 → 80% demand = 8_000 cached tokens.
            assert!(breaks_prefix(10_000, UsageSample::new(10_000, 7_999)));
            assert!(!breaks_prefix(10_000, UsageSample::new(10_000, 8_000)));
            assert!(!breaks_prefix(0, UsageSample::new(10_000, 0)));
        }

        fn message(role: &str, text: &str) -> ChatMessage {
            ChatMessage {
                role: role.into(),
                content: MessageContent::Text(text.into()),
                tool_calls: None,
                tool_call_id: None,
                name: None,
                reasoning_content: None,
            }
        }
    }
}
