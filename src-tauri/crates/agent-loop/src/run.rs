// SPDX-License-Identifier: Apache-2.0
//! Loop-level config + outcome (keystone slice 4.2).
//!
//! [`RunConfig`] carries the knobs that differ per surface but must NOT be
//! hardcoded per loop copy: the finalization policy, the gate's benchmark flag,
//! the progress-tracker window, and whether a wall budget applies. [`RunOutcome`]
//! is what `run_agent_loop` RETURNS — the terminal `finished` contract
//! (`final_text` + serialized `CompletionEvidence` + usage) is a typed return
//! value, NOT an `EventSink` event, so the sidecar's `finished` JSONL and its
//! contract-hash handshake never pollute the desktop `StreamEvent` UI stream.
//!
//! Provisional: nothing consumes these yet (the loop body lands in slice 4.6).

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use codefactory_agent_core::CompletionEvidence;

use crate::events::EventSink;
use crate::journal::{PersistError, Persistence, RecoveryAttemptRow, UsageRow};
use crate::services::PermissionOutcome;
use crate::tool::ToolError;
use crate::transport::TransportError;
use crate::types::{ToolCall, Usage};

/// The suffix of `tool_calls` from `start` onward when the run is cancelled,
/// else `None`. The load is `SeqCst` — cooperative cancellation depends on it,
/// and index-0 vs index-N of the returned slice drives the cancelled-vs-skipped
/// message split. Shared by both provider loops (keystone slice 4.6b).
pub fn cancelled_tool_suffix<'a>(
    cancel: Option<&Arc<AtomicBool>>,
    tool_calls: &'a [ToolCall],
    start: usize,
) -> Option<&'a [ToolCall]> {
    cancel
        .is_some_and(|flag| flag.load(Ordering::SeqCst))
        .then(|| &tool_calls[start..])
}

/// Whether the run's shared cancel flag is set (`SeqCst`). Cooperative
/// cancellation depends on the ordering + the flag being the SAME `Arc` shared
/// with the transport and permission gateway.
pub fn is_cancelled(cancel: Option<&Arc<AtomicBool>>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::SeqCst))
}

/// M30 — complete as soon as the run's cooperative stop flag is raised.
///
/// A tool already in flight is the one thing `is_cancelled` at the top of a
/// round cannot stop: the round is past its checks and parked on the tool's
/// future. Racing that future against this wait is what makes a stop reach
/// *inside* the running command, so an unfinished call is recorded as cancelled
/// and the process does not outlive the task. With no flag attached (non-chat
/// runs) it never completes, and the race degenerates to a plain await.
async fn wait_for_cancellation(cancel: Option<Arc<AtomicBool>>) {
    let Some(flag) = cancel else {
        return std::future::pending::<()>().await;
    };
    loop {
        if flag.load(Ordering::SeqCst) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

/// The stable request id for a round's usage row: `"{usage_run_id}:{iteration}"`.
/// ONE formula source ties the assistant-message row and the usage row so the
/// INSERT-OR-IGNORE idempotency (retry/resume) keys identically.
pub fn usage_request_id(usage_run_id: &str, iteration: usize) -> String {
    format!("{usage_run_id}:{iteration}")
}

/// The per-run identity a usage row needs, pre-derived by the surface so the
/// shared usage recorder carries no bin types (`ApiStyle`/`UsageSurface` stay in
/// the bin — `is_chatgpt`/`surface` arrive as a bool/String).
#[derive(Debug, Clone)]
pub struct UsageIdentity {
    pub session_id: String,
    pub endpoint_name: String,
    pub model_id: String,
    pub base_url: String,
    pub usage_run_id: String,
    pub surface: String,
    pub task_id: Option<String>,
    pub anonymous: bool,
    pub is_chatgpt: bool,
}

fn usage_identity_for_route(
    base: &UsageIdentity,
    route: Option<&crate::transport::EffectiveRoute>,
) -> UsageIdentity {
    let Some(route) = route else {
        return base.clone();
    };
    UsageIdentity {
        endpoint_name: route.endpoint_name.clone(),
        model_id: route.model_id.clone(),
        base_url: route.base_url.clone(),
        is_chatgpt: route.is_chatgpt,
        ..base.clone()
    }
}

async fn persist_route_change(
    persistence: &dyn Persistence,
    events: &dyn EventSink,
    route_change: Option<&crate::transport::RouteChange>,
) -> Result<(), LoopError> {
    let Some(change) = route_change else {
        return Ok(());
    };
    // M272: while the original route stays unusable (quota cap, cooling
    // primary) the transport re-derives the SAME switch on every round, so the
    // raw persist wrote the notice once per model call. Announce one switch
    // once per session: the marker is the from→to pair plus the reason, so a
    // different reason (cap reset, provider recovered) or a switch back is new
    // information and still gets its own notice.
    let marker = route_change_marker(change);
    let written = persistence
        .persist_gate_message_once(&marker, &change.notice, "turn_notice")
        .await?;
    if !written {
        return Ok(());
    }
    events.emit(crate::types::StreamEvent::CompletionGateAction {
        kind: "turn_notice".into(),
        detail: change.notice.clone(),
    });
    Ok(())
}

/// Stable, user-invisible dedupe key for one route switch (M272). Kept out of
/// the notice text; whitespace inside the reason is collapsed so two renderings
/// of the same reason do not read as two switches.
fn route_change_marker(change: &crate::transport::RouteChange) -> String {
    let reason = change.reason.split_whitespace().collect::<Vec<_>>().join(" ");
    format!(
        "route-switch:{}:{}->{}:{}|{reason}",
        change.from_endpoint, change.from_model, change.to_endpoint, change.to_model
    )
}

/// Assemble + persist one round's usage row, and fire the cost-UI ping ONLY on a
/// newly-written row. Anonymous runs and (0,0)-token rounds are skipped BEFORE
/// assembly. Cost/provider derivation: ChatGPT → subscription, local endpoint →
/// local, a finite provider cost → provider_actual, else unknown. Moved out of
/// the bin loop (keystone slice 4.6b) so both the desktop method and the shared
/// loop share ONE implementation.
pub async fn record_usage_event_for_round(
    persistence: &dyn Persistence,
    events: &dyn EventSink,
    identity: &UsageIdentity,
    usage: &Usage,
    iteration: usize,
) {
    if identity.anonymous || (usage.prompt_tokens == 0 && usage.completion_tokens == 0) {
        return;
    }
    let local_endpoint = {
        let base = identity.base_url.to_ascii_lowercase();
        base.contains("127.0.0.1")
            || base.contains("localhost")
            || base.contains("0.0.0.0")
            || base.starts_with("http://[::1]")
    };
    let (provider, actual_cost_usd, cost_source) = if identity.is_chatgpt {
        ("chatgpt".to_string(), None, "subscription".to_string())
    } else if local_endpoint {
        (identity.endpoint_name.clone(), None, "local".to_string())
    } else if let Some(cost) = usage
        .cost
        .filter(|value| value.is_finite() && *value >= 0.0)
    {
        let provider = if identity.base_url.contains("openrouter.ai") {
            "openrouter".to_string()
        } else {
            identity.endpoint_name.clone()
        };
        (provider, Some(cost), "provider_actual".to_string())
    } else {
        (identity.endpoint_name.clone(), None, "unknown".to_string())
    };
    let row = UsageRow {
        request_id: usage_request_id(&identity.usage_run_id, iteration),
        session_id: &identity.session_id,
        task_id: identity.task_id.clone(),
        surface: &identity.surface,
        provider,
        endpoint: &identity.endpoint_name,
        model: &identity.model_id,
        input_tokens: usage.prompt_tokens as i64,
        output_tokens: usage.completion_tokens as i64,
        reasoning_tokens: usage
            .completion_tokens_details
            .as_ref()
            .map_or(0, |details| details.reasoning_tokens as i64),
        cached_tokens: usage
            .prompt_tokens_details
            .as_ref()
            .map_or(0, |details| details.cached_tokens as i64),
        actual_cost_usd,
        cost_source,
    };
    match persistence.record_usage(row).await {
        Ok(true) => events.usage_recorded(&identity.session_id),
        Ok(false) => {}
        Err(error) => tracing::warn!("failed to record request usage: {error}"),
    }
}

/// The error `run_agent_loop` returns (keystone slice 4.6). Every arm's
/// `Display` is the underlying error verbatim, so a desktop adapter can map it
/// to `AppError::Other(e.to_string())` byte-for-byte, and the loop's
/// context-overflow / vision greps (which read a `TransportError`'s verbatim
/// `Display`) still work through the `Transport` arm. The loop body switches its
/// transport calls onto `complete()` in slice 4.6 sub-step 7; `run_agent_loop`
/// starts returning this in sub-step 8.
#[derive(Debug)]
pub enum LoopError {
    Transport(TransportError),
    Persist(PersistError),
    Tool(ToolError),
}

impl std::fmt::Display for LoopError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LoopError::Transport(e) => write!(f, "{e}"),
            LoopError::Persist(e) => write!(f, "{e}"),
            LoopError::Tool(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for LoopError {}

impl From<TransportError> for LoopError {
    fn from(e: TransportError) -> Self {
        LoopError::Transport(e)
    }
}

impl From<PersistError> for LoopError {
    fn from(e: PersistError) -> Self {
        LoopError::Persist(e)
    }
}

impl From<ToolError> for LoopError {
    fn from(e: ToolError) -> Self {
        LoopError::Tool(e)
    }
}

/// How the loop finalizes a turn. Desktop maps `AgentMode`; the sidecar adds a
/// `Benchmark` arm that must reproduce its 2-way completed/recovery branch
/// byte-for-byte (hardest-problem #2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinalizationPolicy {
    /// Chat surface: the provisional text may be displayed, but unmet evidence
    /// remains a system-owned `failed_internal` business outcome.
    ReleaseWithWarning,
    /// Autonomous/subagent: block + Error on unmet evidence, scheduler respawns.
    BlockOnIncomplete,
    /// Terminal-Bench sidecar: 2-way completed/recovery (no release-with-warning).
    Benchmark,
}

/// Current intent envelope used while evaluating each requested action.
/// Surfaces re-evaluate it for every user message and steer; it is not a fixed
/// lifetime lock for a root turn. Permissions may narrow an allowed action but
/// cannot widen explicit user constraints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnCapability {
    /// Strict read-only delegated task: zero workspace mutations allowed
    /// (no planning-doc exception and no write/edit tools exposed).
    StrictReadOnly,
    /// Interactive review / planning turn: product mutations are denied while
    /// persisting planning documents under `docs/**/*.md` remains allowed.
    ReviewOnly,
    Implement,
    Deliver,
}

impl TurnCapability {
    /// True for any read-only capability ceiling (`StrictReadOnly` or `ReviewOnly`).
    pub const fn is_read_only(self) -> bool {
        matches!(self, Self::StrictReadOnly | Self::ReviewOnly)
    }

    /// Return the narrower of two capability ceilings
    /// (`StrictReadOnly < ReviewOnly < Implement < Deliver`).
    pub const fn min_ceiling(self, other: Self) -> Self {
        match (self, other) {
            (Self::StrictReadOnly, _) | (_, Self::StrictReadOnly) => Self::StrictReadOnly,
            (Self::ReviewOnly, _) | (_, Self::ReviewOnly) => Self::ReviewOnly,
            (Self::Implement, _) | (_, Self::Implement) => Self::Implement,
            (Self::Deliver, Self::Deliver) => Self::Deliver,
        }
    }
}

/// Per-run configuration that the surface supplies; keeps divergent constants
/// (gate benchmark flag, tracker window, recovery limit, wall budget) explicit
/// instead of forked per copy. The usage-attribution identity + flags live here
/// too so the loop names no bin enum (`ApiStyle`/`UsageSurface` are pre-derived
/// to `is_chatgpt`/`surface`).
#[derive(Debug, Clone)]
pub struct RunConfig {
    pub finalization: FinalizationPolicy,
    pub turn_capability: TurnCapability,
    /// `CompletionGate` benchmark mode: false (desktop) / true (sidecar).
    pub gate_benchmark: bool,
    /// `ProgressTracker` window: 8 (desktop) / 4 (sidecar).
    pub progress_window: usize,
    /// Max recovery attempts before the finalization policy applies.
    pub recovery_limit: u32,
    /// Iteration ceiling for this run.
    pub max_iterations: usize,
    /// Whether the autonomous round budget constrains tools this run
    /// (Interactive = false).
    pub wall_budget_applies: bool,
    /// Whether to compress history + emergency-recompress on overflow before
    /// each send (OpenAI/ChatGPT=true; Anthropic=false — it never elides).
    pub context_compression: bool,
    /// Whether to reactively back off + retry on a transient provider overload
    /// (Anthropic=true; OpenAI=false).
    pub overload_backoff: bool,
    /// Two bounded delays after the first and second replay-safe overload.
    /// A third overload always returns control to durable Provider recovery;
    /// surfaces may inject zero delays in deterministic tests.
    pub overload_retry_delays: [std::time::Duration; 2],
    /// Deny further READ-ONLY calls once the read-only allowance is spent
    /// (keystone slice 4.8c b5). The eval sidecar enables it; the desktop does
    /// not, so its behaviour is unchanged.
    pub inspection_budget: bool,
    /// Push the model's REJECTED draft into history before the recovery prompt
    /// (keystone slice 4.8c b12). The sidecar does; the desktop does not — its
    /// UI already collapses the rejected candidate.
    pub replay_rejected_draft: bool,
    /// Periodic coalesced activity refresh while one backend tool future is
    /// still pending. `None` disables heartbeats for non-interactive surfaces.
    pub tool_heartbeat_interval: Option<std::time::Duration>,
    /// When a pending tool becomes a user-visible long wait.
    pub long_tool_wait_threshold: std::time::Duration,
    /// M193：卡住检测的「无新证据」上限——连续这么多次工具调用都没有产生新
    /// 结果时才给出收敛提示。`None` 关闭检测。
    ///
    /// 这里**不再是固定次数阈值**：调用次数本身不构成提示理由，正常的 40+
    /// 步长任务不会再被打断；只有可观察的循环特征才算卡住。
    ///
    /// 字段名沿用旧标识符 `tool_amplification_threshold`：`RunConfig` 用结构体
    /// 字面量构造，改名会波及 `agent-headless`、`delivery_scenario_repair` 等
    /// 未被 `scenario-registry.json` 的 `change_patterns` 覆盖的产品文件，而该
    /// 注册表属于逐字节 trust root，普通 PR 不得自改。语义以本节注释为准。
    pub tool_amplification_threshold: Option<usize>,
    // Usage-attribution identity + working dir (all constant for the run).
    pub session_id: String,
    pub endpoint_name: String,
    pub model_id: String,
    pub base_url: String,
    pub usage_run_id: String,
    pub surface: String,
    pub task_id: Option<String>,
    pub anonymous: bool,
    pub is_chatgpt: bool,
    pub cwd: std::path::PathBuf,
}

/// The per-turn data the surface pre-builds before the loop: the assembled
/// history+system, the tool schema, the resolved instructions, and the shared
/// cancel flag. `run_agent_loop` never sees `storage::Message` or attachments.
pub struct LoopInputs {
    pub messages: Vec<crate::types::ChatMessage>,
    pub system_prompt: String,
    pub tool_defs: Vec<crate::types::ToolDefinition>,
    pub completion_instruction: String,
    pub fact_check_instruction: String,
    pub audit_session_id: String,
    pub root_turn_id: Option<String>,
    pub mutation_permit: Option<crate::tool::MutationPermit>,
    pub knowledge_library_ids: Option<Vec<String>>,
    pub cancel: Option<Arc<AtomicBool>>,
}

/// The eight capability seams + fact-checker the loop drives, as trait objects.
/// Every `AppHandle`-owning concrete impl is built by the bin adapter and erased
/// here, so `run_agent_loop` links no `tauri` (#166).
pub struct LoopServices {
    pub transport: Arc<dyn crate::transport::ModelTransport>,
    pub tools: Arc<dyn crate::tool::ToolBackend>,
    pub persistence: Arc<dyn Persistence>,
    pub events: Arc<dyn EventSink>,
    pub budget: Arc<dyn crate::journal::Budget>,
    /// How the prompt is kept inside the context budget. Desktop supplies
    /// `DefaultCompressor` (token-based elision, today's behaviour); the eval
    /// sidecar supplies its char-budget digest so its scores don't move.
    pub compactor: Arc<dyn crate::services::ContextCompactor>,
    /// Revalidated immediately before every compactor invocation. Context
    /// recovery supplies a durable owner/revision/cursor fence; ordinary runs
    /// and the headless evaluator explicitly allow their own compaction.
    pub context_compaction_gate: Arc<dyn crate::services::ContextCompactionGate>,
    pub permission: Arc<dyn crate::services::PermissionGateway>,
    pub hooks: Arc<dyn crate::services::LifecycleHooks>,
    pub context_policy: Arc<dyn crate::services::ContextPolicy>,
    pub fact_checker: Arc<dyn crate::services::FactChecker>,
    /// Mid-run user input, drained at each round boundary. Surfaces with no
    /// interactive user supply [`crate::services::NoSteering`].
    pub steer: Arc<dyn crate::services::SteerInbox>,
}

/// M37: the completion gate rerunning its checks before a turn may end is
/// normal background work, not something the user has to act on. It publishes a
/// plain-words label and *no* waiting reason: a waiting reason is what flips the
/// conversation bar's tone to warning, and the prose that used to sit here
/// ("验证证据不足") leaked completion-gate vocabulary onto the screen.
const COMPLETION_CHECKPOINT_ACTIVITY_LABEL: &str = "正在补跑检查";
const COMPLETION_CHECKPOINT_ACTIVITY_WAITING_REASON: Option<&str> = None;

#[allow(clippy::too_many_arguments)]
async fn publish_turn_activity(
    persistence: &dyn Persistence,
    events: &dyn EventSink,
    root_turn_id: Option<&str>,
    phase: &str,
    status: &str,
    activity_kind: &str,
    activity_label: &str,
    waiting_reason: Option<&str>,
    terminal_reason: Option<&str>,
) -> Result<(), LoopError> {
    let Some(root_turn_id) = root_turn_id else {
        return Ok(());
    };
    let update = crate::journal::TurnActivityUpdate {
        root_turn_id: root_turn_id.to_string(),
        phase: phase.to_string(),
        status: status.to_string(),
        recent_activity_kind: activity_kind.to_string(),
        recent_activity_label: activity_label.to_string(),
        waiting_reason: waiting_reason.map(str::to_string),
        terminal_reason: terminal_reason.map(str::to_string),
    };
    let revision = persistence.update_turn_activity(&update).await?;
    let updated_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64;
    events.emit(crate::types::StreamEvent::TurnActivityUpdated {
        root_turn_id: update.root_turn_id,
        revision,
        phase: update.phase,
        status: update.status,
        recent_activity_kind: update.recent_activity_kind,
        recent_activity_label: update.recent_activity_label,
        waiting_reason: update.waiting_reason,
        updated_at,
        terminal_reason: update.terminal_reason,
        objective_id: None,
        objective_status: None,
        recovery_owner: None,
        next_observation_at: None,
        last_progress_at: None,
    });
    Ok(())
}

// Timeline messages render tool segments separately from assistant content.
// Deliver the existing notice before the terminal watermark fences later output.
async fn model_notice(
    persistence: &dyn Persistence,
    events: &dyn EventSink,
    notice: &str,
    tokens: (u64, u64),
) -> Result<(), LoopError> {
    if tokens != (0, 0) {
        events.emit(crate::types::StreamEvent::InterruptedUsage {
            input_tokens: tokens.0.min(u32::MAX as u64) as u32,
            output_tokens: tokens.1.min(u32::MAX as u64) as u32,
        });
    }
    persistence.persist_gate_message(notice, "turn_notice").await?;
    events.emit(crate::types::StreamEvent::CompletionGateAction {
        kind: "turn_notice".into(),
        detail: notice.into(),
    });
    Ok(())
}

// Do not display the response body, URL, credentials or arbitrary provider text.
fn followup_transport_notice(error: &str) -> Option<String> {
    let cause = if let Some(status) = error.strip_prefix("HTTP ")
        .and_then(|s| s.split([' ', ':']).next())
        .filter(|s| s.len() == 3 && s.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|code| (400..600).contains(code))
    {
        format!("模型服务返回 HTTP {status}")
    } else if error.starts_with("OpenAI-compatible stream ended")
        || error.starts_with("OpenAI-compatible stream contained")
        || error.starts_with("HTTP error: error decoding response body")
    {
        "模型回复中断或格式异常".into()
    } else if error.starts_with("provider_stream_interrupted_no_side_effect: ") {
        "等待模型回复超时".into()
    } else if error.starts_with("HTTP error: ") {
        "请求模型服务时发生网络错误".into()
    } else {
        return None;
    };
    Some(format!("{cause}，未收到完整答复。已保留工具结果。"))
}

async fn settle_model_output_failure(
    persistence: &dyn Persistence, events: &dyn EventSink, root_turn_id: Option<&str>,
    gate: &codefactory_agent_core::CompletionGate, tokens: (u64, u64), final_text: &str,
    failure: &str,
) -> Result<RunOutcome, LoopError> {
    let cause = match failure.split(':').next() {
        Some("MODEL_OUTPUT_EMPTY") => "模型返回了空答复",
        Some("MODEL_OUTPUT_TRUNCATED") => "模型答复被截断",
        Some("MODEL_OUTPUT_REJECTED") if failure.ends_with(": authentication") => "模型服务拒绝了当前凭据或访问权限",
        Some("MODEL_OUTPUT_REJECTED") => "模型服务拒绝了当前请求",
        Some("MODEL_OUTPUT_REPLAY") => "模型再次请求已完成的工具，自动续接未能取得新结果",
        Some("MODEL_OUTPUT_STREAM") => "模型连接中断，自动续接未能取得完整答复",
        Some("MODEL_OUTPUT_PROVIDER_ERROR") => "模型服务在回复过程中返回错误",
        _ => "模型没有返回完整答复",
    };
    let notice = format!("{cause}。已完成的工具结果和当前进度已保留，本次未重放工具操作。");
    model_notice(persistence, events, &notice, tokens).await?;
    publish_turn_activity(persistence, events, root_turn_id, "finalizing", "failed_internal",
        "model_output_incomplete", "模型答复未完成", None, Some("model_output_incomplete")).await?;
    events.emit(crate::types::StreamEvent::Error { message: notice.into() });
    Ok(run_outcome_for_terminal(gate, StopReason::FailedInternal, tokens, final_text))
}

#[allow(clippy::too_many_arguments)]
async fn settle_context_recovery(
    persistence: &dyn Persistence,
    events: &dyn EventSink,
    root_turn_id: Option<&str>,
    outcome: crate::context::ContextRecoveryOutcome,
    attempt_index: i64,
    output_started: bool,
    side_effect_started: bool,
    gate: &codefactory_agent_core::CompletionGate,
    tokens: (u64, u64),
    final_text: &str,
) -> Result<RunOutcome, LoopError> {
    if let Some(root_turn_id) = root_turn_id {
        persistence
            .record_recovery_attempt(&RecoveryAttemptRow {
                root_turn_id: root_turn_id.to_string(),
                domain: "context".into(),
                attempt_index,
                failure_code: outcome.failure_code().into(),
                failure_class: "context_capacity".into(),
                output_started,
                side_effect_started,
                terminal_decision: "waiting_system".into(),
            })
            .await?;
    }
    publish_turn_activity(
        persistence,
        events,
        root_turn_id,
        "recovering",
        "waiting",
        "context_recovery_waiting",
        "系统正在按当前模型窗口重新整理上下文",
        Some("已保留当前目标与进度，等待安全续接"),
        Some(outcome.terminal_reason()),
    )
    .await?;
    let notice = "上下文窗口仍不足，当前目标与进度已保留并转入系统恢复队列。";
    if persistence
        .persist_gate_message_once(outcome.failure_code(), notice, "turn_notice")
        .await?
    {
        events.emit(crate::types::StreamEvent::CompletionGateAction {
            kind: "turn_notice".into(),
            detail: notice.into(),
        });
    }
    // `Done` closes this transport segment only. The desktop's later
    // `TurnSettled` projection carries the durable WaitingSystem Objective.
    events.emit(crate::types::StreamEvent::Done {
        input_tokens: 0,
        output_tokens: 0,
    });
    Ok(run_outcome_for_terminal(
        gate,
        StopReason::PlatformIncident,
        tokens,
        final_text,
    ))
}

fn sanitized_tool_activity(name: &str) -> (&'static str, &'static str, &'static str) {
    match name {
        "read_file" | "glob" | "grep" | "kb_search" | "kb_get_chunk" => {
            ("working", "正在检查相关信息", "信息检查")
        }
        "write_file" | "edit_file" => ("working", "正在修改工作区", "工作区修改"),
        "bash" => ("working", "正在执行命令", "命令"),
        "deliver_changes" => ("delivering", "正在执行交付", "交付任务"),
        "delegate_tasks" | "dispatch_parallel_tasks" => ("working", "正在执行子任务", "子任务"),
        "browser_session" => ("working", "正在检查浏览器页面", "浏览器检查"),
        _ => ("working", "正在执行工具", "工具"),
    }
}

fn structured_delivery_terminal_summary(metadata: &serde_json::Value) -> Option<String> {
    if metadata.get("status").and_then(serde_json::Value::as_str) != Some("blocked")
        || metadata
            .get("recoverable")
            .and_then(serde_json::Value::as_bool)
            != Some(false)
    {
        return None;
    }
    let field = |name: &str, fallback: &'static str| {
        metadata
            .get(name)
            .and_then(serde_json::Value::as_str)
            .unwrap_or(fallback)
    };
    let next_action = field("next_action", "需要先核对阻断原因后再安全续接。");
    Some(format!(
        "交付未达到请求边界 `{}`。实际到达 `{}`，停止在 `{}`（`{}`）。下一步：{}",
        field("requested_ceiling", "unknown"),
        field("reached_state", "unknown"),
        field("stage", "unknown"),
        field("code", "delivery_blocked"),
        next_action.trim(),
    ))
}

fn approximate_wait_label(elapsed: std::time::Duration) -> String {
    if elapsed < std::time::Duration::from_secs(60) {
        format!("{} 秒", elapsed.as_secs().max(1))
    } else {
        let minutes = elapsed.as_secs() / 60;
        format!("{minutes} 分钟")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommandRepairStage {
    DiagnosticRequired,
    DiagnosticOrCorrectedAttempt,
    CorrectedAttemptRequired,
}

#[derive(Debug, Clone)]
struct CommandRepairState {
    code: String,
    failed_command: String,
    failed_fingerprint: Option<String>,
    effective_timeout_sec: u64,
    stage: CommandRepairStage,
    unsatisfied_attempts: u8,
}

fn normalized_command(command: &str) -> String {
    command.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn command_attempt_fingerprint(
    command: &str,
    args: &serde_json::Value,
    cwd: &std::path::Path,
) -> String {
    let requested_timeout = args
        .get("timeout_sec")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(300);
    let effective_timeout =
        codefactory_agent_core::effective_command_timeout_sec(command, requested_timeout, 1800);
    codefactory_agent_core::command_fingerprint(command, &cwd.to_string_lossy(), effective_timeout)
}

fn command_attempt_matches_failure(
    repair: &CommandRepairState,
    command: &str,
    args: &serde_json::Value,
    cwd: &std::path::Path,
) -> bool {
    if let Some(failed) = repair.failed_fingerprint.as_deref() {
        return command_attempt_fingerprint(command, args, cwd) == failed;
    }
    normalized_command(command) == repair.failed_command
}

fn command_repair_code(result: &crate::tool::ToolInvocationResult) -> Option<&str> {
    result
        .metadata
        .as_ref()
        .filter(|metadata| {
            metadata
                .get("command_repair_required")
                .and_then(serde_json::Value::as_bool)
                == Some(true)
        })
        .and_then(|metadata| metadata.get("code"))
        .and_then(serde_json::Value::as_str)
}

// Only advise on fresh Python file writes. This is independent of command
// classification, permission decisions and verification evidence.
fn python_check_planning_applies(
    name: &str,
    args: &serde_json::Value,
    result: &crate::tool::ToolInvocationResult,
) -> bool {
    matches!(name, "write_file" | "edit_file")
        && result.status == crate::tool::ToolExecutionStatus::Done
        && matches!(result.kind, codefactory_agent_core::ToolKind::Mutation)
        && !result.is_error
        && result.error.is_none()
        && matches!(result.return_code, None | Some(0))
        && !result.metadata.as_ref().is_some_and(|m| m["receipt_replayed"] == true)
        && args["path"].as_str()
            .and_then(|path| std::path::Path::new(path).extension())
            .is_some_and(|ext| ext.eq_ignore_ascii_case(std::ffi::OsStr::new("py")))
}

// A quiet process is an observation, never proof that every case ran.
// This hint cannot authorize a command, cache a result or advance the gate.
fn quiet_assertion_result(result: &crate::tool::ToolInvocationResult) -> bool {
    use codefactory_agent_core::ToolKind;
    if result.status != crate::tool::ToolExecutionStatus::Done
        || result.is_error
        || result.error.is_some()
        || result.return_code != Some(0)
        || !result.stdout.is_empty()
        || !result.stderr.is_empty()
        || !matches!(result.kind, ToolKind::ReadOnly | ToolKind::Verification)
        || result.metadata.as_ref().is_some_and(|m| m["receipt_replayed"] == true)
    {
        return false;
    }
    let mut words = result.command.split_whitespace();
    matches!(words.next(), Some("python" | "python3" | "python.exe" | "python3.exe" | "py"))
        && words.find(|s| !matches!(*s, "-I" | "-B" | "-IB" | "-BI")) == Some("-c")
        && result.command.split(|c: char| !c.is_alphanumeric() && c != '_').any(|s| s == "assert")
}

fn command_repair_diagnostic_completed(result: &crate::tool::ToolInvocationResult) -> bool {
    !result.is_error && matches!(result.status, crate::tool::ToolExecutionStatus::Done)
}

fn command_repair_diagnostic(
    _code: &str,
    tool_name: &str,
    args: &serde_json::Value,
    kind: &codefactory_agent_core::ToolKind,
) -> bool {
    if matches!(kind,
        codefactory_agent_core::ToolKind::ReadOnly
        | codefactory_agent_core::ToolKind::RuntimeProbe
        | codefactory_agent_core::ToolKind::FunctionalProbe { bounded: true }
    ) {
        return true;
    }
    // `test -f` remains a completion assertion, but is also a bounded
    // diagnostic. Never promote mutating or opaque commands to diagnostics.
    if tool_name != "bash" || !matches!(kind, codefactory_agent_core::ToolKind::Verification) {
        return false;
    }
    let command = args.get("command").and_then(serde_json::Value::as_str).unwrap_or("");
    codefactory_agent_core::review_command_mutation(command).is_none()
        && !command.is_empty()
        && command.split([';', '&', '|', '\n']).filter(|s| !s.trim().is_empty()).all(|segment| {
            let segment = segment.trim();
            codefactory_agent_core::command_is_read_only_probe(segment)
                || matches!(segment.split_whitespace().next(), Some("test" | "[" | "[["))
        })
}

fn command_repair_corrected_attempt(
    repair: &CommandRepairState,
    tool_name: &str,
    command: &str,
    args: &serde_json::Value,
    cwd: &std::path::Path,
) -> bool {
    tool_name == "bash" && !command_attempt_matches_failure(repair, command, args, cwd)
}

fn command_repair_prompt(state: &CommandRepairState) -> String {
    let stage = match state.stage {
        CommandRepairStage::DiagnosticRequired => "diagnostic_required",
        CommandRepairStage::DiagnosticOrCorrectedAttempt => "diagnostic_or_corrected_attempt",
        CommandRepairStage::CorrectedAttemptRequired => "corrected_attempt_required",
    };
    let marker = serde_json::json!({
        "code": state.code,
        "stage": stage,
        "command_fingerprint": state.failed_fingerprint,
        "effective_timeout_sec": state.effective_timeout_sec,
        "unsatisfied_attempts": state.unsatisfied_attempts,
    });
    let instruction = match state.stage {
        CommandRepairStage::DiagnosticRequired => format!(
            "系统检测到可恢复的命令失败（{}）。不要结束任务，也不要原样重试。下一步必须做第一项相关的有界只读诊断：检查已启用 Skill 的 skill_root/脚本或文档、安装目录、command -v/Get-Command、--help，或 timeout 的进程/日志/readiness。取得证据后更正命令；如仍缺少互补证据，最多再做一项不同的相关只读诊断。",
            state.code
        ),
        CommandRepairStage::DiagnosticOrCorrectedAttempt => format!(
            "命令失败（{}）的第一项相关诊断已经完成。现在应基于证据执行有变化的更正尝试；如果尚未同时确认安装位置与真实可执行文件/用法，允许再做最后一项不同的有界只读诊断，随后必须更正命令。不得重复已有诊断或原样重跑失败命令。",
            state.code
        ),
        CommandRepairStage::CorrectedAttemptRequired => format!(
            "命令失败（{}）的相关诊断已经完成。现在必须基于刚取得的证据执行有变化的更正尝试；至少改变可执行名、skill_root 绝对路径、解释器、参数或有依据的 timeout。不得原样重跑失败命令。",
            state.code
        ),
    };
    format!("[codefactory_command_recovery] {marker}\n{instruction}")
}

fn replayed_command_repair(messages: &[crate::types::ChatMessage]) -> Option<CommandRepairState> {
    let text = messages
        .iter()
        .rev()
        .find(|message| message.role == "user")
        .and_then(|message| match &message.content {
            crate::types::MessageContent::Text(text) => text
                .strip_prefix("[codefactory_command_recovery] ")
                .and_then(|rest| rest.lines().next()),
            crate::types::MessageContent::Parts(_) => None,
        })?;
    let metadata: serde_json::Value = serde_json::from_str(text).ok()?;
    let code = metadata.get("code")?.as_str()?.to_string();
    let stage = match metadata.get("stage")?.as_str()? {
        "diagnostic_required" => CommandRepairStage::DiagnosticRequired,
        "diagnostic_or_corrected_attempt" => CommandRepairStage::DiagnosticOrCorrectedAttempt,
        "corrected_attempt_required" => CommandRepairStage::CorrectedAttemptRequired,
        _ => return None,
    };
    Some(CommandRepairState {
        code,
        failed_command: String::new(),
        failed_fingerprint: metadata
            .get("command_fingerprint")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        effective_timeout_sec: metadata
            .get("effective_timeout_sec")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(300),
        stage,
        unsatisfied_attempts: metadata.get("unsatisfied_attempts").and_then(serde_json::Value::as_u64).unwrap_or(0).min(2) as u8,
    })
}

/// Rebuild the system-owned recovery obligation from a persisted tool-result
/// envelope. The marker is parsed by the shared loop and forces a tool round.
pub fn command_repair_replay_prompt(metadata: &serde_json::Value) -> Option<String> {
    if metadata
        .get("command_repair_required")
        .and_then(serde_json::Value::as_bool)
        != Some(true)
    {
        return None;
    }
    let stage = match metadata
        .get("stage")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("diagnostic_required")
    {
        "diagnostic_or_corrected_attempt" => CommandRepairStage::DiagnosticOrCorrectedAttempt,
        "corrected_attempt_required" => CommandRepairStage::CorrectedAttemptRequired,
        _ => CommandRepairStage::DiagnosticRequired,
    };
    Some(command_repair_prompt(&CommandRepairState {
        code: metadata
            .get("code")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("command_failed")
            .to_string(),
        failed_command: String::new(),
        failed_fingerprint: metadata
            .get("command_fingerprint")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        effective_timeout_sec: metadata
            .get("effective_timeout_sec")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(300),
        stage,
        unsatisfied_attempts: metadata.get("unsatisfied_attempts").and_then(serde_json::Value::as_u64).unwrap_or(0).min(2) as u8,
    }))
}

async fn cancel_tool_suffix_for_replan(
    persistence: &dyn Persistence,
    events: &dyn EventSink,
    remaining: &[ToolCall],
) -> Result<Vec<crate::types::ChatMessage>, LoopError> {
    let contents = persistence.persist_cancelled_tool_batch(remaining).await?;
    let mut messages = Vec::with_capacity(remaining.len());
    for (tool_call, content) in remaining.iter().zip(contents) {
        let args = serde_json::from_str(&tool_call.function.arguments).unwrap_or_default();
        events.emit(crate::types::StreamEvent::ToolCallStart {
            id: tool_call.id.clone(),
            name: tool_call.function.name.clone(),
            args,
        });
        events.emit(crate::types::StreamEvent::ToolResult {
            tool_call_id: tool_call.id.clone(),
            content: content.clone(),
            is_error: true,
            status: "cancelled".into(),
            metadata: None,
        });
        messages.push(crate::types::ChatMessage {
            role: "tool".into(),
            content: crate::types::MessageContent::Text(content),
            tool_calls: None,
            tool_call_id: Some(tool_call.id.clone()),
            name: Some(tool_call.function.name.clone()),
            reasoning_content: None,
        });
    }
    Ok(messages)
}

/// Finish a tool batch that was cancelled mid-flight: persist each remaining
/// call as cancelled and emit the terminal `Done{0,0}` exactly once. The crate
/// twin of the bin's inherent method (keystone slice 4.6b).
pub async fn finish_cancelled_tool_batch(
    persistence: &dyn Persistence,
    events: &dyn EventSink,
    remaining: &[ToolCall],
) -> Result<(), LoopError> {
    let contents = persistence.persist_cancelled_tool_batch(remaining).await?;
    for (index, (tc, content)) in remaining.iter().zip(contents).enumerate() {
        if index > 0 {
            let args = serde_json::from_str(&tc.function.arguments).unwrap_or_default();
            events.emit(crate::types::StreamEvent::ToolCallStart {
                id: tc.id.clone(),
                name: tc.function.name.clone(),
                args,
            });
        }
        events.emit(crate::types::StreamEvent::ToolResult {
            tool_call_id: tc.id.clone(),
            content: content.clone(),
            is_error: true,
            status: "cancelled".into(),
            metadata: None,
        });
    }
    events.emit(crate::types::StreamEvent::Done {
        input_tokens: 0,
        output_tokens: 0,
    });
    Ok(())
}

/// The loop's terminal result, returned (not emitted). The sidecar writes its
/// `finished` JSONL from this plus the shared contract hash; the desktop
/// ignores it (it already emitted `Done` via `TauriEventSink`).
#[derive(Debug, Clone)]
pub struct RunOutcome {
    pub final_text: String,
    /// Exact persisted assistant row that produced `final_text`. Completion
    /// settlement binds this identity to the terminal Objective revision so a
    /// newer tool-call draft or an older provisional answer cannot become the
    /// visible final by row ordering alone.
    pub final_message_id: Option<String>,
    pub completion_evidence: CompletionEvidence,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Why the run ended (keystone slice 4.8c). The desktop ignores it — it has
    /// already emitted the terminal `StreamEvent`; the eval sidecar needs it to
    /// pick its `finished` text (e.g. a budget-exhaustion message vs the last
    /// model reply).
    pub stop_reason: StopReason,
}

/// Why `run_agent_loop` returned. Purely informational for the desktop; the
/// sidecar branches its terminal `finished` payload on it (keystone 4.8c).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// A tool-call-free reply passed the completion gate.
    Finished,
    /// The current objective is not complete, but a system-owned continuation
    /// can still resume from the persisted evidence.
    Incomplete,
    /// Bounded technical recovery was exhausted. This is owned by the system,
    /// never a request for the user to say "continue".
    FailedInternal,
    /// The execution platform itself is unavailable and must remediate the run.
    PlatformIncident,
    /// The gate blocked the run (`BlockOnIncomplete` with unmet evidence).
    Blocked,
    /// The shared cancel flag tripped.
    Cancelled,
    /// The segment/iteration ceiling was reached without a terminal reply.
    IterationCeiling,
    /// `Budget::may_continue` refused another round (wall-clock reserve).
    BudgetExhausted,
}

/// The single shared agent loop (keystone slice 4.6b). Drives one chat turn to a
/// terminal entirely through the [`LoopServices`] trait objects — no `Settings`,
/// no DB, no `AppHandle` — so the desktop app and the sidecar run the SAME body.
/// The desktop adapter builds the inputs/config/services and discards the
/// returned [`RunOutcome`] (it already emitted `Done` via the sink).
///
/// The whole call is one `tracing` span (`agent_loop`) carrying the
/// usage-attribution identity, so every `tracing::info!`/`warn!` emitted
/// anywhere in this function — or in anything it calls synchronously, like
/// `LoopServices` implementations — is attributable to one turn without
/// manually stitching session/task ids across log lines.
#[tracing::instrument(
    name = "agent_loop",
    skip(inputs, config, svc),
    fields(
        session_id = %config.session_id,
        task_id = config.task_id.as_deref().unwrap_or(""),
        surface = %config.surface,
        endpoint = %config.endpoint_name,
        model = %config.model_id,
    )
)]
pub async fn run_agent_loop(
    inputs: LoopInputs,
    config: RunConfig,
    svc: LoopServices,
) -> Result<RunOutcome, LoopError> {
    let LoopInputs {
        messages,
        system_prompt,
        tool_defs,
        completion_instruction,
        fact_check_instruction,
        audit_session_id,
        root_turn_id,
        mutation_permit,
        knowledge_library_ids,
        cancel,
    } = inputs;
    // M154：一次回合在工具执行中途被杀会在历史里留下悬空 tool call / 孤立
    // tool 结果 / 末尾 system 提示，三者都会让下一次请求被 provider 直接拒绝
    // （几秒失败、不落库任何 assistant 消息）。在唯一入口做一次幂等修复，
    // 断点续跑和用户点「继续」两条路径同时受益。
    let mut messages = crate::history_repair::repair_interrupted_history(messages);
    let RunConfig {
        finalization,
        turn_capability: initial_turn_capability,
        recovery_limit,
        max_iterations,
        wall_budget_applies: wall_budget,
        context_compression,
        overload_backoff,
        overload_retry_delays,
        inspection_budget,
        replay_rejected_draft,
        tool_heartbeat_interval,
        long_tool_wait_threshold,
        tool_amplification_threshold,
        session_id,
        endpoint_name,
        model_id,
        base_url,
        usage_run_id,
        surface,
        task_id,
        anonymous,
        is_chatgpt,
        mut cwd,
        gate_benchmark,
        progress_window,
    } = config;
    let mut turn_capability = initial_turn_capability;
    let LoopServices {
        transport,
        tools: tool_backend,
        persistence,
        events,
        budget,
        compactor,
        context_compaction_gate,
        permission,
        hooks,
        context_policy,
        fact_checker,
        steer,
    } = svc;
    let usage_identity = UsageIdentity {
        session_id: session_id.clone(),
        endpoint_name,
        model_id,
        base_url,
        usage_run_id: usage_run_id.clone(),
        surface,
        task_id: task_id.clone(),
        anonymous,
        is_chatgpt,
    };
    let system_prompt = system_prompt.as_str();
    let tool_defs = tool_defs.as_slice();
    // Images are user input, not optional context. Never silently replace them
    // with placeholders: keep the original history intact so the user can
    // switch to a vision-capable model and retry.
    if !context_policy.supports_vision().await {
        let image_count = crate::protocol::image_part_count(&messages);
        if image_count > 0 {
            return Err(TransportError::Fatal(format!(
                "IMAGE_INPUT_UNSUPPORTED: 当前模型不支持图片输入，本次请求未发送，{image_count} 张图片均已保留。请切换到支持图片的模型后重试"
            ))
            .into());
        }
    }

    // Did we emit a terminal Done/Error this run? Used to guarantee the
    // stream always closes after completion, cancellation, or a visible
    // recoverable stop.
    let mut emitted_terminal = false;
    let mut terminal_stop_reason = None;
    let mut completion_gate = codefactory_agent_core::CompletionGate::new_for_instruction(
        gate_benchmark,
        &completion_instruction,
    );
    let mut thin_final_evidence = None;
    let mut completion_sequence = 0_u64;
    let mut completed_tools = crate::transport::CompletedTools::default();
    let mut last_completion_nudge_sequence = None;
    let mut successful_local_verifications = BTreeSet::new();
    let mut python_planning_note_sent = false;
    let mut quiet_check_noted = false;
    let mut progress_tracker = codefactory_agent_core::ProgressTracker::new(progress_window as u32);
    let mut finalization_pending = false;
    let mut blocker_summary_pending = false;
    let mut blocker_terminal_reason: Option<String> = None;
    let mut completion_summary_retry_used = false;
    let mut completion_recovery_attempts = 0_u32;
    // M160: independent of generic recovery and never reset by tool batches.
    let mut delivery_continuations = 0_u32;
    // CF-MSP-R3: the evidence as of the previous rejected final response. A
    // round that advanced it did real work and must not be charged as a
    // recovery, so the budget only bounds rounds that changed nothing.
    let mut last_recovery_evidence = completion_gate.evidence();
    // The last delivery failure we saw, as `{code}|{stage}|{reached}|{sha}`.
    // Repair is judged by whether this CHANGES, not by how many tries have
    // happened — a count cannot tell "fixing it" from "spinning".
    let mut delivery_failure_signature: Option<String> = None;
    let mut structural_denial_seen = false;
    let mut fact_check_used = false;
    let mut command_repair = replayed_command_repair(&messages);
    let mut require_tool_next = command_repair.is_some();
    let mut model_round_index = 0_usize;
    let mut stalled_chat_segments = 0_u32;
    // M193：收敛提示只由「卡住的证据」触发（见 `stuck_detector`），不再按固定
    // 工具调用次数触发。
    let mut stuck_detector = match tool_amplification_threshold {
        Some(limit) if limit > 0 => Some(crate::stuck_detector::StuckDetector::new(limit)),
        _ => None,
    };
    // Run-level totals + the last model reply, carried into `RunOutcome`
    // (keystone slice 4.8c). The desktop discards them; the sidecar builds its
    // terminal `finished` payload from them.
    let mut total_input_tokens = 0_u64;
    let mut total_output_tokens = 0_u64;
    let mut last_final_text = String::new();
    let mut last_final_message_id: Option<String> = None;
    // Sticky across all provider rounds in this run. `last_final_text` only
    // tracks a terminal prose candidate; earlier assistant text paired with a
    // tool call is still output and makes a blind Context replay unsafe.
    let mut output_started_in_run = false;
    publish_turn_activity(
        persistence.as_ref(),
        events.as_ref(),
        root_turn_id.as_deref(),
        "working",
        "active",
        "turn_running",
        "正在执行任务",
        None,
        None,
    )
    .await?;
    loop {
        let segment_start_evidence = completion_gate.evidence();
        for segment_iteration in 0..max_iterations {
            // `max_iterations` is a segment checkpoint cadence on chat
            // surfaces, not a task-level ceiling. Keep a global round index so
            // auto-continuation never reuses a usage id.
            let iteration = model_round_index;
            model_round_index = model_round_index.saturating_add(1);
            // Cooperative cancellation: if the user hit "stop" for this chat
            // turn, end the stream cleanly between rounds. Checked here (not
            // mid tool-call) so in-flight work isn't hard-killed. No-op unless
            // a cancel flag was attached (chat only) and has actually tripped.
            if is_cancelled(cancel.as_ref()) {
                tracing::info!("chat turn cancelled by user (session {session_id})");
                events.emit(crate::types::StreamEvent::Done {
                    input_tokens: 0,
                    output_tokens: 0,
                });
                emitted_terminal = true;
                terminal_stop_reason = Some(StopReason::Cancelled);
                break;
            }
            // ── Mid-run steering ─────────────────────────────────────────────
            // Same boundary, same discipline as cancellation above: the user's
            // correction reaches the model before its next request, and no
            // in-flight tool call is ever interrupted to deliver it.
            for input in steer.pending().await? {
                let steer_text = input.content;
                // A fixed read-only ceiling suppresses escalation, not the
                // user's correction. No state changes until the claim wins.
                let next = steer
                    .capability_override(&steer_text)
                    .filter(|_| !turn_capability.is_read_only());
                let steer_result = persistence
                    .persist_steer_for_model(
                        root_turn_id.as_deref(),
                        next.unwrap_or(turn_capability),
                        &steer_text,
                        input.queue_id.as_deref(),
                        Some(&cwd),
                    )
                    .await?;
                let (message_id, model_text) = match steer_result {
                    crate::journal::SteerResult::Continue { message_id, model_text } => (message_id, model_text),
                    crate::journal::SteerResult::Rejected { message_id, client_message_id, root_turn_id, error } => {
                        events.emit(crate::types::StreamEvent::SteerRejected {
                            message_id, client_message_id, root_turn_id,
                        });
                        events.emit(crate::types::StreamEvent::Error { message: error.message.clone() });
                        return Err(LoopError::Persist(error));
                    }
                };
                if input.queue_id.is_some() && message_id.is_none() {
                    continue;
                }
                if let Some(next_capability) = next {
                    if next_capability != turn_capability {
                        structural_denial_seen = false;
                    }
                    turn_capability = next_capability;
                    let label = match next_capability {
                        TurnCapability::StrictReadOnly => "已更新动作意图：仅执行严格只读分析与读取",
                        TurnCapability::ReviewOnly => "已更新动作意图：仅执行分析与读取",
                        TurnCapability::Implement => "已更新动作意图：允许本地实施",
                        TurnCapability::Deliver => "已更新动作意图：允许受控交付",
                    };
                    publish_turn_activity(
                        persistence.as_ref(),
                        events.as_ref(),
                        root_turn_id.as_deref(),
                        "working",
                        "active",
                        "intent_changed",
                        label,
                        None,
                        None,
                    )
                    .await?;
                }
                messages.push(crate::types::ChatMessage {
                    role: "user".into(),
                    content: crate::types::MessageContent::Text(model_text.unwrap_or_else(|| steer_text.clone())),
                    tool_calls: None,
                    tool_call_id: None,
                    name: None,
                    reasoning_content: None,
                });
                // The objective just changed, so the completion gate is now
                // judging against a goal this turn has not attempted yet.
                // Without this reset a turn that already spent 2 of its 3
                // recoveries would give the newly-stated goal almost no budget
                // and release it with an "unverified" warning it never earned.
                //
                // The gate itself is NOT rebuilt from the new instruction: its
                // requirements were derived once, but the evidence it has
                // accumulated (mutations made, verifications run) describes
                // work that actually happened and must not be discarded. Its
                // core rule — a successful verification later than the last
                // mutation — holds under any objective.
                completion_recovery_attempts =
                    crate::policy::completion_recovery_attempts_after_steer(
                        completion_recovery_attempts,
                    );
                events.emit(crate::types::StreamEvent::SteerApplied {
                    message_id,
                    content: steer_text,
                });
            }
            // Resolve the exact tool schema that this round will send before
            // estimating the prompt. Tool definitions are part of the provider
            // input budget, so calculating the budget first can cause an avoidable
            // over-context request followed by a compression retry.
            let active_tool_defs = crate::policy::active_tool_definitions_for_capability(
                tool_defs,
                finalization_pending,
                turn_capability,
            );
            // ── Context-window management ────────────────────────────────────
            // Estimate prompt tokens before sending. If we're over 75% of the
            // model's window, elide oversized tool results from the older
            // half. Notify the UI so the user knows what happened.
            let estimated = crate::context::estimate_prompt_tokens_with_tools(
                &messages,
                system_prompt,
                &active_tool_defs,
            );
            let (context_limit, max_context_limit) = context_policy.context_window(estimated).await;
            // Compression is OpenAI/ChatGPT-only (slice 4.7): the Anthropic path
            // never elides history, so with `context_compression=false` the
            // history passes through untouched (no mem::take/repair/event) — we
            // still resolve the window above for the ContextUsage denominator.
            if context_compression {
                context_compaction_gate
                    .authorize_compaction()
                    .await
                    .map_err(|reason| {
                        TransportError::Fatal(format!("CONTEXT_RECOVERY_FENCED: {reason}"))
                    })?;
                // Delegated to the ContextCompactor seam (slice 4.8c) so each
                // surface keeps its own budget discipline: desktop = token-based
                // elision (DefaultCompressor, byte-identical to before),
                // sidecar = its destructive char-budget digest.
                let compaction = crate::services::compact_with_measurement(
                    compactor.as_ref(),
                    std::mem::take(&mut messages),
                    system_prompt,
                    context_limit,
                    &active_tool_defs,
                );
                let did_shrink = compaction.shrank();
                let tokens_freed = compaction.tokens_freed();
                let elided_count = compaction.elided_count;
                messages = compaction.messages;
                if did_shrink {
                    events.emit(crate::types::StreamEvent::ContextCompressed {
                        elided_count,
                        tokens_freed,
                    });
                }
            }

            let summary_only_round = finalization_pending;
            let blocker_summary_round = summary_only_round && blocker_summary_pending;
            let active_tool_defs = crate::policy::active_tool_definitions_for_capability(
                tool_defs,
                finalization_pending,
                turn_capability,
            );
            let required_tool_response = require_tool_next && !finalization_pending;
            // Resolve reasoning effort ONCE per round via ContextPolicy (slice
            // 4.6): it re-reads db+settings each round (freshness) and returns ""
            // for non-ChatGPT styles, so the transport reads no DB. Held in
            // `round_options` so the two reactive retries below reuse this round's
            // value.
            let round_options = crate::transport::RoundOptions {
                require_tool: required_tool_response,
                tool_outcomes_so_far: completion_sequence as usize,
                completed_tools: completed_tools.clone(),
                reasoning_effort: context_policy.round_reasoning_effort().await,
            };
            let call_result = transport
                .complete(&messages, &active_tool_defs, &round_options)
                .await;
            let crate::transport::ModelResponse {
                text,
                tool_calls,
                usage,
                reasoning,
                effective_route,
                route_change,
            } = match call_result {
                Ok(ok) => ok,
                // Provider says the prompt is over the window: the resolved
                // window metadata or the token estimate was wrong. Emergency-
                // compress against a reduced budget and retry ONCE — a killed
                // turn on a replayable history dies identically on every
                //「继续」(2026-07-21: three context-window deaths in one day).
                Err(e)
                    if context_compression
                        && crate::context::is_context_overflow(&e.to_string()) =>
                {
                    let emergency_limit = (context_limit / 5).max(1) * 4;
                    context_compaction_gate
                        .authorize_compaction()
                        .await
                        .map_err(|reason| {
                            TransportError::Fatal(format!("CONTEXT_RECOVERY_FENCED: {reason}"))
                        })?;
                    let compression = crate::services::compact_with_measurement(
                        compactor.as_ref(),
                        std::mem::take(&mut messages),
                        system_prompt,
                        emergency_limit,
                        &active_tool_defs,
                    );
                    let did_shrink = compression.shrank();
                    let tokens_freed = compression.tokens_freed();
                    let elided_count = compression.elided_count;
                    messages = compression.messages;
                    let evidence = completion_gate.evidence();
                    let output_started = output_started_in_run;
                    let side_effect_started = evidence.last_mutation_sequence.is_some();
                    if !did_shrink {
                        return settle_context_recovery(
                            persistence.as_ref(),
                            events.as_ref(),
                            root_turn_id.as_deref(),
                            crate::context::ContextRecoveryOutcome::CompactionExhausted,
                            1,
                            output_started,
                            side_effect_started,
                            &completion_gate,
                            (total_input_tokens, total_output_tokens),
                            &last_final_text,
                        )
                        .await;
                    }
                    if let Some(root_turn_id) = root_turn_id.as_deref() {
                        persistence
                            .record_recovery_attempt(&RecoveryAttemptRow {
                                root_turn_id: root_turn_id.to_string(),
                                domain: "context".into(),
                                attempt_index: 1,
                                failure_code: "CONTEXT_OVERFLOW".into(),
                                failure_class: "context_capacity".into(),
                                output_started,
                                side_effect_started,
                                terminal_decision: "continue".into(),
                            })
                            .await?;
                    }
                    events.emit(crate::types::StreamEvent::ContextCompressed {
                        elided_count,
                        tokens_freed,
                    });
                    let notice = format!(
                        "上下文超出模型窗口，系统已进一步压缩 {} 条历史（约释放 {} tokens）并继续处理。",
                        elided_count, tokens_freed
                    );
                    persistence
                        .persist_gate_message(&notice, "turn_notice")
                        .await?;
                    events.emit(crate::types::StreamEvent::CompletionGateAction {
                        kind: "turn_notice".into(),
                        detail: notice.clone(),
                    });
                    match transport
                        .complete(&messages, &active_tool_defs, &round_options)
                        .await
                    {
                        Ok(response) => response,
                        Err(next) if crate::context::is_context_overflow(&next.to_string()) => {
                            return settle_context_recovery(
                                persistence.as_ref(),
                                events.as_ref(),
                                root_turn_id.as_deref(),
                                crate::context::ContextRecoveryOutcome::OverflowAfterCompaction,
                                2,
                                output_started,
                                side_effect_started,
                                &completion_gate,
                                (total_input_tokens, total_output_tokens),
                                &last_final_text,
                            )
                            .await;
                        }
                        Err(next) => return Err(next.into()),
                    }
                }
                Err(e) if crate::context::is_context_overflow(&e.to_string()) => {
                    let evidence = completion_gate.evidence();
                    return settle_context_recovery(
                        persistence.as_ref(),
                        events.as_ref(),
                        root_turn_id.as_deref(),
                        crate::context::ContextRecoveryOutcome::CompressionUnavailable,
                        1,
                        output_started_in_run,
                        evidence.last_mutation_sequence.is_some(),
                        &completion_gate,
                        (total_input_tokens, total_output_tokens),
                        &last_final_text,
                    )
                    .await;
                }
                // Transient provider saturation (529/overloaded, 503, rate
                // limit): keep the authorized root turn alive with bounded
                // backoff. Technical retry-budget exhaustion is not a user
                // decision; only explicit cancellation exits this remediation.
                Err(e) if e.forbids_replay() => return Err(e.into()),
                Err(e)
                    if overload_backoff
                        && crate::context::is_provider_overloaded(&e.to_string())
                        && completion_gate.evidence().outcome_count == 0 =>
                {
                    let notice = "模型服务过载，正在自动退避恢复；无需回复“继续”。".to_string();
                    persistence
                        .persist_gate_message_once("自动退避重试", &notice, "turn_notice")
                        .await?;
                    let mut last_err = e;
                    let mut completed_failures = 1i64;
                    loop {
                        if is_cancelled(cancel.as_ref()) {
                            return Err(last_err.into());
                        }
                        if let Some(root_turn_id) = root_turn_id.as_deref() {
                            persistence
                                .record_recovery_attempt(&RecoveryAttemptRow {
                                    root_turn_id: root_turn_id.to_string(),
                                    domain: "provider".into(),
                                    attempt_index: completed_failures,
                                    failure_code: "PROVIDER_OVERLOADED".into(),
                                    failure_class: "transient_provider".into(),
                                    output_started: false,
                                    side_effect_started: false,
                                    terminal_decision: if completed_failures >= 3 {
                                        "waiting_system".into()
                                    } else {
                                        "continue".into()
                                    },
                                })
                                .await?;
                        }
                        if completed_failures >= 3 {
                            return Err(TransportError::Retryable(format!(
                                "PROVIDER_OVERLOAD_BUDGET_EXHAUSTED: {last_err}"
                            ))
                            .into());
                        }
                        let delay = overload_retry_delays[(completed_failures - 1) as usize];
                        if !delay.is_zero() {
                            tokio::time::sleep(delay).await;
                        }
                        match transport
                            .complete(&messages, &active_tool_defs, &round_options)
                            .await
                        {
                            Ok(ok) => {
                                break ok;
                            }
                            Err(next) if next.forbids_replay() => return Err(next.into()),
                            Err(next)
                                if crate::context::is_provider_overloaded(&next.to_string()) =>
                            {
                                last_err = next;
                                completed_failures += 1;
                            }
                            Err(next) => return Err(next.into()),
                        }
                    }
                }
                Err(e) if crate::protocol::is_vision_rejection(&e.to_string()) => {
                    return Err(TransportError::Fatal(format!(
                        "IMAGE_INPUT_UNSUPPORTED: 当前模型拒绝了图片输入，本次请求已停止且不会移除图片。请切换到支持图片的模型后重试。原始错误：{e}"
                    ))
                    .into());
                }
                Err(e) if e.message().contains("MODEL_OUTPUT_") => {
                    return settle_model_output_failure(persistence.as_ref(), events.as_ref(),
                        root_turn_id.as_deref(), &completion_gate,
                        (total_input_tokens, total_output_tokens), &last_final_text, e.message()).await;
                }
                Err(e) => {
                    if !is_cancelled(cancel.as_ref()) && completion_gate.evidence().outcome_count > 0 {
                        if let Some(notice) = followup_transport_notice(e.message()) {
                            // A failed notice write must not replace the transport error or
                            // interfere with the owner's existing recovery decision.
                            if let Err(err) = model_notice(
                                persistence.as_ref(), events.as_ref(), &notice,
                                (total_input_tokens, total_output_tokens),
                            ).await {
                                tracing::warn!("failed to record model follow-up notice: {err}");
                            }
                        }
                    }
                    return Err(e.into());
                }
            };
            output_started_in_run |= !text.is_empty();
            finalization_pending = false;
            blocker_summary_pending = false;
            require_tool_next = false;
            persist_route_change(persistence.as_ref(), events.as_ref(), route_change.as_ref())
                .await?;

            // The provider request has completed. Persist already-consumed
            // Usage before honoring a cancellation that arrived in flight.
            let usage_request_id = usage_request_id(&usage_run_id, iteration);
            if let Some(round_usage) = usage.as_ref() {
                // Run-level totals for RunOutcome (slice 4.8c) — accumulated
                // alongside the per-round persistence, so a cancelled or
                // ceiling-terminated run still reports what it consumed.
                total_input_tokens =
                    total_input_tokens.saturating_add(round_usage.prompt_tokens as u64);
                total_output_tokens =
                    total_output_tokens.saturating_add(round_usage.completion_tokens as u64);
                record_usage_event_for_round(
                    persistence.as_ref(),
                    events.as_ref(),
                    &usage_identity_for_route(&usage_identity, effective_route.as_ref()),
                    round_usage,
                    iteration,
                )
                .await;
            }
            if is_cancelled(cancel.as_ref()) {
                tracing::info!("chat turn cancelled by user (session {session_id})");
                events.emit(crate::types::StreamEvent::Done {
                    input_tokens: 0,
                    output_tokens: 0,
                });
                emitted_terminal = true;
                terminal_stop_reason = Some(StopReason::Cancelled);
                break;
            }

            if text.trim().is_empty() && tool_calls.is_empty() {
                return settle_model_output_failure(persistence.as_ref(), events.as_ref(),
                    root_turn_id.as_deref(), &completion_gate,
                    (total_input_tokens, total_output_tokens), &last_final_text, "MODEL_OUTPUT_EMPTY").await;
            }

            // Emit real (provider-reported) context-usage right after each
            // round-trip so the UI bar tracks actual usage, not just our
            // estimate. The estimate is only used to *trigger* compression.
            if let Some(u) = &usage {
                events.emit(crate::types::StreamEvent::ContextUsage {
                    used_tokens: u.prompt_tokens,
                    limit_tokens: context_limit,
                    max_limit_tokens: max_context_limit,
                });
            }

            // A replayed provider id must not select the old journal entry
            // for new writes. Tools, events and durable history use local ids.
            let mut tool_calls = tool_calls;
            let wire_ids = match root_turn_id.as_deref() {
                // These calls will only be denied. Keep the denial distinct
                // from any previous execution, even if the provider reuses an id.
                _ if summary_only_round && !tool_calls.is_empty() => {
                    let mut seen = std::collections::HashSet::new();
                    if tool_calls
                        .iter()
                        .any(|tc| tc.id.trim().is_empty() || !seen.insert(tc.id.as_str()))
                    {
                        return Err(PersistError {
                            message: "invalid tool batch identity".into(),
                        }
                        .into());
                    }
                    tool_calls
                        .iter_mut()
                        .enumerate()
                        .map(|(index, tc)| {
                            let local = format!("call_summary_{usage_run_id}_{iteration}_{index}");
                            let wire = std::mem::replace(&mut tc.id, local.clone());
                            (local, wire)
                        })
                        .collect()
                }
                Some(root) if !tool_calls.is_empty() && !summary_only_round && task_id.is_none() =>
                    persistence.bind_restart_tool_ids(root, &mut tool_calls).await?,
                _ => Default::default(),
            };

            // Persist assistant turn — include tool_calls AND reasoning_content
            // so history reconstructs faithfully. Reasoning replay is required
            // by DeepSeek's reasoner family.
            let assistant_message_id =
                if !text.is_empty() || !tool_calls.is_empty() || reasoning.is_some() {
                    persistence
                        .persist_message(
                            "assistant",
                            &text,
                            usage.as_ref().map(|u| u.prompt_tokens as i64),
                            usage.as_ref().map(|u| u.completion_tokens as i64),
                            if tool_calls.is_empty() {
                                None
                            } else {
                                Some(&tool_calls)
                            },
                            reasoning.as_deref(),
                            effective_route
                                .as_ref()
                                .map(|route| route.endpoint_name.as_str()),
                            effective_route
                                .as_ref()
                                .map(|route| route.model_id.as_str()),
                            Some(&usage_request_id),
                        )
                        .await?
                } else {
                    None
                };
            if let Some(message_id) = assistant_message_id.as_deref() {
                for tc in &tool_calls {
                    persistence.record_tool_call_started(message_id, tc).await?;
                }
            }

            if summary_only_round && !tool_calls.is_empty() {
                let content = "最终总结阶段不会执行新的工具调用；请直接使用已有验证结果完成总结。";
                let mut cancelled_results = Vec::with_capacity(tool_calls.len());
                for tc in &mut tool_calls {
                    persistence
                        .record_tool_call_outcome(tc, "denied", None, Some(content), 0)
                        .await?;
                    events.emit(crate::types::StreamEvent::ToolResult {
                        tool_call_id: tc.id.clone(),
                        content: content.into(),
                        is_error: true,
                        status: "denied".into(),
                        metadata: None,
                    });
                    // Restore both halves of the pair only for the summary retry.
                    if let Some(id) = wire_ids.get(&tc.id) {
                        tc.id.clone_from(id);
                    }
                    cancelled_results.push(crate::types::ChatMessage {
                        role: "tool".into(),
                        content: crate::types::MessageContent::Text(content.into()),
                        tool_calls: None,
                        tool_call_id: Some(tc.id.clone()),
                        name: Some(tc.function.name.clone()),
                        reasoning_content: None,
                    });
                }
                if completion_summary_retry_used {
                    let notice = "最终总结连续返回了未执行的工具请求，已停止以避免重复验证；现有验证结果保持有效。".to_string();
                    persistence
                        .persist_gate_message(&notice, "turn_notice")
                        .await?;
                    events.emit(crate::types::StreamEvent::Error {
                        message: notice.clone(),
                    });
                    return Ok(run_outcome_for_terminal(
                        &completion_gate,
                        StopReason::Blocked,
                        (total_input_tokens, total_output_tokens),
                        &last_final_text,
                    ));
                }
                completion_summary_retry_used = true;
                messages.push(crate::types::ChatMessage {
                    role: "assistant".into(),
                    content: crate::types::MessageContent::Text(text),
                    tool_calls: Some(tool_calls),
                    tool_call_id: None,
                    name: None,
                    reasoning_content: reasoning,
                });
                messages.extend(cancelled_results);
                messages.push(crate::types::ChatMessage {
                    role: "user".into(),
                    content: crate::types::MessageContent::Text(
                        codefactory_agent_core::build_completion_summary_prompt().into(),
                    ),
                    tool_calls: None,
                    tool_call_id: None,
                    name: None,
                    reasoning_content: None,
                });
                finalization_pending = true;
                blocker_summary_pending = blocker_summary_round;
                continue;
            }

            if tool_calls.is_empty() {
                if blocker_summary_round {
                    last_final_text = text.clone();
                    last_final_message_id = assistant_message_id.clone();
                    publish_turn_activity(
                        persistence.as_ref(),
                        events.as_ref(),
                        root_turn_id.as_deref(),
                        "finalizing",
                        "blocked",
                        "blocked",
                        "任务已在明确边界停止",
                        None,
                        blocker_terminal_reason.as_deref().or(Some("tool_blocked")),
                    )
                    .await?;
                    let (done_in, done_out) = usage
                        .as_ref()
                        .map(|u| (u.prompt_tokens, u.completion_tokens))
                        .unwrap_or((0, 0));
                    events.emit(crate::types::StreamEvent::Done {
                        input_tokens: done_in,
                        output_tokens: done_out,
                    });
                    emitted_terminal = true;
                    terminal_stop_reason = Some(StopReason::Blocked);
                    break;
                }
                if structural_denial_seen {
                    last_final_text = text.clone();
                    last_final_message_id = assistant_message_id.clone();
                    publish_turn_activity(
                        persistence.as_ref(),
                        events.as_ref(),
                        root_turn_id.as_deref(),
                        "finalizing",
                        "blocked",
                        "blocked",
                        "任务因结构边界停止",
                        None,
                        Some("capability_denied"),
                    )
                    .await?;
                    let (done_in, done_out) = usage
                        .as_ref()
                        .map(|u| (u.prompt_tokens, u.completion_tokens))
                        .unwrap_or((0, 0));
                    events.emit(crate::types::StreamEvent::Done {
                        input_tokens: done_in,
                        output_tokens: done_out,
                    });
                    emitted_terminal = true;
                    terminal_stop_reason = Some(StopReason::Blocked);
                    break;
                }
                // M160: this applies even to thin, and never inspects reply wording.
                if !summary_only_round {
                    let pending = tool_backend.pending_delivery(&audit_session_id, &cwd).await;
                    if !matches!(pending, Ok(false)) {
                        persistence.mark_rejected_candidate(assistant_message_id.as_deref()).await?;
                        if matches!(pending, Ok(true)) && delivery_continuations < 2 {
                            delivery_continuations += 1;
                            events.round_ended().await;
                            messages.push(crate::types::ChatMessage {
                                role: "user".into(),
                                content: crate::types::MessageContent::Text(
                                    "系统自动续交付：工作区仍有未交付改动，且没有对应 PR。现在调用 deliver_changes 完成已授权交付；不要只总结剩余步骤。".into(),
                                ),
                                tool_calls: None, tool_call_id: None, name: None, reasoning_content: None,
                            });
                            continue;
                        }
                        let reason = match pending {
                            Err(error) => format!("暂未完成交付：无法确认工作区与 PR 状态（{}）。系统自动重试/自愈，改动保留。", error.message),
                            _ => "暂未完成交付：系统已自动续交付两次，仍未找到对应 PR。改动保留，系统自动重试/自愈。".into(),
                        };
                        persistence.persist_gate_message(&reason, "turn_notice").await?;
                        events.emit(crate::types::StreamEvent::CompletionGateAction { kind: "turn_notice".into(), detail: reason.clone() });
                        publish_turn_activity(persistence.as_ref(), events.as_ref(), root_turn_id.as_deref(),
                            "finalizing", "blocked", "blocked", &reason, Some(&reason), Some("delivery_pending")).await?;
                        return Ok(run_outcome_for_terminal(
                            &completion_gate, StopReason::Blocked,
                            (total_input_tokens, total_output_tokens), &reason,
                        ));
                    }
                }
                // Systemic fact-check: a tool-call-free reply asserting a
                // machine-verifiable obstacle (delivery blocked / command
                // missing / waiting on a checkable condition) gets ONE live
                // probe-backed correction — facts over stale memory.
                let thin = tool_backend.thin_mode(&audit_session_id).await;
                if !thin && !summary_only_round && !fact_check_used {
                    if let Some(correction) =
                        fact_checker.fact_check(&text, &fact_check_instruction)
                    {
                        fact_check_used = true;
                        persistence
                            .persist_gate_message(&correction, "turn_notice")
                            .await?;
                        events.emit(crate::types::StreamEvent::CompletionGateAction {
                            kind: "turn_notice".into(),
                            detail: correction.clone(),
                        });
                        messages.push(crate::types::ChatMessage {
                            role: "user".into(),
                            content: crate::types::MessageContent::Text(correction),
                            tool_calls: None,
                            tool_call_id: None,
                            name: None,
                            reasoning_content: None,
                        });
                        continue;
                    }
                }
                // Thin settles the first final answer. Missing-monitor advice belongs
                // in tool results, never in a request to generate another final answer.
                if let Some(prompt) = if thin { None } else {
                    tool_backend.external_wait_completion_hint(&audit_session_id).await
                } {
                    events.round_ended().await;
                    require_tool_next = true;
                    messages.push(crate::types::ChatMessage {
                        role: "user".into(),
                        content: crate::types::MessageContent::Text(prompt),
                        tool_calls: None,
                        tool_call_id: None,
                        name: None,
                        reasoning_content: None,
                    });
                    continue;
                }
                let mut evidence = completion_gate.evidence();
                if tool_backend.thin_mode(&audit_session_id).await {
                    evidence.blockers.clear();
                    evidence.blockers_structured.clear();
                    evidence.completed = true;
                    // Preserve the same verdict at the loop/settlement boundary.
                    // Re-reading gate.evidence() would resurrect legacy blockers.
                    thin_final_evidence = Some(evidence.clone());
                }
                match crate::policy::completion_finalization(
                    &evidence,
                    completion_recovery_attempts,
                    finalization,
                    recovery_limit,
                ) {
                    crate::policy::CompletionFinalization::Recover(prompt) => {
                        // This round ends here and the loop goes around again.
                        // No tool_request went out, so a surface that must put
                        // usage on the wire every round emits it now (b14) —
                        // the tool-batch path calls this at its own end.
                        events.round_ended().await;
                        let recovery_progress =
                            codefactory_agent_core::completion_evidence_made_progress(
                                &last_recovery_evidence,
                                &evidence,
                            );
                        completion_recovery_attempts =
                            crate::policy::completion_recovery_attempts_after_rejection(
                                completion_recovery_attempts,
                                recovery_progress,
                            );
                        last_recovery_evidence = evidence.clone();
                        require_tool_next = true;
                        // Make the rejection visible instead of silently looping:
                        // collapse the rejected candidate in the UI, persist the
                        // injected instruction so rebuilt history stays faithful.
                        persistence
                            .mark_rejected_candidate(assistant_message_id.as_deref())
                            .await?;
                        persistence
                            .persist_gate_message(&prompt, "gate_recovery")
                            .await?;
                        events.emit(crate::types::StreamEvent::CompletionGateAction {
                            kind: "recovery".into(),
                            detail: evidence.blockers.join("; "),
                        });
                        // b12: some surfaces let the model see its own rejected
                        // draft before the correction, so the next round has the
                        // context it is being asked to fix. Desktop keeps the
                        // draft out of history (the UI already collapsed it).
                        if replay_rejected_draft && !text.is_empty() {
                            messages.push(crate::types::ChatMessage {
                                role: "assistant".into(),
                                content: crate::types::MessageContent::Text(text.clone()),
                                tool_calls: None,
                                tool_call_id: None,
                                name: None,
                                reasoning_content: None,
                            });
                        }
                        messages.push(crate::types::ChatMessage {
                            role: "user".into(),
                            content: crate::types::MessageContent::Text(prompt),
                            tool_calls: None,
                            tool_call_id: None,
                            name: None,
                            reasoning_content: None,
                        });
                        continue;
                    }
                    crate::policy::CompletionFinalization::ReleaseWithWarning(warning) => {
                        // The text may stand as a provisional transport payload,
                        // but exhausted technical recovery is a system-owned
                        // failure, never business completion or a user gate.
                        persistence
                            .persist_gate_message(&warning, "gate_warning")
                            .await?;
                        events.emit(crate::types::StreamEvent::CompletionGateAction {
                            kind: "warning".into(),
                            detail: warning.clone(),
                        });
                        terminal_stop_reason = Some(StopReason::FailedInternal);
                    }
                    crate::policy::CompletionFinalization::Blocked(message) => {
                        persistence
                            .mark_rejected_candidate(assistant_message_id.as_deref())
                            .await?;
                        persistence
                            .persist_gate_message(&message, "gate_blocked")
                            .await?;
                        publish_turn_activity(
                            persistence.as_ref(),
                            events.as_ref(),
                            root_turn_id.as_deref(),
                            "finalizing",
                            "failed_internal",
                            "failed_internal",
                            "系统未能完成任务",
                            None,
                            Some("completion_recovery_exhausted"),
                        )
                        .await?;
                        events.emit(crate::types::StreamEvent::Error { message });
                        emitted_terminal = true;
                        terminal_stop_reason = Some(StopReason::FailedInternal);
                        break;
                    }
                    crate::policy::CompletionFinalization::Complete => {
                        terminal_stop_reason = Some(StopReason::Finished);
                    }
                }
                last_final_text = text.clone();
                last_final_message_id = assistant_message_id.clone();
                if matches!(terminal_stop_reason, Some(StopReason::FailedInternal)) {
                    publish_turn_activity(
                        persistence.as_ref(),
                        events.as_ref(),
                        root_turn_id.as_deref(),
                        "finalizing",
                        "failed_internal",
                        "failed_internal",
                        "系统未能完成任务",
                        None,
                        Some("completion_recovery_exhausted"),
                    )
                    .await?;
                } else {
                    publish_turn_activity(
                        persistence.as_ref(),
                        events.as_ref(),
                        root_turn_id.as_deref(),
                        "finalizing",
                        "finalizing",
                        "completion_candidate",
                        "正在核对完成证据",
                        None,
                        None,
                    )
                    .await?;
                }
                // Always emit a terminal Done so the frontend's `streaming`
                // flag clears — even when the provider omitted usage on the
                // final turn. Previously Done was gated behind `usage`, so a
                // missing usage left the chat hung "running" forever.
                events.emit(crate::types::StreamEvent::Done {
                    input_tokens: total_input_tokens.min(u32::MAX as u64) as u32,
                    output_tokens: total_output_tokens.min(u32::MAX as u64) as u32,
                });
                emitted_terminal = true;
                break;
            }

            let mut result_messages = Vec::new();
            let mut progress_prompt = None;
            let mut blocked_tool_result = false;
            let mut delivery_recovery_action = None;
            let mut structured_delivery_blocker = None;
            let mut command_repair_interrupted_batch = false;
            let completion_evidence_before_tool_batch = completion_gate.evidence();

            for (tool_index, tc) in tool_calls.iter().enumerate() {
                if let Some(remaining) =
                    cancelled_tool_suffix(cancel.as_ref(), &tool_calls, tool_index)
                {
                    finish_cancelled_tool_batch(persistence.as_ref(), events.as_ref(), remaining)
                        .await?;
                    return Ok(run_outcome_for_terminal(
                        &completion_gate,
                        StopReason::Cancelled,
                        (total_input_tokens, total_output_tokens),
                        &last_final_text,
                    ));
                }
                // A wall-clock surface stops BETWEEN calls of one batch: the
                // reserve pays for the closing answer, so the rest of the batch
                // is abandoned rather than run past it. Desktop's default never
                // trips this.
                if !budget.may_start_tool() {
                    return Ok(run_outcome_for_terminal(
                        &completion_gate,
                        StopReason::BudgetExhausted,
                        (total_input_tokens, total_output_tokens),
                        &last_final_text,
                    ));
                }
                let args: serde_json::Value =
                    serde_json::from_str(&tc.function.arguments).unwrap_or_default();

                // Extract bash command for finer-grained permission matching
                let bash_cmd = if tc.function.name == "bash" {
                    args.get("command")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                } else {
                    None
                };

                events.emit(crate::types::StreamEvent::ToolCallStart {
                    id: tc.id.clone(),
                    name: tc.function.name.clone(),
                    args: args.clone(),
                });
                let (activity_phase, activity_label, activity_subject) =
                    sanitized_tool_activity(&tc.function.name);
                publish_turn_activity(
                    persistence.as_ref(),
                    events.as_ref(),
                    root_turn_id.as_deref(),
                    activity_phase,
                    "active",
                    "tool",
                    activity_label,
                    None,
                    None,
                )
                .await?;

                let remaining = max_iterations.saturating_sub(segment_iteration + 1) as u32;
                let sidecar_shell = finalization == FinalizationPolicy::Benchmark
                    && gate_benchmark
                    && tc.function.name == "run_shell";
                let completion_evidence = crate::policy::evidence_for_call(
                    &completion_gate, &tc.function.name, &args, sidecar_shell,
                );
                // Classify ONCE, via the backend (slice 4.8c b5): the default
                // rule is bash-only, so a surface whose shell tool has another
                // name must override it or every call reads as ReadOnly.
                let (classified_command, classified_kind) = tool_backend.classify(tc, &args);
                let mut command_repair_released = false;
                if let Some(repair) = command_repair.as_mut() {
                    let unchanged = tc.function.name == "bash"
                        && command_attempt_matches_failure(repair, &classified_command, &args, &cwd);
                    let rejection = if unchanged && repair.unsatisfied_attempts < 1 {
                        repair.unsatisfied_attempts += 1;
                        Some("Command repair denied: the unchanged failed command needs bounded diagnosis before retrying.".to_string())
                    } else {
                        None
                    };
                    // Invariant: command recovery can never reject another
                    // tool or a changed command. Permission checks still apply.
                    debug_assert!(rejection.is_none() || unchanged);

                    if let Some(content) = rejection {
                        let metadata = serde_json::json!({
                            "code": repair.code,
                            "recoverable": true,
                            "system_owned": true,
                            "command_repair_required": true,
                            "unsatisfied_attempts": repair.unsatisfied_attempts,
                            "command_fingerprint": repair.failed_fingerprint,
                            "stage": match repair.stage {
                                CommandRepairStage::DiagnosticRequired => "diagnostic_required",
                                CommandRepairStage::DiagnosticOrCorrectedAttempt => "diagnostic_or_corrected_attempt",
                                CommandRepairStage::CorrectedAttemptRequired => "corrected_attempt_required",
                            },
                        });
                        persistence
                            .record_tool_call_outcome(tc, "denied", None, Some(&content), 0)
                            .await?;
                        persistence.record_tool_call_metadata(tc, &metadata).await?;
                        events.emit(crate::types::StreamEvent::ToolResult {
                            tool_call_id: tc.id.clone(),
                            content: content.clone(),
                            is_error: true,
                            status: "denied".into(),
                            metadata: Some(metadata),
                        });
                        result_messages.push(crate::types::ChatMessage {
                            role: "tool".into(),
                            content: crate::types::MessageContent::Text(content),
                            tool_calls: None,
                            tool_call_id: Some(tc.id.clone()),
                            name: Some(tc.function.name.clone()),
                            reasoning_content: None,
                        });
                        result_messages.extend(
                            cancel_tool_suffix_for_replan(
                                persistence.as_ref(),
                                events.as_ref(),
                                &tool_calls[tool_index + 1..],
                            )
                            .await?,
                        );
                        command_repair_interrupted_batch = true;
                        break;
                    }
                    let diagnostic = command_repair_diagnostic(&repair.code, &tc.function.name, &args, &classified_kind);
                    let corrected = command_repair_corrected_attempt(repair, &tc.function.name, &classified_command, &args, &cwd);
                    if unchanged || (!diagnostic && !corrected) {
                        repair.unsatisfied_attempts = repair.unsatisfied_attempts.saturating_add(1);
                        command_repair_released = repair.unsatisfied_attempts >= 2;
                    }
                }
                if command_repair_released {
                    tracing::warn!("command repair automatically released after two unsatisfied attempts");
                    command_repair = None;
                }
                let reusable_verification_key = crate::policy::reusable_local_verification_key(
                    &classified_command,
                    &classified_kind,
                    &cwd,
                );
                if reusable_verification_key
                    .as_ref()
                    .is_some_and(|key| successful_local_verifications.contains(key))
                {
                    let content = format!(
                        "已复用当前 workspace 中相同命令的成功验证结果，未重复执行：{}",
                        classified_command
                    );
                    persistence
                        .record_tool_call_outcome(tc, "done", Some(&content), None, 0)
                        .await?;
                    events.emit(crate::types::StreamEvent::ToolResult {
                        tool_call_id: tc.id.clone(),
                        content: content.clone(),
                        is_error: false,
                        status: "done".into(),
                        metadata: None,
                    });
                    result_messages.push(crate::types::ChatMessage {
                        role: "tool".into(),
                        content: crate::types::MessageContent::Text(content),
                        tool_calls: None,
                        tool_call_id: Some(tc.id.clone()),
                        name: Some(tc.function.name.clone()),
                        reasoning_content: None,
                    });
                    continue;
                }
                // Inspection budget first (b5), then the completion-policy
                // budget — matching the sidecar's ordering. Both are off on the
                // desktop unless the surface opts in.
                let capability_denial = crate::policy::capability_denial(
                    turn_capability,
                    &tc.function.name,
                    &classified_command,
                    &classified_kind,
                    &args,
                );
                let capability_denied = capability_denial.is_some();
                let inspection_denial = if inspection_budget {
                    crate::policy::inspection_budget_denial(
                        progress_tracker.read_only_exhausted(),
                        progress_tracker.mutation_seen(),
                        &classified_kind,
                    )
                } else {
                    None
                };
                // M15/R3: the observation contract is a deterministic admission
                // check, so it runs BEFORE the permission gateway. A prompt for
                // a call the system will then refuse is a question the user
                // cannot answer usefully.
                let admission_denial = {
                    let admission_ctx = crate::tool::ToolCtx {
                        working_directory: cwd.clone(),
                        session_id: Some(audit_session_id.clone()),
                        root_turn_id: root_turn_id.clone(),
                        task_id: task_id.clone(),
                        trajectory_session_id: Some(session_id.clone()),
                        knowledge_library_ids: knowledge_library_ids.clone(),
                        ..crate::tool::ToolCtx::default()
                    };
                    tool_backend.admission_denial(tc, &args, &admission_ctx).await
                };

                let mut required_sandbox = None;
                let mut permission_denial_duration_ms = 0_u64;
                let mut permission_denial_stops_chain = false;
                let mut permission_denial_terminal_reason: Option<&'static str> = None;
                let mut permission_denial_waits_system = false;
                let denial_content = if let Some(content) = capability_denial {
                    Some(content)
                } else if let Some(content) = admission_denial {
                    Some(content)
                } else if (tc.function.name == "deliver_changes"
                    || (tc.function.name == "bash"
                        && crate::policy::is_delivery_command(&classified_command)))
                    && (completion_gate.has_failed_project_test()
                        || persistence.pending_project_tests(
                            root_turn_id.as_deref(), mutation_permit.as_ref(), crate::journal::ProjectTestChange::Inspect,
                        ).await?)
                {
                    // A lower ceiling or a model-supplied claim never clears a failed test.
                    // Keep the turn alive for repair and a matching or broader successful rerun.
                    Some("交付前仍有未通过的项目测试。保留当前改动，在原任务修复并重跑失败测试的原范围或更大范围，验证通过后再交付。".into())
                } else if let Some(denial) = inspection_denial.or_else(|| {
                    crate::policy::autonomous_budget_denial(
                        wall_budget,
                        remaining,
                        // The Budget owns the run's clock (slice 4.8c b3); desktop
                        // has none and keeps the default `None`, which makes the
                        // evaluator behave exactly as before.
                        budget.wall_time(),
                        &completion_evidence,
                        &classified_command,
                        &classified_kind,
                        &cwd,
                    )
                }) {
                    // Wording is the surface's (b4): desktop keeps its sentence,
                    // the sidecar its `policy denied command (rule): reason`.
                    Some(permission.format_budget_denial(&denial.rule, &denial.reason))
                } else {
                    match permission.authorize(tc, &args, bash_cmd.as_deref()).await {
                        PermissionOutcome::Allow => None,
                        PermissionOutcome::RequireSandbox(root) => {
                            required_sandbox = Some(root);
                            None
                        }
                        PermissionOutcome::Deny(denial) => {
                            permission_denial_duration_ms = denial.duration_ms;
                            permission_denial_stops_chain = denial.reason.stops_tool_chain();
                            permission_denial_waits_system =
                                denial.reason.is_system_owned_interruption();
                            permission_denial_terminal_reason =
                                Some(denial.reason.terminal_reason());
                            Some(denial.content)
                        }
                        PermissionOutcome::Cancelled => {
                            finish_cancelled_tool_batch(
                                persistence.as_ref(),
                                events.as_ref(),
                                &tool_calls[tool_index..],
                            )
                            .await?;
                            return Ok(run_outcome_for_terminal(
                                &completion_gate,
                                StopReason::Cancelled,
                                (total_input_tokens, total_output_tokens),
                                &last_final_text,
                            ));
                        }
                    }
                };

                if let Some(content) = denial_content {
                    if capability_denied {
                        structural_denial_seen = true;
                    }
                    if permission_denial_stops_chain && !permission_denial_waits_system {
                        blocked_tool_result = true;
                        if blocker_terminal_reason.is_none() {
                            blocker_terminal_reason =
                                permission_denial_terminal_reason.map(str::to_owned);
                        }
                    }
                    if permission_denial_waits_system {
                        blocker_terminal_reason =
                            permission_denial_terminal_reason.map(str::to_owned);
                    }
                    persistence
                        .record_tool_call_outcome(
                            tc,
                            "denied",
                            None,
                            Some(&content),
                            permission_denial_duration_ms,
                        )
                        .await?;
                    events.emit(crate::types::StreamEvent::ToolResult {
                        tool_call_id: tc.id.clone(),
                        content: content.clone(),
                        is_error: true,
                        status: "denied".into(),
                        metadata: None,
                    });
                    result_messages.push(crate::types::ChatMessage {
                        role: "tool".into(),
                        content: crate::types::MessageContent::Text(content),
                        tool_calls: None,
                        tool_call_id: Some(tc.id.clone()),
                        name: Some(tc.function.name.clone()),
                        reasoning_content: None,
                    });
                    if permission_denial_stops_chain {
                        let remaining_calls = &tool_calls[tool_index + 1..];
                        let cancelled = persistence
                            .persist_cancelled_tool_batch(remaining_calls)
                            .await?;
                        for (remaining_call, cancelled_content) in
                            remaining_calls.iter().zip(cancelled)
                        {
                            let remaining_args =
                                serde_json::from_str(&remaining_call.function.arguments)
                                    .unwrap_or_default();
                            events.emit(crate::types::StreamEvent::ToolCallStart {
                                id: remaining_call.id.clone(),
                                name: remaining_call.function.name.clone(),
                                args: remaining_args,
                            });
                            events.emit(crate::types::StreamEvent::ToolResult {
                                tool_call_id: remaining_call.id.clone(),
                                content: cancelled_content.clone(),
                                is_error: true,
                                status: "cancelled".into(),
                                metadata: None,
                            });
                            result_messages.push(crate::types::ChatMessage {
                                role: "tool".into(),
                                content: crate::types::MessageContent::Text(cancelled_content),
                                tool_calls: None,
                                tool_call_id: Some(remaining_call.id.clone()),
                                name: Some(remaining_call.function.name.clone()),
                                reasoning_content: None,
                            });
                        }
                        break;
                    }
                    continue;
                }

                // Pre-tool hook: may cancel. Headless (no hooks) always allows.
                let pre_allowed = hooks.pre_tool(&tc.function.name, &args).await;
                if !pre_allowed {
                    let content = "Tool call cancelled by hook.".to_string();
                    persistence
                        .record_tool_call_outcome(tc, "denied", None, Some(&content), 0)
                        .await?;
                    events.emit(crate::types::StreamEvent::ToolResult {
                        tool_call_id: tc.id.clone(),
                        content: content.clone(),
                        is_error: true,
                        status: "denied".into(),
                        metadata: None,
                    });
                    result_messages.push(crate::types::ChatMessage {
                        role: "tool".into(),
                        content: crate::types::MessageContent::Text(content),
                        tool_calls: None,
                        tool_call_id: Some(tc.id.clone()),
                        name: Some(tc.function.name.clone()),
                        reasoning_content: None,
                    });
                    continue;
                }
                // Invalidate before dispatch as usual, including all early exits.
                // Only an actual native plan receipt may restore previous checks.
                let mutation = matches!(classified_kind, codefactory_agent_core::ToolKind::Mutation);
                let plan_checks = (mutation && tc.function.name == "update_plan" && classified_command == "update_plan")
                    .then(|| std::mem::take(&mut successful_local_verifications));
                if mutation {
                    successful_local_verifications.clear();
                    quiet_check_noted = false;
                }

                // Tool execution flows through the shared ToolBackend seam
                // (keystone slice 4.3): the desktop backend builds the ExecCtx
                // and runs MCP-first / native-dispatch. Timing stays in the loop
                // so it covers the fatal-error path exactly as before. The backend
                // is the run-scoped `tool_backend` hoisted above (slice 4.6b).
                let tool_ctx = crate::tool::ToolCtx {
                    working_directory: cwd.clone(),
                    session_id: Some(audit_session_id.clone()),
                    root_turn_id: root_turn_id.clone(),
                    task_id: task_id.clone(),
                    trajectory_session_id: Some(session_id.clone()),
                    mutation_permit: mutation_permit.clone(),
                    knowledge_library_ids: knowledge_library_ids.clone(),
                    timeout_sec: None,
                };

                // Write before dispatch, not at finalization. A lost process or
                // a failed result write must leave the check unresolved.
                let project_test = if tc.function.name == "bash"
                    && matches!(classified_kind, codefactory_agent_core::ToolKind::Verification)
                {
                    codefactory_agent_core::CompletionGate::project_test_key(&classified_command, &cwd)
                } else {
                    None
                };
                if let Some(key) = &project_test {
                    persistence.pending_project_tests(
                        root_turn_id.as_deref(), mutation_permit.as_ref(), crate::journal::ProjectTestChange::Start(key),
                    ).await?;
                }
                let tool_start = std::time::Instant::now();
                let execution_started_at_ms = persistence
                    .tool_execution_started_at_ms(tc, crate::command_activity::now_ms())
                    .await?;
                let activity_timer = crate::command_activity::CommandActivityTimer::new(execution_started_at_ms);
                let mut execution = Box::pin(crate::services::REQUIRED_SANDBOX_ROOT.scope(
                    required_sandbox,
                    tool_backend.dispatch_classified(tc, &args, &tool_ctx),
                ));
                let mut heartbeat_emitted = false;
                let exec_result = if let Some(interval) =
                    tool_heartbeat_interval.filter(|interval| !interval.is_zero())
                {
                    loop {
                        match tokio::time::timeout(interval, execution.as_mut()).await {
                            Ok(result) => break result,
                            Err(_) => {
                                if cancel
                                    .as_ref()
                                    .is_some_and(|flag| flag.load(Ordering::SeqCst))
                                {
                                    finish_cancelled_tool_batch(
                                        persistence.as_ref(),
                                        events.as_ref(),
                                        &tool_calls[tool_index..],
                                    )
                                    .await?;
                                    return Ok(run_outcome_for_terminal(
                                        &completion_gate,
                                        StopReason::Cancelled,
                                        (total_input_tokens, total_output_tokens),
                                        &last_final_text,
                                    ));
                                }
                                heartbeat_emitted = true;
                                let now_ms = crate::command_activity::now_ms();
                                let elapsed = activity_timer.elapsed(now_ms);
                                let elapsed_label = approximate_wait_label(elapsed);
                                let heartbeat_label = activity_timer.label(
                                    now_ms, activity_subject, bash_cmd.as_deref(),
                                );
                                let waiting_reason =
                                    (elapsed >= long_tool_wait_threshold).then(|| {
                                        format!("{activity_subject}已连续运行约 {elapsed_label}")
                                    });
                                if let Err(error) = publish_turn_activity(
                                    persistence.as_ref(),
                                    events.as_ref(),
                                    root_turn_id.as_deref(),
                                    activity_phase,
                                    "active",
                                    "tool_wait",
                                    &heartbeat_label,
                                    waiting_reason.as_deref(),
                                    None,
                                )
                                .await
                                {
                                    tracing::warn!(
                                        error = %error,
                                        "tool heartbeat activity update failed; tool execution continues"
                                    );
                                }
                            }
                        }
                    }
                } else {
                    // M30: an in-flight tool must not outlive the task that owns
                    // it. This arm used to `await` the tool to completion with no
                    // cancellation check at all, so a command already running
                    // when the Objective was declared over kept going and its
                    // result landed *below* the closing statement. Race it
                    // against the stop flag and end the batch exactly the way the
                    // heartbeat arm above does: persist the unfinished calls as
                    // cancelled, then stop the run at this boundary.
                    tokio::select! {
                        result = execution.as_mut() => result,
                        _ = wait_for_cancellation(cancel.clone()) => {
                            finish_cancelled_tool_batch(
                                persistence.as_ref(),
                                events.as_ref(),
                                &tool_calls[tool_index..],
                            )
                            .await?;
                            return Ok(run_outcome_for_terminal(
                                &completion_gate,
                                StopReason::Cancelled,
                                (total_input_tokens, total_output_tokens),
                                &last_final_text,
                            ));
                        }
                    }
                };
                let duration_ms = tool_start.elapsed().as_millis() as u64;
                let mut output = match exec_result {
                    Ok(result) => result,
                    Err(crate::tool::DispatchFailure::LocalStoreContended) => {
                        return Err(LoopError::Persist(PersistError { message: "local_store_contended".into() }));
                    }
                    Err(crate::tool::DispatchFailure::Fatal(error)) => {
                        let error_text = error.to_string();
                        persistence
                            .record_tool_call_outcome(
                                tc,
                                "error",
                                None,
                                Some(&error_text),
                                duration_ms,
                            )
                            .await?;
                        if heartbeat_emitted {
                            if let Err(activity_error) = publish_turn_activity(
                                persistence.as_ref(),
                                events.as_ref(),
                                root_turn_id.as_deref(),
                                activity_phase,
                                "blocked",
                                "tool_finished",
                                "长时工具已因错误停止",
                                None,
                                Some("tool_error"),
                            )
                            .await
                            {
                                tracing::warn!(
                                    error = %activity_error,
                                    "tool terminal activity update failed after fatal outcome persistence"
                                );
                            }
                        }
                        return Err(LoopError::Tool(error));
                    }
                };
                let typed_command_failure = command_repair_code(&output).map(str::to_owned);
                if let Some(code) = typed_command_failure.as_deref() {
                    let metadata = output.metadata.as_ref();
                    command_repair = Some(CommandRepairState {
                        code: code.to_string(),
                        failed_command: normalized_command(&output.command),
                        failed_fingerprint: metadata
                            .and_then(|metadata| metadata.get("command_fingerprint"))
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned),
                        effective_timeout_sec: metadata
                            .and_then(|metadata| metadata.get("effective_timeout_sec"))
                            .and_then(serde_json::Value::as_u64)
                            .unwrap_or(300),
                        stage: CommandRepairStage::DiagnosticRequired,
                        unsatisfied_attempts: 0,
                    });
                } else if command_repair_diagnostic_completed(&output) {
                    if let Some(repair) = command_repair.as_mut() {
                        match repair.stage {
                            CommandRepairStage::DiagnosticRequired
                                if !(tc.function.name == "bash"
                                    && !["get-childitem ", "get-command ", "get-item ", "test-path ", "command -v ", "which "].iter().any(|prefix| output.command.to_ascii_lowercase().starts_with(prefix))
                                    && !codefactory_agent_core::command_is_read_only_probe(&output.command)
                                    && command_repair_corrected_attempt(repair, &tc.function.name, &output.command, &args, &cwd))
                                    && command_repair_diagnostic(
                                    &repair.code,
                                    &tc.function.name,
                                    &args,
                                    &classified_kind,
                                ) =>
                            {
                                repair.stage = CommandRepairStage::DiagnosticOrCorrectedAttempt;
                                let metadata =
                                    output.metadata.get_or_insert_with(|| serde_json::json!({}));
                                if let Some(fields) = metadata.as_object_mut() {
                                    fields.insert(
                                        "code".into(),
                                        serde_json::Value::String(repair.code.clone()),
                                    );
                                    fields.insert(
                                        "recoverable".into(),
                                        serde_json::Value::Bool(true),
                                    );
                                    fields.insert(
                                        "system_owned".into(),
                                        serde_json::Value::Bool(true),
                                    );
                                    fields.insert(
                                        "command_repair_required".into(),
                                        serde_json::Value::Bool(true),
                                    );
                                    fields.insert(
                                        "stage".into(),
                                        serde_json::Value::String(
                                            "diagnostic_or_corrected_attempt".into(),
                                        ),
                                    );
                                    if let Some(fingerprint) = repair.failed_fingerprint.as_ref() {
                                        fields.insert(
                                            "command_fingerprint".into(),
                                            serde_json::Value::String(fingerprint.clone()),
                                        );
                                    }
                                    fields.insert(
                                        "effective_timeout_sec".into(),
                                        serde_json::Value::Number(
                                            repair.effective_timeout_sec.into(),
                                        ),
                                    );
                                }
                            }
                            CommandRepairStage::DiagnosticOrCorrectedAttempt
                                if !(tc.function.name == "bash"
                                    && !["get-childitem ", "get-command ", "get-item ", "test-path ", "command -v ", "which "].iter().any(|prefix| output.command.to_ascii_lowercase().starts_with(prefix))
                                    && !codefactory_agent_core::command_is_read_only_probe(&output.command)
                                    && command_repair_corrected_attempt(repair, &tc.function.name, &output.command, &args, &cwd))
                                    && command_repair_diagnostic(
                                    &repair.code,
                                    &tc.function.name,
                                    &args,
                                    &classified_kind,
                                ) =>
                            {
                                repair.stage = CommandRepairStage::CorrectedAttemptRequired;
                                let metadata =
                                    output.metadata.get_or_insert_with(|| serde_json::json!({}));
                                if let Some(fields) = metadata.as_object_mut() {
                                    fields.insert(
                                        "code".into(),
                                        serde_json::Value::String(repair.code.clone()),
                                    );
                                    fields.insert(
                                        "recoverable".into(),
                                        serde_json::Value::Bool(true),
                                    );
                                    fields.insert(
                                        "system_owned".into(),
                                        serde_json::Value::Bool(true),
                                    );
                                    fields.insert(
                                        "command_repair_required".into(),
                                        serde_json::Value::Bool(true),
                                    );
                                    fields.insert(
                                        "stage".into(),
                                        serde_json::Value::String(
                                            "corrected_attempt_required".into(),
                                        ),
                                    );
                                    if let Some(fingerprint) = repair.failed_fingerprint.as_ref() {
                                        fields.insert(
                                            "command_fingerprint".into(),
                                            serde_json::Value::String(fingerprint.clone()),
                                        );
                                    }
                                    fields.insert(
                                        "effective_timeout_sec".into(),
                                        serde_json::Value::Number(
                                            repair.effective_timeout_sec.into(),
                                        ),
                                    );
                                }
                            }
                            CommandRepairStage::DiagnosticOrCorrectedAttempt
                            | CommandRepairStage::CorrectedAttemptRequired
                                if command_repair_corrected_attempt(
                                    repair,
                                    &tc.function.name,
                                    &output.command,
                                    &args,
                                    &cwd,
                                ) =>
                            {
                                // The changed command is the bounded functional
                                // probe for this recovery.  Preserve a stronger
                                // backend classification (mutation, runtime or
                                // an explicit machine assertion), but do not
                                // leave an otherwise opaque/read-only Skill CLI
                                // invisible to the completion and Objective
                                // arbiters after it succeeded.
                                if matches!(output.kind, codefactory_agent_core::ToolKind::ReadOnly)
                                {
                                    output.kind =
                                        codefactory_agent_core::ToolKind::FunctionalProbe {
                                            bounded: true,
                                        };
                                }
                                let metadata =
                                    output.metadata.get_or_insert_with(|| serde_json::json!({}));
                                if let Some(fields) = metadata.as_object_mut() {
                                    fields.insert(
                                        "code".into(),
                                        serde_json::Value::String(repair.code.clone()),
                                    );
                                    fields.insert(
                                        "command_repair_completed".into(),
                                        serde_json::Value::Bool(true),
                                    );
                                    fields.insert(
                                        "stage".into(),
                                        serde_json::Value::String(
                                            "corrected_attempt_succeeded".into(),
                                        ),
                                    );
                                }
                                command_repair = None;
                            }
                            _ => {}
                        }
                    }
                }
                if typed_command_failure.is_none() && !command_repair_diagnostic_completed(&output) {
                    if let Some(repair) = command_repair.as_mut() {
                        if command_repair_diagnostic(&repair.code, &tc.function.name, &args, &classified_kind) {
                            repair.unsatisfied_attempts = repair.unsatisfied_attempts.saturating_add(1);
                            command_repair_released = repair.unsatisfied_attempts >= 2;
                        }
                    }
                    if command_repair_released {
                        tracing::warn!("command repair automatically released after two failed diagnostics");
                        command_repair = None;
                    }
                }
                if command_repair_released {
                    let metadata = output.metadata.get_or_insert_with(|| serde_json::json!({}));
                    if let Some(fields) = metadata.as_object_mut() {
                        fields.insert("command_repair_released".into(), true.into());
                        fields.insert("command_repair_required".into(), false.into());
                        fields.insert("unsatisfied_attempts".into(), 2.into());
                        fields.insert("command_repair_release_reason".into(), "diagnostic_limit".into());
                    }
                } else if let Some(repair) = command_repair.as_ref() {
                    let metadata = output.metadata.get_or_insert_with(|| serde_json::json!({}));
                    if let Some(fields) = metadata.as_object_mut() {
                        fields.insert("unsatisfied_attempts".into(), repair.unsatisfied_attempts.into());
                        fields.insert("code".into(), repair.code.clone().into());
                        fields.insert("command_repair_required".into(), true.into());
                        fields.insert("system_owned".into(), true.into());
                        fields.insert("command_fingerprint".into(), serde_json::json!(repair.failed_fingerprint));
                        fields.insert("stage".into(), match repair.stage {
                            CommandRepairStage::DiagnosticRequired => "diagnostic_required",
                            CommandRepairStage::DiagnosticOrCorrectedAttempt => "diagnostic_or_corrected_attempt",
                            CommandRepairStage::CorrectedAttemptRequired => "corrected_attempt_required",
                        }.into());
                    }
                }
                let mut system_owned_tool_wait_reason = None;
                if matches!(
                    output.status,
                    crate::tool::ToolExecutionStatus::Waiting
                        | crate::tool::ToolExecutionStatus::Blocked
                ) {
                    if tc.function.name == "deliver_changes" && output.metadata.as_ref().is_some_and(|m| {
                        m["code"] == "thin_pr_observation" && m["system_owned"] == true
                    }) {
                        system_owned_tool_wait_reason = Some("thin_pr_observation".into());
                    } else if let Some(action) = output.metadata.as_ref().and_then(|metadata| {
                        crate::policy::recoverable_delivery_prompt(
                            &tc.function.name,
                            metadata,
                            delivery_failure_signature.as_deref(),
                        )
                    }) {
                        if action.counts_as_repair_attempt {
                            delivery_failure_signature = Some(action.signature.clone());
                        }
                        delivery_recovery_action = Some(action);
                    } else if output.metadata.as_ref().is_some_and(|metadata| {
                        // Ordinary delivery blockers have their own summary. An
                        // unverified prior effect must stop the entire batch.
                        metadata.get("system_owned").and_then(serde_json::Value::as_bool) == Some(true)
                            && (tc.function.name != "deliver_changes"
                                || metadata.get("code").and_then(serde_json::Value::as_str)
                                    == Some("tool_result_unknown"))
                    }) {
                        system_owned_tool_wait_reason = Some(
                            output
                                .metadata
                                .as_ref()
                                .and_then(|metadata| metadata.get("code"))
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("tool_system_recovery")
                                .to_string(),
                        );
                    } else {
                        blocked_tool_result = true;
                        if let Some(code) = output.metadata.as_ref().and_then(|metadata| {
                            metadata.get("terminal_reason").or_else(|| metadata.get("code"))
                                .and_then(serde_json::Value::as_str)
                        }) {
                            if matches!(code, "browser_pairing_required" | "LOGIN_REQUIRED") {
                                blocker_terminal_reason = Some(code.into());
                            }
                        }
                        if tc.function.name == "deliver_changes" {
                            structured_delivery_blocker = output
                                .metadata
                                .as_ref()
                                .and_then(structured_delivery_terminal_summary);
                        }
                    }
                }
                persistence
                    .record_tool_call_receipt(
                        tc,
                        match output.status {
                            crate::tool::ToolExecutionStatus::Done => "done",
                            crate::tool::ToolExecutionStatus::Waiting => "waiting",
                            crate::tool::ToolExecutionStatus::Blocked => "blocked",
                            crate::tool::ToolExecutionStatus::Error => "error",
                        },
                        (!matches!(output.status, crate::tool::ToolExecutionStatus::Error))
                            .then_some(output.content.as_str()),
                        matches!(output.status, crate::tool::ToolExecutionStatus::Error)
                            .then_some(output.content.as_str()),
                        duration_ms,
                        output.metadata.as_ref(),
                    )
                    .await?;

                // b6: the backend may report where the shell ended up (the
                // sidecar's Harbor container tracks `cd`). Absolute paths only —
                // a relative one would silently re-root the run.
                if let Some(next) = output
                    .next_working_directory
                    .as_deref()
                    .filter(|p| std::path::Path::new(p).is_absolute())
                {
                    cwd = std::path::PathBuf::from(next);
                }
                let previous_failures = project_test.as_ref().map(|_| completion_gate.failed_project_test_keys());
                // Compare the bridge spelling too: a POSIX container path may
                // be ignored by the host's absolute-path filter on Windows.
                let sidecar_command = (sidecar_shell
                    && cwd == tool_ctx.working_directory
                    && output.next_working_directory.as_deref()
                        .is_none_or(|next| tool_ctx.working_directory.to_str() == Some(next)))
                    .then_some(classified_command.as_str());
                let completion_record = crate::policy::record_dispatched_completion(
                    &tc.function.name,
                    &mut completion_gate,
                    &mut progress_tracker,
                    &mut completion_sequence,
                    &cwd,
                    &tc.id,
                    &output,
                    sidecar_command,
                );
                if completion_record.plan_annotation {
                    successful_local_verifications = plan_checks.unwrap_or_default();
                } else if matches!(output.kind, codefactory_agent_core::ToolKind::Mutation) {
                    successful_local_verifications.clear();
                    quiet_check_noted = false;
                }
                if let Some(prompt) = completion_record.progress_prompt {
                    progress_prompt = Some(prompt);
                }
                if completion_record.succeeded
                    && matches!(output.kind, codefactory_agent_core::ToolKind::Verification)
                {
                    if let (Some(key), Some(before)) = (project_test, previous_failures) {
                        let remaining = completion_gate.failed_project_test_keys();
                        if !is_cancelled(cancel.as_ref()) && !remaining.contains(&key) {
                            // Match the exact persisted check across restarts. Within
                            // this loop also honor wider reruns accepted by the gate.
                            let mut passed: Vec<_> = before.difference(&remaining).cloned().collect();
                            passed.push(key);
                            persistence.pending_project_tests(
                                root_turn_id.as_deref(), mutation_permit.as_ref(), crate::journal::ProjectTestChange::Passed(&passed),
                            ).await?;
                        }
                    }
                    if let Some(key) = reusable_verification_key {
                        successful_local_verifications.insert(key);
                    }
                }
                // Post-tool hook (skipped headless — no hooks).
                let post_result: String = output.content.chars().take(500).collect();
                hooks
                    .post_tool(&tc.function.name, &post_result, duration_ms)
                    .await;

                events.emit(crate::types::StreamEvent::ToolResult {
                    tool_call_id: tc.id.clone(),
                    content: output.content.clone(),
                    is_error: output.is_error,
                    status: match output.status {
                        crate::tool::ToolExecutionStatus::Done => "done",
                        crate::tool::ToolExecutionStatus::Waiting => "waiting",
                        crate::tool::ToolExecutionStatus::Blocked => "blocked",
                        crate::tool::ToolExecutionStatus::Error => "error",
                    }
                    .into(),
                    metadata: output.metadata.clone(),
                });
                if heartbeat_emitted {
                    let (status, label, terminal_reason) = match output.status {
                        crate::tool::ToolExecutionStatus::Done => {
                            ("active", "长时工具已完成，正在继续处理", None)
                        }
                        crate::tool::ToolExecutionStatus::Waiting => {
                            ("active", "远端交付仍在等待，系统将自动续接", None)
                        }
                        crate::tool::ToolExecutionStatus::Blocked => {
                            ("blocked", "长时工具已在明确边界停止", Some("tool_blocked"))
                        }
                        crate::tool::ToolExecutionStatus::Error => {
                            ("active", "长时工具执行失败，正在尝试恢复", None)
                        }
                    };
                    if let Err(error) = publish_turn_activity(
                        persistence.as_ref(),
                        events.as_ref(),
                        root_turn_id.as_deref(),
                        activity_phase,
                        status,
                        if matches!(output.status, crate::tool::ToolExecutionStatus::Error) {
                            "tool_failed"
                        } else {
                            "tool_finished"
                        },
                        label,
                        None,
                        terminal_reason,
                    )
                    .await
                    {
                        tracing::warn!(
                            error = %error,
                            "tool terminal activity update failed after outcome persistence"
                        );
                    }
                }

                if let Some(reason) = system_owned_tool_wait_reason.as_deref() {
                    publish_turn_activity(
                        persistence.as_ref(),
                        events.as_ref(),
                        root_turn_id.as_deref(),
                        "recovering",
                        "waiting",
                        "tool_recovery_waiting",
                        "外部状态尚未确认，系统正在只读对账",
                        Some("等待安全观察器确认副作用状态"),
                        Some(reason),
                    )
                    .await?;
                    finish_cancelled_tool_batch(
                        persistence.as_ref(),
                        events.as_ref(),
                        &tool_calls[tool_index + 1..],
                    )
                    .await?;
                    return Ok(run_outcome_for_terminal(
                        &completion_gate,
                        StopReason::PlatformIncident,
                        (total_input_tokens, total_output_tokens),
                        &last_final_text,
                    ));
                }

                if output.status == crate::tool::ToolExecutionStatus::Done && !output.is_error {
                    // A subsequent stream retry sees the provider id, not the local journal key.
                    let wire_call = wire_ids.get(&tc.id).map(|id| ToolCall {
                        id: id.clone(), ..tc.clone()
                    });
                    completed_tools.remember(wire_call.as_ref().unwrap_or(tc), &args);
                }
                // Model-only notes follow persistence. Plan before the next
                // request, including when a read follows the edit in this batch.
                if !python_planning_note_sent
                    && finalization != FinalizationPolicy::Benchmark
                    && !turn_capability.is_read_only()
                    && python_check_planning_applies(&tc.function.name, &args, &output)
                {
                    output.content.push_str(
                        "\n首次验证前，优先用项目已有测试。若需补充断言，把同一目标、同一权限范围的常规值、边界值和异常值放进一次检查，避免逐条请求审批。用户要求分步或存在先后依赖时分开验证。保留必要检查，失败修正后重测。",
                    );
                    python_planning_note_sent = true;
                }
                // A later tool in the batch could invalidate a quiet result.
                if !quiet_check_noted
                    && finalization != FinalizationPolicy::Benchmark
                    && tc.function.name == "bash"
                    && tool_index + 1 == tool_calls.len()
                    && quiet_assertion_result(&output)
                {
                    output.content.push_str(
                        "\n本次命令退出码为 0，未打印内容。请核对实际覆盖范围，无需为了打印结果重复执行。若有遗漏，优先使用项目测试，或将剩余相关断言合并为一次检查。",
                    );
                    quiet_check_noted = true;
                }
                result_messages.push(crate::types::ChatMessage {
                    role: "tool".into(),
                    content: crate::types::MessageContent::Text(output.content),
                    tool_calls: None,
                    tool_call_id: Some(tc.id.clone()),
                    name: Some(tc.function.name.clone()),
                    reasoning_content: None,
                });
                if typed_command_failure.is_some() {
                    result_messages.extend(
                        cancel_tool_suffix_for_replan(
                            persistence.as_ref(),
                            events.as_ref(),
                            &tool_calls[tool_index + 1..],
                        )
                        .await?,
                    );
                    command_repair_interrupted_batch = true;
                    break;
                }
            }

            // The round (and its tool batch) is done — let the surface close it
            // out; the sidecar emits a usage_snapshot when no tool_request went
            // out this round (b14).
            events.round_ended().await;
            completion_recovery_attempts =
                crate::policy::completion_recovery_attempts_after_tool_batch(
                    completion_recovery_attempts,
                    codefactory_agent_core::completion_evidence_made_progress(
                        &completion_evidence_before_tool_batch,
                        &completion_gate.evidence(),
                    ),
                );

            messages.push(crate::types::ChatMessage {
                role: "assistant".into(),
                content: crate::types::MessageContent::Text(text),
                tool_calls: Some(tool_calls.clone()),
                tool_call_id: None,
                name: None,
                reasoning_content: reasoning,
            });
            // M193：只看本批次真实的卡住证据，并且提示走工具结果通道——不落库、
            // 不产生可见警告、不额外插入 user 消息。收敛提示只在证据说明模型在
            // 原地打转时出现，正常的长任务（每步都有新证据）不会被提示。
            if let Some(detector) = stuck_detector.as_mut() {
                if !completion_gate.evidence().completed {
                    let convergence_scope = match turn_capability {
                        TurnCapability::StrictReadOnly | TurnCapability::ReviewOnly => {
                            "只保留尚未完成且能改变结论的最少只读检查"
                        }
                        TurnCapability::Implement => {
                            "只执行尚未完成且能改变结果的最少实施或验证步骤"
                        }
                        TurnCapability::Deliver => "只执行尚未完成且能改变交付结果的最少步骤",
                    };
                    let mut stuck_hint: Option<String> = None;
                    let mut cursor = 0_usize;
                    for message in result_messages.iter() {
                        if message.role != "tool" {
                            continue;
                        }
                        let matched = message
                            .tool_call_id
                            .as_deref()
                            .and_then(|id| tool_calls.iter().position(|call| call.id == id))
                            .unwrap_or(cursor);
                        cursor = matched.saturating_add(1);
                        let Some(call) = tool_calls.get(matched) else {
                            continue;
                        };
                        let observation = match &message.content {
                            crate::types::MessageContent::Text(text) => text.as_str(),
                            _ => "",
                        };
                        let signature =
                            format!("{}({})", call.function.name, call.function.arguments);
                        if let Some(signal) = detector.observe(&signature, observation, false) {
                            stuck_hint = Some(signal.hint(convergence_scope));
                        }
                    }
                    if let Some(hint) = stuck_hint {
                        if let Some(last) = result_messages
                            .iter_mut()
                            .rev()
                            .find(|message| message.role == "tool")
                        {
                            if let crate::types::MessageContent::Text(text) = &mut last.content {
                                text.push_str("\n\n");
                                text.push_str(&hint);
                            }
                        }
                    }
                }
            }
            // Keep the provider's own call/result pair on the next request.
            // Only restore this batch, never earlier messages with the same id.
            if !wire_ids.is_empty() {
                if let Some(calls) = messages.last_mut().and_then(|m| m.tool_calls.as_mut()) {
                    for call in calls {
                        if let Some(id) = wire_ids.get(&call.id) {
                            call.id.clone_from(id);
                        }
                    }
                }
                for result in &mut result_messages {
                    if let Some(key) = result.tool_call_id.as_mut() {
                        if let Some(id) = wire_ids.get(key) {
                            key.clone_from(id);
                        }
                    }
                }
            }
            messages.extend(result_messages);
            if let Some(repair) = command_repair.as_ref() {
                require_tool_next = true;
                let prompt = command_repair_prompt(repair);
                persistence
                    .persist_gate_message(&prompt, "command_recovery")
                    .await?;
                messages.push(crate::types::ChatMessage {
                    role: "user".into(),
                    content: crate::types::MessageContent::Text(prompt),
                    tool_calls: None,
                    tool_call_id: None,
                    name: None,
                    reasoning_content: None,
                });
                publish_turn_activity(
                    persistence.as_ref(),
                    events.as_ref(),
                    root_turn_id.as_deref(),
                    "recovering",
                    "active",
                    "command_recovery",
                    "命令执行失败，正在检查正确调用方式",
                    Some(if command_repair_interrupted_batch {
                        "已取消失败后尚未开始的旧计划"
                    } else {
                        "正在核对 Skill 路径和命令用法"
                    }),
                    None,
                )
                .await?;
                continue;
            }
            if blocker_terminal_reason.as_deref().is_some_and(|reason| {
                matches!(reason, "permission_timed_out" | "permission_channel_closed")
            }) && !blocked_tool_result
            {
                publish_turn_activity(
                    persistence.as_ref(),
                    events.as_ref(),
                    root_turn_id.as_deref(),
                    "recovering",
                    "waiting",
                    "permission_waiting",
                    "授权通道暂时中断，系统将自动续接",
                    Some("等待安全授权通道恢复"),
                    blocker_terminal_reason.as_deref(),
                )
                .await?;
                events.emit(crate::types::StreamEvent::Done {
                    input_tokens: total_input_tokens.min(u32::MAX as u64) as u32,
                    output_tokens: total_output_tokens.min(u32::MAX as u64) as u32,
                });
                return Ok(run_outcome_for_terminal(
                    &completion_gate,
                    StopReason::PlatformIncident,
                    (total_input_tokens, total_output_tokens),
                    &last_final_text,
                ));
            }
            if let Some(summary) = structured_delivery_blocker {
                persistence
                    .persist_gate_message(&summary, "gate_blocked")
                    .await?;
                events.emit(crate::types::StreamEvent::CompletionGateAction {
                    kind: "turn_notice".into(),
                    detail: summary.clone(),
                });
                publish_turn_activity(
                    persistence.as_ref(),
                    events.as_ref(),
                    root_turn_id.as_deref(),
                    "finalizing",
                    "blocked",
                    "blocked",
                    "交付已在明确边界停止",
                    None,
                    Some("delivery_blocked"),
                )
                .await?;
                events.emit(crate::types::StreamEvent::Done {
                    input_tokens: 0,
                    output_tokens: 0,
                });
                return Ok(run_outcome_for_terminal(
                    &completion_gate,
                    StopReason::Blocked,
                    (total_input_tokens, total_output_tokens),
                    &summary,
                ));
            }
            if !blocked_tool_result {
                if let Some(action) = delivery_recovery_action {
                    finalization_pending = false;
                    blocker_summary_pending = false;
                    let retry_after = action.retry_after;
                    publish_turn_activity(
                        persistence.as_ref(),
                        events.as_ref(),
                        root_turn_id.as_deref(),
                        "recovering",
                        "active",
                        "delivery_recovery",
                        "正在自动修复交付失败并续跑",
                        None,
                        None,
                    )
                    .await?;
                    if !retry_after.is_zero() {
                        let deadline = tokio::time::Instant::now() + retry_after;
                        loop {
                            if cancel
                                .as_ref()
                                .is_some_and(|flag| flag.load(Ordering::SeqCst))
                            {
                                finish_cancelled_tool_batch(
                                    persistence.as_ref(),
                                    events.as_ref(),
                                    &[],
                                )
                                .await?;
                                return Ok(run_outcome_for_terminal(
                                    &completion_gate,
                                    StopReason::Cancelled,
                                    (total_input_tokens, total_output_tokens),
                                    &last_final_text,
                                ));
                            }
                            let now = tokio::time::Instant::now();
                            if now >= deadline {
                                break;
                            }
                            tokio::time::sleep(
                                (deadline - now).min(std::time::Duration::from_secs(1)),
                            )
                            .await;
                        }
                    }
                    messages.push(crate::types::ChatMessage {
                        role: "user".into(),
                        content: crate::types::MessageContent::Text(action.prompt),
                        tool_calls: None,
                        tool_call_id: None,
                        name: None,
                        reasoning_content: None,
                    });
                    continue;
                }
            }
            if blocked_tool_result {
                finalization_pending = true;
                blocker_summary_pending = true;
                publish_turn_activity(
                    persistence.as_ref(),
                    events.as_ref(),
                    root_turn_id.as_deref(),
                    "finalizing",
                    "blocked",
                    "blocked",
                    "正在整理阻断结果",
                    None,
                    blocker_terminal_reason.as_deref().or(Some("tool_blocked")),
                )
                .await?;
                messages.push(crate::types::ChatMessage {
                    role: "user".into(),
                    content: crate::types::MessageContent::Text(
                        // Reached only when recovery is genuinely exhausted:
                        // the same failure repeated on an unchanged head, or a
                        // blocker that needs the user. Everything technical is
                        // routed through `recoverable_delivery_prompt` above and
                        // never gets here, so "don't retry" no longer lands on
                        // work that could still have continued.
                        "工具链已在明确边界停止:同一失败在未改变的 head 上重复出现,或需要用户提供只有用户能给的输入。\
不要重试同一动作、绕过授权或把其他来源冒充等价证据;请只用已有事实生成一次简洁阻断总结,\
说明停在哪一步、已完成什么、以及需要用户做的那一件具体事。".into(),
                    ),
                    tool_calls: None,
                    tool_call_id: None,
                    name: None,
                    reasoning_content: None,
                });
                continue;
            }
            let evidence = completion_gate.evidence();
            if let Some(mut prompt) = progress_prompt.filter(|_| progress_tracker.read_only_exhausted()) {
                // The desktop gate can be clear before any requested work has started.
                let next = if !evidence.completed {
                    " Resolve only outstanding requirements, including real verification after the latest change where required. Report any blocker honestly."
                } else if turn_capability == TurnCapability::Deliver && evidence.delivery_artifact.is_none() {
                    " Continue the authorized delivery if outstanding; local checks alone are not delivery evidence."
                } else if turn_capability.is_read_only() || evidence.last_successful_verification_sequence.is_some() {
                    " If the evidence covers the entire request, give the final answer now without repeating checks. Otherwise address only the remaining authorized requirement."
                } else {
                    " Reads alone do not complete requested work. Take the next bounded authorized action now, or report the supported findings if only analysis was requested."
                };
                prompt.push_str(next);
                messages.push(crate::types::ChatMessage {
                    role: "user".into(),
                    content: crate::types::MessageContent::Text(prompt),
                    tool_calls: None,
                    tool_call_id: None,
                    name: None,
                    reasoning_content: None,
                });
            }
            if crate::policy::completion_ready_applies(finalization)
                && evidence.completed
                && evidence.last_successful_verification_sequence != last_completion_nudge_sequence
            {
                last_completion_nudge_sequence = evidence.last_successful_verification_sequence;
                finalization_pending = true;
                let ready_prompt = codefactory_agent_core::build_completion_summary_prompt();
                persistence
                    .persist_gate_message(ready_prompt, "gate_ready")
                    .await?;
                events.emit(crate::types::StreamEvent::CompletionGateAction {
                    kind: "ready".into(),
                    detail: String::new(),
                });
                publish_turn_activity(
                    persistence.as_ref(),
                    events.as_ref(),
                    root_turn_id.as_deref(),
                    "finalizing",
                    "active",
                    "finalizing",
                    "正在形成最终结果",
                    None,
                    None,
                )
                .await?;
                messages.push(crate::types::ChatMessage {
                    role: "user".into(),
                    content: crate::types::MessageContent::Text(ready_prompt.to_string()),
                    tool_calls: None,
                    tool_call_id: None,
                    name: None,
                    reasoning_content: None,
                });
            } else if wall_budget {
                let remaining = max_iterations.saturating_sub(segment_iteration + 1);
                if codefactory_agent_core::should_prompt_budget_convergence(remaining as u32) {
                    messages.push(crate::types::ChatMessage {
                        role: "user".into(),
                        content: crate::types::MessageContent::Text(
                            codefactory_agent_core::build_budget_convergence_prompt(
                                remaining as u32,
                                &evidence,
                            ),
                        ),
                        tool_calls: None,
                        tool_call_id: None,
                        name: None,
                        reasoning_content: None,
                    });
                }
                // b11: surfaces with a wall clock also converge on TIME, not just
                // on remaining rounds. Desktop has no clock (`wall_time()` is
                // None) so this never fires there.
                if let Some((remaining_secs, total_secs)) = budget.wall_time() {
                    if codefactory_agent_core::should_prompt_time_convergence(
                        remaining_secs,
                        total_secs,
                    ) {
                        messages.push(crate::types::ChatMessage {
                            role: "user".into(),
                            content: crate::types::MessageContent::Text(
                                codefactory_agent_core::build_time_convergence_prompt(
                                    remaining_secs,
                                    &evidence,
                                ),
                            ),
                            tool_calls: None,
                            tool_call_id: None,
                            name: None,
                            reasoning_content: None,
                        });
                    }
                }
            }
        }

        if emitted_terminal {
            break;
        }

        let evidence = completion_gate.evidence();
        let material_progress = codefactory_agent_core::completion_evidence_made_progress(
            &segment_start_evidence,
            &evidence,
        );
        let checkpoint_decision = crate::policy::segment_checkpoint_decision(
            &evidence,
            finalization,
            material_progress,
            stalled_chat_segments,
        );
        tracing::warn!(
            "agent loop reached segment checkpoint after {} rounds; total_rounds={}; completed={}; material_progress={}; decision={:?}",
            max_iterations,
            model_round_index,
            evidence.completed,
            material_progress,
            checkpoint_decision,
        );

        if matches!(
            checkpoint_decision,
            crate::policy::SegmentCheckpointDecision::Terminal
        ) {
            publish_turn_activity(
                persistence.as_ref(),
                events.as_ref(),
                root_turn_id.as_deref(),
                "finalizing",
                "incomplete",
                "incomplete",
                "任务尚未达到完成条件",
                None,
                Some("completion_evidence_incomplete"),
            )
            .await?;
            let blockers_json = codefactory_agent_core::completion_gate_blockers_json(&evidence);
            persistence
                .record_completion_gate_verdict(
                    root_turn_id.as_deref(),
                    "completion_evidence_incomplete",
                    &blockers_json,
                )
                .await?;
            events.emit(crate::policy::iteration_ceiling_terminal_event(
                &evidence,
                finalization,
            ));
            terminal_stop_reason = Some(StopReason::Incomplete);
            break;
        }

        // Every chat segment ends with one tools-disabled assistant update.
        // The response is streamed naturally and persisted as ordinary
        // assistant history; productive segments then continue automatically.
        let checkpoint_prompt = crate::policy::segment_checkpoint_summary_prompt(&evidence);
        messages.push(crate::types::ChatMessage {
            role: "user".into(),
            content: crate::types::MessageContent::Text(checkpoint_prompt),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            reasoning_content: None,
        });
        // Budget the actual tools-disabled envelope, including the summary prompt.
        // Keep compaction local to this request, not the continuing conversation.
        use crate::context::ContextRecoveryOutcome;
        let estimated = crate::context::estimate_prompt_tokens_with_tools(
            &messages,
            system_prompt,
            &[],
        );
        let (checkpoint_limit, _) = context_policy.context_window(estimated).await;
        let checkpoint_options = crate::transport::RoundOptions {
            require_tool: false,
            tool_outcomes_so_far: completion_sequence as usize,
            completed_tools: completed_tools.clone(),
            reasoning_effort: context_policy.round_reasoning_effort().await,
        };
        let checkpoint_round = model_round_index;
        model_round_index = model_round_index.saturating_add(1);
        let checkpoint_response = {
            let side_effect_started = evidence.last_mutation_sequence.is_some();
            let settle = |outcome, attempt| {
                settle_context_recovery(
                    persistence.as_ref(),
                    events.as_ref(),
                    root_turn_id.as_deref(),
                    outcome,
                    attempt,
                    output_started_in_run,
                    side_effect_started,
                    &completion_gate,
                    (total_input_tokens, total_output_tokens),
                    &last_final_text,
                )
            };
            let mut payload = std::borrow::Cow::Borrowed(&messages);
            let mut retry = false;
            loop {
                if context_compression {
                    context_compaction_gate
                        .authorize_compaction()
                        .await
                        .map_err(|reason| {
                            TransportError::Fatal(format!("CONTEXT_RECOVERY_FENCED: {reason}"))
                        })?;
                    let limit = if retry {
                        (checkpoint_limit / 5).max(1) * 4
                    } else {
                        checkpoint_limit
                    };
                    let compression = crate::services::compact_with_measurement(
                        compactor.as_ref(),
                        payload.into_owned(),
                        system_prompt,
                        limit,
                        &[],
                    );
                    if retry && !compression.shrank() {
                        return settle(ContextRecoveryOutcome::CompactionExhausted, 1).await;
                    }
                    if retry {
                        if let Some(root_turn_id) = root_turn_id.as_deref() {
                            persistence
                                .record_recovery_attempt(&RecoveryAttemptRow {
                                    root_turn_id: root_turn_id.to_string(),
                                    domain: "context".into(),
                                    attempt_index: 1,
                                    failure_code: "CONTEXT_OVERFLOW".into(),
                                    failure_class: "context_capacity".into(),
                                    output_started: output_started_in_run,
                                    side_effect_started,
                                    terminal_decision: "continue".into(),
                                })
                                .await?;
                        }
                    }
                    if compression.shrank() {
                        events.emit(crate::types::StreamEvent::ContextCompressed {
                            elided_count: compression.elided_count,
                            tokens_freed: compression.tokens_freed(),
                        });
                    }
                    payload = std::borrow::Cow::Owned(compression.messages);
                }
                match transport.complete(&payload, &[], &checkpoint_options).await {
                    Ok(response) => break response,
                    Err(error) if crate::context::is_context_overflow(&error.to_string()) => {
                        if !context_compression {
                            return settle(ContextRecoveryOutcome::CompressionUnavailable, 1).await;
                        }
                        if retry {
                            return settle(ContextRecoveryOutcome::OverflowAfterCompaction, 2).await;
                        }
                        // Retry only this summary, never the segment or its tools.
                        retry = true;
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        };
        let crate::transport::ModelResponse {
            text: checkpoint_text,
            tool_calls: checkpoint_tool_calls,
            usage: checkpoint_usage,
            reasoning: checkpoint_reasoning,
            effective_route: checkpoint_effective_route,
            route_change: checkpoint_route_change,
        } = checkpoint_response;
        persist_route_change(
            persistence.as_ref(),
            events.as_ref(),
            checkpoint_route_change.as_ref(),
        )
        .await?;
        let checkpoint_usage_id = usage_request_id(&usage_run_id, checkpoint_round);
        if let Some(round_usage) = checkpoint_usage.as_ref() {
            record_usage_event_for_round(
                persistence.as_ref(),
                events.as_ref(),
                &usage_identity_for_route(&usage_identity, checkpoint_effective_route.as_ref()),
                round_usage,
                checkpoint_round,
            )
            .await;
        }
        if !checkpoint_tool_calls.is_empty() {
            let notice = format!(
                "连续执行检查点返回了 {} 个未执行的工具请求。为避免会话记录与实际文件状态不一致，\
本轮已安全停止，当前进度和失败证据已保存，并已转入系统内部修复。",
                checkpoint_tool_calls.len()
            );
            persistence
                .persist_gate_message(&notice, "turn_notice")
                .await?;
            events.emit(crate::types::StreamEvent::CompletionGateAction {
                kind: "turn_notice".into(),
                detail: notice.clone(),
            });
            publish_turn_activity(
                persistence.as_ref(),
                events.as_ref(),
                root_turn_id.as_deref(),
                "finalizing",
                "failed_internal",
                "failed_internal",
                "系统检查点协议异常",
                None,
                Some("checkpoint_protocol_violation"),
            )
            .await?;
            events.emit(crate::types::StreamEvent::Error { message: notice });
            return Ok(run_outcome_for_terminal(
                &completion_gate,
                StopReason::FailedInternal,
                (total_input_tokens, total_output_tokens),
                &last_final_text,
            ));
        }
        let checkpoint_message_id = persistence
            .persist_message(
                "assistant",
                &checkpoint_text,
                checkpoint_usage
                    .as_ref()
                    .map(|usage| usage.prompt_tokens as i64),
                checkpoint_usage
                    .as_ref()
                    .map(|usage| usage.completion_tokens as i64),
                None,
                checkpoint_reasoning.as_deref(),
                checkpoint_effective_route
                    .as_ref()
                    .map(|route| route.endpoint_name.as_str()),
                checkpoint_effective_route
                    .as_ref()
                    .map(|route| route.model_id.as_str()),
                Some(&checkpoint_usage_id),
            )
            .await?;
        messages.push(crate::types::ChatMessage {
            role: "assistant".into(),
            content: crate::types::MessageContent::Text(checkpoint_text.clone()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            reasoning_content: checkpoint_reasoning,
        });

        match checkpoint_decision {
            crate::policy::SegmentCheckpointDecision::Complete => {
                last_final_text = checkpoint_text.clone();
                last_final_message_id = checkpoint_message_id;
                events.emit(crate::types::StreamEvent::Done {
                    input_tokens: checkpoint_usage
                        .as_ref()
                        .map_or(0, |usage| usage.prompt_tokens),
                    output_tokens: checkpoint_usage
                        .as_ref()
                        .map_or(0, |usage| usage.completion_tokens),
                });
                break;
            }
            crate::policy::SegmentCheckpointDecision::Continue => {
                stalled_chat_segments = if material_progress {
                    0
                } else {
                    stalled_chat_segments.saturating_add(1)
                };
                if !budget.may_continue(model_round_index) {
                    let notice = "执行环境已到安全停止点，当前进度已保存。\
系统将保留原目标并转入平台恢复队列；本轮不标记为完成。";
                    persistence
                        .persist_gate_message(notice, "turn_notice")
                        .await?;
                    events.emit(crate::types::StreamEvent::CompletionGateAction {
                        kind: "turn_notice".into(),
                        detail: notice.into(),
                    });
                    publish_turn_activity(
                        persistence.as_ref(),
                        events.as_ref(),
                        root_turn_id.as_deref(),
                        "waiting",
                        "platform_incident",
                        "platform_incident",
                        "执行平台暂不可用",
                        Some("等待系统恢复执行环境"),
                        Some("execution_budget_exhausted"),
                    )
                    .await?;
                    events.emit(crate::types::StreamEvent::Done {
                        input_tokens: 0,
                        output_tokens: 0,
                    });
                    return Ok(run_outcome_for_terminal(
                        &completion_gate,
                        StopReason::PlatformIncident,
                        (total_input_tokens, total_output_tokens),
                        &last_final_text,
                    ));
                }
                messages.push(crate::types::ChatMessage {
                    role: "user".into(),
                    content: crate::types::MessageContent::Text(
                        "继续执行原任务。依据刚才的检查点直接采取下一步，不要重新规划，\
不要询问用户是否继续；只有完成、真实不可恢复阻塞、新增授权或用户停止时才能结束。"
                            .into(),
                    ),
                    tool_calls: None,
                    tool_call_id: None,
                    name: None,
                    reasoning_content: None,
                });
            }
            crate::policy::SegmentCheckpointDecision::Pause(notice) => {
                persistence
                    .persist_gate_message(&notice, "turn_notice")
                    .await?;
                events.emit(crate::types::StreamEvent::CompletionGateAction {
                    kind: "turn_notice".into(),
                    detail: notice,
                });
                publish_turn_activity(
                    persistence.as_ref(),
                    events.as_ref(),
                    root_turn_id.as_deref(),
                    "finalizing",
                    "failed_internal",
                    "failed_internal",
                    "系统未能取得可验证进展",
                    None,
                    Some("stalled_recovery_exhausted"),
                )
                .await?;
                events.emit(crate::types::StreamEvent::Done {
                    input_tokens: 0,
                    output_tokens: 0,
                });
                return Ok(run_outcome_for_terminal(
                    &completion_gate,
                    StopReason::FailedInternal,
                    (total_input_tokens, total_output_tokens),
                    &last_final_text,
                ));
            }
            crate::policy::SegmentCheckpointDecision::Terminal => {
                unreachable!("non-chat terminal checkpoint was handled before finalization")
            }
        }
    }

    // The loop fell out of its segments: either a terminal reply already
    // emitted (emitted_terminal) or the ceiling/budget stopped it.
    let stop_reason = terminal_stop_reason.unwrap_or(if emitted_terminal {
        StopReason::Finished
    } else {
        StopReason::IterationCeiling
    });
    let mut outcome = run_outcome_for_terminal(
        &completion_gate,
        stop_reason,
        (total_input_tokens, total_output_tokens),
        &last_final_text,
    );
    if outcome.stop_reason == StopReason::Finished {
        if let Some(evidence) = thin_final_evidence {
            outcome.completion_evidence = evidence;
        }
    }
    outcome.final_message_id = last_final_message_id;
    Ok(outcome)
}

/// The `RunOutcome` for a terminal. The desktop adapter discards it (it already
/// emitted the terminal `StreamEvent`), so only the completion evidence is
/// filled; the sidecar slice will populate `final_text`/tokens.
fn run_outcome_for_terminal(
    gate: &codefactory_agent_core::CompletionGate,
    stop_reason: StopReason,
    tokens: (u64, u64),
    final_text: &str,
) -> RunOutcome {
    RunOutcome {
        final_text: final_text.to_string(),
        final_message_id: None,
        completion_evidence: gate.evidence(),
        input_tokens: tokens.0,
        output_tokens: tokens.1,
        stop_reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;

    use crate::events::CollectingEventSink;
    use crate::journal::{NullBudget, PersistResult};
    use crate::services::{
        AllowAllPermissions, CompactionOutcome, ContextCompactionGate, ContextCompactor,
        NoOpFactChecker, NoOpHooks, PermissionDenial, PermissionDenialReason, PermissionGateway,
    };
    use crate::tool::{ToolBackend, ToolCtx, ToolInvocationResult};
    use crate::transport::{ModelResponse, ModelTransport, RoundOptions};
    use crate::types::{
        ChatMessage, ContentPart, FunctionCall, FunctionDefinition, ImageUrl, MessageContent,
        StreamEvent, ToolDefinition,
    };
    use codefactory_agent_core::ToolKind;

    struct ScriptedTransport {
        responses: Mutex<VecDeque<Result<ModelResponse, TransportError>>>,
        calls: Mutex<Vec<usize>>,
        require_tool: Mutex<Vec<bool>>,
        requests: Mutex<Vec<Vec<ChatMessage>>>,
        advertised_tools: Mutex<Vec<Vec<ToolDefinition>>>,
        completed: Mutex<Vec<crate::transport::CompletedTools>>,
    }

    impl ScriptedTransport {
        fn new(responses: Vec<ModelResponse>) -> Self {
            Self {
                responses: Mutex::new(responses.into_iter().map(Ok).collect()),
                calls: Mutex::new(Vec::new()),
                require_tool: Mutex::new(Vec::new()),
                requests: Mutex::new(Vec::new()),
                advertised_tools: Mutex::new(Vec::new()),
                completed: Mutex::new(Vec::new()),
            }
        }

        fn advertised_tool_counts(&self) -> Vec<usize> {
            self.calls.lock().expect("calls").clone()
        }

        /// The exact tool schemas handed to the provider each round — the only
        /// way to prove which tools the model could actually see, and what their
        /// descriptions told it.
        fn advertised_tools(&self) -> Vec<Vec<ToolDefinition>> {
            self.advertised_tools.lock().expect("tools").clone()
        }

        /// The exact message list handed to the provider each round — the only
        /// way to prove what the model actually saw.
        fn requests(&self) -> Vec<Vec<ChatMessage>> {
            self.requests.lock().expect("requests").clone()
        }

        fn require_tool_flags(&self) -> Vec<bool> {
            self.require_tool.lock().expect("require tool").clone()
        }

        fn from_results(responses: Vec<Result<ModelResponse, TransportError>>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
                calls: Mutex::new(Vec::new()),
                require_tool: Mutex::new(Vec::new()),
                requests: Mutex::new(Vec::new()),
                advertised_tools: Mutex::new(Vec::new()),
                completed: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl ModelTransport for ScriptedTransport {
        async fn complete(
            &self,
            messages: &[ChatMessage],
            tools: &[ToolDefinition],
            opts: &RoundOptions,
        ) -> Result<ModelResponse, TransportError> {
            self.completed.lock().unwrap().push(opts.completed_tools.clone());
            self.calls.lock().expect("calls").push(tools.len());
            self.require_tool
                .lock()
                .expect("require tool")
                .push(opts.require_tool);
            self.advertised_tools
                .lock()
                .expect("tools")
                .push(tools.to_vec());
            self.requests
                .lock()
                .expect("requests")
                .push(messages.to_vec());
            self.responses
                .lock()
                .expect("responses")
                .pop_front()
                .unwrap_or_else(|| Err(TransportError::Fatal("script exhausted".into())))
        }
    }

    #[derive(Default)]
    struct RecordingPersistence {
        restart_ids: Option<(&'static str, &'static str)>,
        unique_declarations: Option<Mutex<BTreeSet<String>>>,
        denied_ids: Mutex<Vec<String>>,
        pending_checks: Mutex<BTreeSet<String>>,
        messages: Mutex<Vec<(String, String, Option<String>)>>,
        notices: Mutex<Vec<(String, String)>>,
        notice_markers: Mutex<BTreeSet<String>>,
        usage_ids: Mutex<Vec<String>>,
        tool_call_count: AtomicUsize,
        activity_fail_kind: Mutex<Option<String>>,
        recovery_attempts: Mutex<Vec<RecoveryAttemptRow>>,
        activities: Mutex<Vec<crate::journal::TurnActivityUpdate>>,
    }

    #[async_trait::async_trait]
    impl Persistence for RecordingPersistence {
        async fn bind_restart_tool_ids(
            &self, _: &str, calls: &mut [ToolCall],
        ) -> PersistResult<std::collections::HashMap<String, String>> {
            let mut ids = std::collections::HashMap::new();
            if let Some((wire, local)) = self.restart_ids {
                for call in calls.iter_mut().filter(|c| c.id == wire) {
                    call.id = local.into();
                    ids.insert(local.into(), wire.into());
                }
            }
            Ok(ids)
        }

        async fn pending_project_tests(
            &self, _: Option<&str>, _: Option<&crate::tool::MutationPermit>,
            change: crate::journal::ProjectTestChange<'_>,
        ) -> PersistResult<bool> {
            use crate::journal::ProjectTestChange;
            let mut keys = self.pending_checks.lock().unwrap();
            match change {
                ProjectTestChange::Inspect => {}
                ProjectTestChange::Start(key) => { keys.insert(key.to_owned()); }
                ProjectTestChange::Passed(passed) => keys.retain(|key| !passed.contains(key)),
            }
            Ok(!keys.is_empty())
        }

        async fn record_recovery_attempt(&self, attempt: &RecoveryAttemptRow) -> PersistResult<()> {
            self.recovery_attempts
                .lock()
                .expect("recovery attempts")
                .push(attempt.clone());
            Ok(())
        }

        async fn update_turn_activity(
            &self,
            update: &crate::journal::TurnActivityUpdate,
        ) -> PersistResult<i64> {
            let should_fail = {
                let mut kind = self.activity_fail_kind.lock().expect("activity fail kind");
                if kind.as_deref() == Some(update.recent_activity_kind.as_str()) {
                    kind.take();
                    true
                } else {
                    false
                }
            };
            if should_fail {
                return Err(crate::journal::PersistError {
                    message: "injected activity failure".into(),
                });
            }
            self.activities
                .lock()
                .expect("activities")
                .push(update.clone());
            Ok(1)
        }

        async fn persist_steer(
            &self,
            _: Option<&str>,
            _: TurnCapability,
            content: &str,
            queue_id: Option<&str>,
        ) -> PersistResult<Option<String>> {
            if let Some(id) = queue_id {
                assert_eq!(id, "claimed-by-scheduler");
                return Ok(None);
            }
            self.persist_message("user", content, None, None, None, None, None, None, None)
                .await
        }

        async fn persist_message(
            &self,
            role: &str,
            content: &str,
            _input_tokens: Option<i64>,
            _output_tokens: Option<i64>,
            tool_calls: Option<&[ToolCall]>,
            _reasoning_content: Option<&str>,
            _endpoint_id: Option<&str>,
            _model_id: Option<&str>,
            usage_request_id: Option<&str>,
        ) -> PersistResult<Option<String>> {
            if let (Some(seen), Some(calls)) = (&self.unique_declarations, tool_calls) {
                let mut seen = seen.lock().unwrap();
                if calls.iter().any(|tc| seen.contains(&tc.id)) {
                    return Err(PersistError {
                        message: "tool call already recorded".into(),
                    });
                }
                seen.extend(calls.iter().map(|tc| tc.id.clone()));
            }
            let id = format!("m{}", self.messages.lock().expect("messages").len());
            self.messages.lock().expect("messages").push((
                role.into(),
                content.into(),
                usage_request_id.map(str::to_owned),
            ));
            Ok(Some(id))
        }

        async fn persist_gate_message(&self, content: &str, state: &str) -> PersistResult<()> {
            self.notices
                .lock()
                .expect("notices")
                .push((state.into(), content.into()));
            Ok(())
        }

        async fn persist_gate_message_once(
            &self,
            marker: &str,
            content: &str,
            state: &str,
        ) -> PersistResult<bool> {
            if !self
                .notice_markers
                .lock()
                .expect("notice markers")
                .insert(marker.into())
            {
                return Ok(false);
            }
            self.persist_gate_message(content, state)
                .await
                .map(|()| true)
        }

        async fn root_turn_tool_call_count(&self, _root_turn_id: &str) -> PersistResult<usize> {
            Ok(self.tool_call_count.load(Ordering::SeqCst))
        }

        async fn mark_rejected_candidate(&self, _message_id: Option<&str>) -> PersistResult<()> {
            Ok(())
        }

        async fn record_tool_call_started(
            &self,
            _message_id: &str,
            _tool_call: &ToolCall,
        ) -> PersistResult<()> {
            self.tool_call_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn record_tool_call_outcome(
            &self,
            tool_call: &ToolCall,
            status: &str,
            _result: Option<&str>,
            _error: Option<&str>,
            _duration_ms: u64,
        ) -> PersistResult<()> {
            if status == "denied" {
                self.denied_ids.lock().unwrap().push(tool_call.id.clone());
            }
            Ok(())
        }

        async fn persist_cancelled_tool_batch(
            &self,
            remaining: &[ToolCall],
        ) -> PersistResult<Vec<String>> {
            Ok(remaining.iter().map(|_| "cancelled".into()).collect())
        }

        async fn record_usage(&self, row: UsageRow<'_>) -> PersistResult<bool> {
            self.usage_ids
                .lock()
                .expect("usage ids")
                .push(row.request_id);
            Ok(true)
        }
    }

    struct ThinBrowserTools;

    #[async_trait::async_trait]
    impl ToolBackend for ThinBrowserTools {
        async fn thin_mode(&self, _: &str) -> bool { true }
        async fn list_schemas(&self) -> Vec<ToolDefinition> { vec![tool_definition()] }
        async fn execute(&self, call: &ToolCall, args: &serde_json::Value, _: &ToolCtx)
            -> Result<ToolInvocationResult, ToolError> {
            let failed = args["action"] != "open";
            Ok(ToolInvocationResult {
                content: if failed { "browser command rejected" } else { "Example Domain" }.into(),
                is_error: failed,
                status: if failed { crate::tool::ToolExecutionStatus::Error } else { crate::tool::ToolExecutionStatus::Done },
                command: format!("{} {}", call.function.name, args["action"]),
                kind: ToolKind::Mutation, return_code: Some(if failed { 1 } else { 0 }),
                stdout: String::new(), stderr: String::new(),
                error: failed.then(|| "browser command rejected".into()), metadata: None,
                next_working_directory: None, duration_ms: 1,
            })
        }
    }

    #[tokio::test]
    async fn browser_result_followup_failure_reaches_live_and_reopened_chat() {
        for (failure, cause) in [
            ("MODEL_OUTPUT_EMPTY: no usable output", "空"),
            ("MODEL_OUTPUT_TRUNCATED: length", "截断"),
            ("MODEL_OUTPUT_PROVIDER_ERROR: confidential-fixture", "服务"),
            ("MODEL_OUTPUT_REJECTED: authentication", "权限"),
            ("MODEL_OUTPUT_REPLAY: retry budget exhausted", "已完成"),
            ("MODEL_OUTPUT_STREAM: retry budget exhausted", "中断"),
            ("OpenAI-compatible stream ended before [DONE] or finish_reason", "中断"),
            ("HTTP 400 Bad Request: confidential-fixture", "400"),
        ] {
            let transport = Arc::new(ScriptedTransport::from_results(vec![
                Ok(response("", vec![call("read-page", "browser_session", serde_json::json!({"action":"open","url":"https://example.com"}))], 0)),
                Err(TransportError::Fatal(failure.into())),
            ]));
            let persistence = Arc::new(RecordingPersistence::default());
            let events = Arc::new(CollectingEventSink::new());
            let mut svc = services(transport.clone(), persistence.clone(), events.clone());
            svc.tools = Arc::new(ThinBrowserTools);
            let result = run_agent_loop(inputs(), config(), svc).await;
            let sent = transport.requests();
            assert_eq!(sent.len(), 2);
            assert!(sent[1].iter().any(|m| m.role == "tool" && matches!(&m.content,
                MessageContent::Text(t) if t.contains("Example Domain"))));
            let stream = events.events();
            assert!(!stream.iter().any(|e| matches!(e, StreamEvent::Done { .. })));
            // The UI intentionally ignores non-control events after the terminal watermark.
            let before_close = stream.iter().take_while(|e| !matches!(e,
                StreamEvent::TurnActivityUpdated { terminal_reason: Some(_), .. }));
            let usage: Vec<_> = before_close.clone().filter_map(|e| match e {
                StreamEvent::InterruptedUsage { input_tokens, output_tokens } => Some((*input_tokens, *output_tokens)),
                _ => None,
            }).collect();
            assert_eq!(usage, [(1, 2)], "only the first, provider-reported round counts");
            let visible: Vec<_> = before_close.filter_map(|e| match e {
                StreamEvent::CompletionGateAction { kind, detail } if kind == "turn_notice" => Some(detail),
                _ => None,
            }).collect();
            assert_eq!(visible.len(), 1, "{failure} must reach the tool timeline before settlement");
            let msg = visible[0];
            assert!(msg.contains("模型") && msg.contains(cause) && !msg.contains("confidential-fixture"), "{msg}");
            assert_eq!(persistence.notices.lock().unwrap().iter().filter(|(k, v)| k == "turn_notice" && v == msg).count(), 1);
            if failure.starts_with("MODEL_OUTPUT_") {
                assert_eq!(result.unwrap().stop_reason, StopReason::FailedInternal);
            } else {
                assert!(result.unwrap_err().to_string().contains(failure), "preserve the recovery path");
            }
        }
    }

    #[tokio::test]
    async fn restarted_call_uses_local_events_but_provider_id_for_stream_recovery() {
        let transport = Arc::new(ScriptedTransport::new(vec![
            response("", vec![call("call_0", "browser_session", serde_json::json!({"action":"open"}))], 0),
            response("Example Domain", vec![], 1),
        ]));
        let journal = Arc::new(RecordingPersistence {
            restart_ids: Some(("call_0", "local-retry")), ..Default::default()
        });
        let events = Arc::new(CollectingEventSink::new());
        let mut svc = services(transport.clone(), journal, events.clone());
        svc.tools = Arc::new(ThinBrowserTools);
        let mut cfg = config();
        cfg.max_iterations = 6;
        run_agent_loop(inputs(), cfg, svc).await.unwrap();
        assert!(events.events().iter().any(|e| matches!(e,
            StreamEvent::ToolResult { tool_call_id, status, .. } if tool_call_id == "local-retry" && status == "done")));
        let requests = transport.requests();
        let sent = &requests[1];
        let assistant = sent.iter().find_map(|m| m.tool_calls.as_ref()).unwrap();
        assert_eq!(assistant[0].id, "call_0");
        assert!(sent.iter().any(|m| m.role == "tool" && m.tool_call_id.as_deref() == Some("call_0")));
        let completed = transport.completed.lock().unwrap();
        let replay = call("call_0", "browser_session", serde_json::json!({"action":"open","timeout_sec":60}));
        assert!(completed[1].contains(&replay), "stream recovery must recognize the provider id");
    }

    #[tokio::test]
    async fn thin_browser_error_final_answer_is_accepted_once() {
        let transport = Arc::new(ScriptedTransport::new(vec![
            response("", vec![call("open", "browser_session", serde_json::json!({"action":"open","url":"https://example.com"}))], 0),
            response("", vec![call("tabs", "browser_session", serde_json::json!({"action":"tabs"}))], 1),
            response("Example Domain；后续命令报错，已说明。", vec![], 2),
        ]));
        let persistence = Arc::new(RecordingPersistence::default());
        let mut svc = services(transport.clone(), persistence.clone(), Arc::new(CollectingEventSink::new()));
        svc.tools = Arc::new(ThinBrowserTools);
        let mut cfg = config();
        cfg.max_iterations = 8;
        let outcome = run_agent_loop(inputs(), cfg, svc).await.unwrap();
        assert_eq!(outcome.stop_reason, StopReason::Finished);
        assert!(outcome.completion_evidence.completed, "{:?}", outcome.completion_evidence);
        assert!(outcome.completion_evidence.blockers.is_empty());
        assert_eq!(transport.requests().len(), 3, "no repeated final answer");
        let completed = transport.completed.lock().unwrap();
        let opened = call("fresh-id", "browser_session", serde_json::json!({"url":"https://example.com","action":"open"}));
        assert!(!completed[0].contains(&opened));
        assert!(completed[1].contains(&opened) && completed[2].contains(&opened));
        assert!(!completed[2].contains(&call("tabs", "browser_session", serde_json::json!({"action":"tabs"}))));
        assert!(!completed[2].contains(&call("other", "browser_session", serde_json::json!({"action":"open","url":"https://example.org"}))));
        assert_eq!(persistence.messages.lock().unwrap().iter().filter(|(role, text, _)|
            role == "assistant" && text.starts_with("Example Domain")).count(), 1);
        assert!(!persistence.notices.lock().unwrap().iter().any(|(kind, _)| kind == "gate_recovery"));
    }

    struct ThinUnwatchedTools;

    #[async_trait::async_trait]
    impl ToolBackend for ThinUnwatchedTools {
        async fn thin_mode(&self, _: &str) -> bool { true }
        async fn external_wait_completion_hint(&self, _: &str) -> Option<String> {
            Some("请挂监视；没有执行者时交由用户决定是否继续等待。".into())
        }
        async fn list_schemas(&self) -> Vec<ToolDefinition> { vec![tool_definition()] }
        async fn execute(&self, _: &ToolCall, _: &serde_json::Value, _: &ToolCtx)
            -> Result<ToolInvocationResult, ToolError> { unreachable!() }
    }

    #[tokio::test]
    async fn thin_unwatched_final_answer_never_requests_a_second_answer() {
        let transport = Arc::new(ScriptedTransport::new(vec![
            response("等待 CI 完成，成果在 PR #42。", vec![], 0),
        ]));
        let persistence = Arc::new(RecordingPersistence::default());
        let mut svc = services(transport.clone(), persistence.clone(), Arc::new(CollectingEventSink::new()));
        svc.tools = Arc::new(ThinUnwatchedTools);
        let outcome = run_agent_loop(inputs(), config(), svc).await.unwrap();
        assert_eq!(outcome.stop_reason, StopReason::Finished);
        assert_eq!(transport.requests().len(), 1);
        assert_eq!(persistence.messages.lock().unwrap().iter().filter(|(role, text, _)|
            role == "assistant" && text.contains("PR #42")).count(), 1);
        assert!(persistence.notices.lock().unwrap().is_empty());
    }

    struct ScriptedTools;

    #[async_trait::async_trait]
    impl ToolBackend for ScriptedTools {
        async fn list_schemas(&self) -> Vec<ToolDefinition> {
            vec![tool_definition()]
        }

        async fn execute(
            &self,
            call: &ToolCall,
            _args: &serde_json::Value,
            _ctx: &ToolCtx,
        ) -> Result<ToolInvocationResult, ToolError> {
            let verification = call.function.name == "bash";
            Ok(ToolInvocationResult {
                content: if verification {
                    "test result: ok. 1 passed; 0 failed".into()
                } else {
                    "updated src/lib.rs".into()
                },
                is_error: false,
                status: crate::tool::ToolExecutionStatus::Done,
                command: call.function.name.clone(),
                kind: if verification {
                    ToolKind::Verification
                } else {
                    ToolKind::Mutation
                },
                return_code: Some(0),
                stdout: if verification {
                    "test result: ok".into()
                } else {
                    String::new()
                },
                stderr: String::new(),
                error: None,
                metadata: None,
                next_working_directory: None,
                duration_ms: 1,
            })
        }
    }

    #[derive(Default)]
    struct CommandRecoveryTools {
        executed: Mutex<Vec<String>>,
    }

    impl CommandRecoveryTools {
        fn executed(&self) -> Vec<String> {
            self.executed.lock().expect("executed").clone()
        }
    }

    #[async_trait::async_trait]
    impl ToolBackend for CommandRecoveryTools {
        async fn list_schemas(&self) -> Vec<ToolDefinition> {
            vec![tool_definition()]
        }

        async fn execute(
            &self,
            call: &ToolCall,
            args: &serde_json::Value,
            _ctx: &ToolCtx,
        ) -> Result<ToolInvocationResult, ToolError> {
            let command = args
                .get("command")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| call.function.name.clone());
            self.executed
                .lock()
                .expect("executed")
                .push(command.clone());
            if args.get("path").and_then(serde_json::Value::as_str) == Some("synthetic-missing") {
                return Ok(ToolInvocationResult {
                    content: "synthetic read failed".into(), is_error: true,
                    status: crate::tool::ToolExecutionStatus::Error,
                    command, kind: ToolKind::ReadOnly, return_code: Some(1),
                    stdout: String::new(), stderr: "synthetic missing".into(),
                    error: Some("synthetic missing".into()), metadata: None,
                    next_working_directory: None, duration_ms: 1,
                });
            }
            if command.starts_with("cd \"/synthetic/project with spaces/missing\"") {
                return Ok(ToolInvocationResult {
                    content: "synthetic resource not found".into(), is_error: true,
                    status: crate::tool::ToolExecutionStatus::Error,
                    command: command.clone(), kind: ToolKind::ReadOnly,
                    return_code: Some(1), stdout: String::new(), stderr: "missing resource".into(),
                    error: Some("missing resource".into()),
                    metadata: Some(serde_json::json!({"code": "resource_not_found", "command_repair_required": true})),
                    next_working_directory: None, duration_ms: 1,
                });
            }
            if command == "old-skill-cli run" {
                return Ok(ToolInvocationResult {
                    content: "zsh: command not found: old-skill-cli".into(),
                    is_error: true,
                    status: crate::tool::ToolExecutionStatus::Error,
                    command,
                    kind: ToolKind::ReadOnly,
                    return_code: Some(127),
                    stdout: String::new(),
                    stderr: "zsh: command not found: old-skill-cli".into(),
                    error: Some("zsh: command not found: old-skill-cli".into()),
                    metadata: Some(serde_json::json!({
                        "code": "command_not_found",
                        "recoverable": true,
                        "system_owned": true,
                        "command_repair_required": true,
                        "command_fingerprint": codefactory_agent_core::command_fingerprint("old-skill-cli run", &_ctx.working_directory.to_string_lossy(), 300)
                    })),
                    next_working_directory: None,
                    duration_ms: 1,
                });
            }
            if command == "agentcenter skill add agentcenter-skill-finder -g -f 2>&1" {
                return Ok(ToolInvocationResult {
                    content: "Command timed out after 300s".into(),
                    is_error: true,
                    status: crate::tool::ToolExecutionStatus::Error,
                    command: command.clone(),
                    kind: ToolKind::Mutation,
                    return_code: None,
                    stdout: String::new(),
                    stderr: "Command timed out after 300s".into(),
                    error: Some("Command timed out after 300s".into()),
                    metadata: Some(serde_json::json!({
                        "code": "command_timeout",
                        "recoverable": true,
                        "system_owned": true,
                        "command_repair_required": true,
                        "command_fingerprint": "agentcenter-timeout-fingerprint",
                        "effective_timeout_sec": 300
                    })),
                    next_working_directory: None,
                    duration_ms: 300_000,
                });
            }
            Ok(ToolInvocationResult {
                content: if call.function.name == "read_file" {
                    "usage: correct-skill-cli run".into()
                } else {
                    "SKILL_RECOVERY_OK".into()
                },
                is_error: false,
                status: crate::tool::ToolExecutionStatus::Done,
                command,
                kind: if call.function.name == "write_file" { ToolKind::Mutation } else { ToolKind::ReadOnly },
                return_code: Some(0),
                stdout: "SKILL_RECOVERY_OK".into(),
                stderr: String::new(),
                error: None,
                metadata: None,
                next_working_directory: None,
                duration_ms: 1,
            })
        }
    }

    struct BlockedDeliveryTools;

    #[async_trait::async_trait]
    impl ToolBackend for BlockedDeliveryTools {
        async fn list_schemas(&self) -> Vec<ToolDefinition> {
            vec![tool_definition()]
        }

        async fn execute(
            &self,
            _call: &ToolCall,
            _args: &serde_json::Value,
            _ctx: &ToolCtx,
        ) -> Result<ToolInvocationResult, ToolError> {
            Ok(ToolInvocationResult {
                content: "delivery requires an external signing identity".into(),
                is_error: false,
                status: crate::tool::ToolExecutionStatus::Blocked,
                command: "deliver_changes".into(),
                kind: ToolKind::Mutation,
                return_code: Some(1),
                stdout: String::new(),
                stderr: String::new(),
                error: None,
                metadata: Some(serde_json::json!({
                    "status": "blocked",
                    "stage": "release_signing",
                    "code": "delivery_signing_identity_required",
                    "recoverable": false,
                    "recovery_class": "core_input_required",
                    "requested_ceiling": "through_release",
                    "reached_state": "release_triggered",
                    "next_action": "provide the external signing identity once"
                })),
                next_working_directory: None,
                duration_ms: 1,
            })
        }
    }

    /// Long-running tool double whose completion is driven by the heartbeats
    /// the loop actually published, never by a wall-clock sleep.
    ///
    /// Its predecessor slept for a fixed delay while the tests asserted how
    /// many heartbeats fit inside that delay. That made every cadence
    /// assertion a race against the scheduler: on a loaded runner only one
    /// heartbeat lands inside a 45ms window and CI goes red for scheduling
    /// reasons rather than for a defect (#417). Worse, `tokio::time::timeout`
    /// polls the tool before it checks the deadline, so a tool that comes due
    /// in the same instant as the heartbeat always wins the tie.
    ///
    /// Holding the tool open until the loop has published `release_after`
    /// heartbeats makes "the loop keeps reporting while a tool runs" an
    /// assertion about the loop's behaviour. It also gives the elapsed-time
    /// assertions a monotonic floor for free: the k-th heartbeat cannot fire
    /// before `k * tool_heartbeat_interval` has elapsed.
    struct HeartbeatGatedTools {
        events: Arc<CollectingEventSink>,
        /// Heartbeats to observe before returning. `None` never returns, so the
        /// turn has to end some other way (cancellation).
        release_after: Option<usize>,
        /// Flipped once, the moment execution starts, so a test can make the
        /// loop observe cancellation while this tool is genuinely in flight.
        cancel_on_start: Option<Arc<AtomicBool>>,
        /// Terminal status of the eventual result.
        fails: bool,
    }

    impl HeartbeatGatedTools {
        /// Succeeds once the loop has published `heartbeats` of them.
        fn releasing_after(events: Arc<CollectingEventSink>, heartbeats: usize) -> Self {
            Self {
                events,
                release_after: Some(heartbeats),
                cancel_on_start: None,
                fails: false,
            }
        }

        /// Same gate, but reports a recoverable tool failure.
        fn failing_after(events: Arc<CollectingEventSink>, heartbeats: usize) -> Self {
            Self {
                fails: true,
                ..Self::releasing_after(events, heartbeats)
            }
        }

        /// Never returns, and raises `cancel` as soon as the loop starts it.
        fn cancelled_in_flight(events: Arc<CollectingEventSink>, cancel: Arc<AtomicBool>) -> Self {
            Self {
                release_after: None,
                cancel_on_start: Some(cancel),
                ..Self::releasing_after(events, 0)
            }
        }

        /// Heartbeats the loop has published so far. Counted from the sink
        /// rather than from a timer, so a heartbeat whose persistence was
        /// injected to fail correctly does not count: it never reached a user.
        fn published_heartbeats(&self) -> usize {
            self.events
                .events()
                .iter()
                .filter(|event| {
                    matches!(
                        event,
                        StreamEvent::TurnActivityUpdated {
                            recent_activity_kind,
                            ..
                        } if recent_activity_kind == "tool_wait"
                    )
                })
                .count()
        }
    }

    #[derive(Default)]
    struct SystemOwnedWaitingTools {
        calls: AtomicUsize,
        registered_pr_wait: bool,
    }

    #[async_trait::async_trait]
    impl ToolBackend for SystemOwnedWaitingTools {
        async fn list_schemas(&self) -> Vec<ToolDefinition> {
            vec![tool_definition()]
        }

        async fn execute(
            &self,
            call: &ToolCall,
            _args: &serde_json::Value,
            _ctx: &ToolCtx,
        ) -> Result<ToolInvocationResult, ToolError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(ToolInvocationResult {
                content: "外部状态尚未确认，系统将只读对账。".into(),
                is_error: false,
                status: crate::tool::ToolExecutionStatus::Waiting,
                command: call.function.name.clone(),
                kind: ToolKind::Mutation,
                return_code: None,
                stdout: String::new(),
                stderr: String::new(),
                error: None,
                metadata: Some(if call.function.name == "deliver_changes" && !self.registered_pr_wait {
                    serde_json::json!({
                        "code": "tool_result_unknown", "recoverable": false,
                        "system_owned": true, "next_action": "inspect_preserved_work"
                    })
                } else { serde_json::json!({
                    "code": if call.function.name == "deliver_changes" { "thin_pr_observation" } else { "external_state_uncertain" },
                    "recoverable": true,
                    "system_owned": true,
                    "next_action": "observe_only_reconcile",
                }) }),
                next_working_directory: None,
                duration_ms: 1,
            })
        }
    }

    #[async_trait::async_trait]
    impl ToolBackend for HeartbeatGatedTools {
        async fn list_schemas(&self) -> Vec<ToolDefinition> {
            vec![tool_definition()]
        }

        async fn execute(
            &self,
            call: &ToolCall,
            _args: &serde_json::Value,
            _ctx: &ToolCtx,
        ) -> Result<ToolInvocationResult, ToolError> {
            if let Some(cancel) = &self.cancel_on_start {
                cancel.store(true, Ordering::SeqCst);
            }
            // Yield — never sleep — until the loop has published the heartbeats
            // this case is about. The loop re-polls this future at the top of
            // every heartbeat interval, so the gate advances with the loop
            // instead of with the clock.
            let release_after = self.release_after.unwrap_or(usize::MAX);
            while self.published_heartbeats() < release_after {
                tokio::task::yield_now().await;
            }
            Ok(if self.fails {
                ToolInvocationResult {
                    content: "command failed and can be repaired".into(),
                    is_error: true,
                    status: crate::tool::ToolExecutionStatus::Error,
                    command: call.function.name.clone(),
                    kind: ToolKind::Verification,
                    return_code: Some(1),
                    stdout: String::new(),
                    stderr: "failed".into(),
                    error: Some("failed".into()),
                    metadata: None,
                    next_working_directory: None,
                    duration_ms: 1,
                }
            } else {
                ToolInvocationResult {
                    content: "long tool finished".into(),
                    is_error: false,
                    status: crate::tool::ToolExecutionStatus::Done,
                    command: call.function.name.clone(),
                    kind: ToolKind::Verification,
                    return_code: Some(0),
                    stdout: "ok".into(),
                    stderr: String::new(),
                    error: None,
                    metadata: None,
                    next_working_directory: None,
                    duration_ms: 1,
                }
            })
        }
    }

    struct FixedDenialPermission {
        calls: AtomicUsize,
        reason: PermissionDenialReason,
    }

    impl FixedDenialPermission {
        fn new(reason: PermissionDenialReason) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                reason,
            }
        }
    }

    #[async_trait::async_trait]
    impl PermissionGateway for FixedDenialPermission {
        async fn authorize(
            &self,
            _tool_call: &ToolCall,
            _args: &serde_json::Value,
            _bash_command: Option<&str>,
        ) -> PermissionOutcome {
            self.calls.fetch_add(1, Ordering::SeqCst);
            PermissionOutcome::Deny(PermissionDenial {
                content: format!("permission outcome: {}", self.reason.terminal_reason()),
                reason: self.reason,
                duration_ms: 60_000,
            })
        }
    }

    #[derive(Default)]
    struct CountingTools {
        executed: Mutex<Vec<String>>,
        fail_next_verification: AtomicBool,
    }

    impl CountingTools {
        fn executed(&self) -> Vec<String> {
            self.executed.lock().expect("executed").clone()
        }

        fn failing_first_verification() -> Self {
            Self {
                executed: Mutex::new(Vec::new()),
                fail_next_verification: AtomicBool::new(true),
            }
        }
    }

    #[async_trait::async_trait]
    impl ToolBackend for CountingTools {
        fn classify(&self, call: &ToolCall, args: &serde_json::Value) -> (String, ToolKind) {
            // Match desktop's native classification even for a plan annotation.
            if call.function.name == "update_plan" {
                return ("update_plan".into(), ToolKind::Mutation);
            }
            crate::policy::completion_command_and_kind(&call.function.name, args)
        }

        async fn list_schemas(&self) -> Vec<ToolDefinition> {
            vec![tool_definition()]
        }

        async fn execute(
            &self,
            call: &ToolCall,
            args: &serde_json::Value,
            _ctx: &ToolCtx,
        ) -> Result<ToolInvocationResult, ToolError> {
            let (command, kind) = self.classify(call, args);
            self.executed
                .lock()
                .expect("executed")
                .push(command.clone());
            let verification = matches!(kind, ToolKind::Verification);
            let failed = verification && self.fail_next_verification.swap(false, Ordering::SeqCst);
            Ok(ToolInvocationResult {
                content: if failed {
                    "test result: FAILED. 1 failed".into()
                } else if verification {
                    "test result: ok. 1 passed; 0 failed".into()
                } else {
                    "updated src/lib.rs".into()
                },
                is_error: failed,
                status: if failed {
                    crate::tool::ToolExecutionStatus::Error
                } else {
                    crate::tool::ToolExecutionStatus::Done
                },
                command,
                kind,
                return_code: Some(if failed { 1 } else { 0 }),
                stdout: if failed {
                    String::new()
                } else if verification {
                    "test result: ok".into()
                } else {
                    String::new()
                },
                stderr: if failed {
                    "test result: FAILED".into()
                } else {
                    String::new()
                },
                error: failed.then(|| "test result: FAILED".into()),
                metadata: (call.function.name == "update_plan")
                    .then(|| serde_json::json!({"plan_change": "explanation_only"})),
                next_working_directory: None,
                duration_ms: 1,
            })
        }
    }

    /// 每次调用都返回不同内容的工具后端：用来表达「每一步都产生新证据」的正常长任务。
    struct PerCallTools;

    #[async_trait::async_trait]
    impl ToolBackend for PerCallTools {
        async fn list_schemas(&self) -> Vec<ToolDefinition> {
            vec![tool_definition()]
        }

        async fn execute(
            &self,
            call: &ToolCall,
            args: &serde_json::Value,
            _ctx: &ToolCtx,
        ) -> Result<ToolInvocationResult, ToolError> {
            let body = args
                .get("path")
                .and_then(serde_json::Value::as_str)
                .map(|path| format!("contents of {path}"))
                .unwrap_or_else(|| format!("result for {}", call.function.name));
            let (command, kind) = CountingTools::default().classify(call, args);
            Ok(ToolInvocationResult {
                content: body,
                is_error: false,
                status: crate::tool::ToolExecutionStatus::Done,
                command,
                kind,
                return_code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
                error: None,
                metadata: None,
                next_working_directory: None,
                duration_ms: 1,
            })
        }
    }

    #[derive(Default)]
    struct CountingFactChecker {
        calls: std::sync::atomic::AtomicUsize,
    }

    impl crate::services::FactChecker for CountingFactChecker {
        fn fact_check(&self, _reply: &str, _instruction: &str) -> Option<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Some("run another probe".into())
        }
    }

    struct FixedContext;

    #[async_trait::async_trait]
    impl crate::services::ContextPolicy for FixedContext {
        async fn context_window(&self, _estimated_tokens: u32) -> (u32, u32) {
            (100_000, 100_000)
        }

        async fn supports_vision(&self) -> bool {
            true
        }

        async fn round_reasoning_effort(&self) -> String {
            String::new()
        }
    }

    struct TextOnlyContext;

    #[async_trait::async_trait]
    impl crate::services::ContextPolicy for TextOnlyContext {
        async fn context_window(&self, _estimated_tokens: u32) -> (u32, u32) {
            (100_000, 100_000)
        }

        async fn supports_vision(&self) -> bool {
            false
        }

        async fn round_reasoning_effort(&self) -> String {
            String::new()
        }
    }

    /// Leaves the ordinary preflight untouched, then removes one old generated
    /// message when the overflow arm asks for the stricter emergency budget.
    /// The newest user input is intentionally preserved verbatim.
    struct EmergencyShrinkingCompressor;

    impl ContextCompactor for EmergencyShrinkingCompressor {
        fn compact(
            &self,
            mut messages: Vec<ChatMessage>,
            _system_prompt: &str,
            context_limit: u32,
            _tool_definitions: &[ToolDefinition],
        ) -> CompactionOutcome {
            if context_limit >= 100_000 {
                return CompactionOutcome {
                    messages,
                    ..Default::default()
                };
            }
            let before = crate::context::estimate_prompt_tokens(&messages, "test system");
            if let Some(index) = messages
                .iter()
                .position(|message| message.role == "assistant")
            {
                messages.remove(index);
            }
            let after = crate::context::estimate_prompt_tokens(&messages, "test system");
            CompactionOutcome {
                messages,
                compacted: after < before,
                elided_count: usize::from(after < before),
                tokens_freed: before.saturating_sub(after),
            }
        }
    }

    /// Adversarial seam implementation: claiming `compacted=true` must never
    /// be trusted unless the exact provider prompt estimate is smaller.
    struct LyingNoShrinkCompressor;

    impl ContextCompactor for LyingNoShrinkCompressor {
        fn compact(
            &self,
            messages: Vec<ChatMessage>,
            _system_prompt: &str,
            _context_limit: u32,
            _tool_definitions: &[ToolDefinition],
        ) -> CompactionOutcome {
            CompactionOutcome {
                messages,
                compacted: true,
                elided_count: 1,
                tokens_freed: 999,
            }
        }
    }

    struct CountingCompactor {
        calls: Arc<AtomicUsize>,
    }

    impl ContextCompactor for CountingCompactor {
        fn compact(
            &self,
            messages: Vec<ChatMessage>,
            _system_prompt: &str,
            _context_limit: u32,
            _tool_definitions: &[ToolDefinition],
        ) -> CompactionOutcome {
            self.calls.fetch_add(1, Ordering::SeqCst);
            CompactionOutcome {
                messages,
                ..Default::default()
            }
        }
    }

    struct ScriptedContextCompactionGate {
        decisions: Mutex<VecDeque<Result<(), String>>>,
        calls: AtomicUsize,
    }

    impl ScriptedContextCompactionGate {
        fn new(decisions: Vec<Result<(), String>>) -> Self {
            Self {
                decisions: Mutex::new(decisions.into()),
                calls: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait::async_trait]
    impl ContextCompactionGate for ScriptedContextCompactionGate {
        async fn authorize_compaction(&self) -> Result<(), String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.decisions
                .lock()
                .expect("compaction gate decisions")
                .pop_front()
                .unwrap_or_else(|| Err("unexpected compaction authorization".into()))
        }
    }

    fn usage(prompt_tokens: u32, completion_tokens: u32) -> Usage {
        serde_json::from_value(serde_json::json!({
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion_tokens,
            "total_tokens": prompt_tokens + completion_tokens
        }))
        .expect("usage")
    }

    fn call(id: &str, name: &str, arguments: serde_json::Value) -> ToolCall {
        ToolCall {
            id: id.into(),
            r#type: "function".into(),
            function: FunctionCall {
                name: name.into(),
                arguments: arguments.to_string(),
            },
        }
    }

    fn response(text: &str, tool_calls: Vec<ToolCall>, round: u32) -> ModelResponse {
        ModelResponse {
            text: text.into(),
            tool_calls,
            usage: Some(usage(round + 1, round + 2)),
            reasoning: None,
            effective_route: None,
            route_change: None,
        }
    }

    fn tool_definition() -> ToolDefinition {
        ToolDefinition {
            r#type: "function".into(),
            function: FunctionDefinition {
                name: "scripted".into(),
                description: "test".into(),
                parameters: serde_json::json!({"type": "object"}),
            },
        }
    }

    fn inputs() -> LoopInputs {
        LoopInputs {
            messages: vec![ChatMessage {
                role: "user".into(),
                content: MessageContent::Text("修复代码并运行测试验证".into()),
                tool_calls: None,
                tool_call_id: None,
                name: None,
                reasoning_content: None,
            }],
            system_prompt: "test system".into(),
            tool_defs: vec![tool_definition()],
            completion_instruction: "修复代码并运行测试验证".into(),
            fact_check_instruction: String::new(),
            audit_session_id: "audit".into(),
            root_turn_id: Some("root".into()),
            mutation_permit: None,
            knowledge_library_ids: None,
            cancel: None,
        }
    }

    fn config() -> RunConfig {
        RunConfig {
            finalization: FinalizationPolicy::ReleaseWithWarning,
            turn_capability: TurnCapability::Implement,
            gate_benchmark: false,
            progress_window: 8,
            recovery_limit: 0,
            max_iterations: 2,
            wall_budget_applies: false,
            context_compression: true,
            overload_backoff: false,
            overload_retry_delays: [
                std::time::Duration::from_secs(20),
                std::time::Duration::from_secs(40),
            ],
            inspection_budget: false,
            replay_rejected_draft: false,
            tool_heartbeat_interval: None,
            long_tool_wait_threshold: std::time::Duration::from_secs(60),
            tool_amplification_threshold: None,
            session_id: "session".into(),
            endpoint_name: "test".into(),
            model_id: "model".into(),
            base_url: "http://example.invalid".into(),
            usage_run_id: "run".into(),
            surface: "interactive".into(),
            task_id: None,
            anonymous: false,
            is_chatgpt: false,
            cwd: std::path::PathBuf::from("/tmp"),
        }
    }

    struct PendingDeliveryTools {
        pending: AtomicBool,
        opened: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl ToolBackend for PendingDeliveryTools {
        async fn thin_mode(&self, _: &str) -> bool { true }
        async fn pending_delivery(&self, _: &str, _: &std::path::Path) -> Result<bool, ToolError> {
            Ok(self.pending.load(Ordering::SeqCst))
        }
        async fn list_schemas(&self) -> Vec<ToolDefinition> { vec![tool_definition()] }
        async fn execute(&self, call: &ToolCall, args: &serde_json::Value, ctx: &ToolCtx) -> Result<ToolInvocationResult, ToolError> {
            assert_eq!(call.function.name, "deliver_changes");
            self.opened.fetch_add(1, Ordering::SeqCst);
            self.pending.store(false, Ordering::SeqCst);
            ScriptedTools.execute(call, args, ctx).await
        }
    }

    async fn after_failed_test(steps: Vec<ModelResponse>) -> Vec<String> {
        let transport = Arc::new(ScriptedTransport::new(steps));
        let tools = Arc::new(CountingTools::failing_first_verification());
        let mut svc = services(transport, Arc::new(RecordingPersistence::default()), Arc::new(CollectingEventSink::new()));
        svc.tools = tools.clone();
        let mut cfg = config();
        cfg.max_iterations = 6;
        run_agent_loop(inputs(), cfg, svc).await.unwrap();
        tools.executed()
    }

    #[tokio::test]
    async fn sidecar_log_read_needs_a_live_matching_process_result() {
        use crate::tool::ToolExecutionStatus;
        use serde_json::json;

        const CHECK: &str = "cargo test migration > migration.log 2>&1";
        const READ: &str = "tail -n 80 migration.log";
        struct Bridge(CountingTools, &'static str);
        #[async_trait::async_trait]
        impl ToolBackend for Bridge {
            fn classify(&self, tc: &ToolCall, args: &serde_json::Value) -> (String, ToolKind) {
                if tc.function.name != "run_shell" {
                    return self.0.classify(tc, args);
                }
                let cmd = args["command"].as_str().unwrap();
                (cmd.to_owned(), codefactory_agent_core::classify_command(cmd, 30_000))
            }
            async fn list_schemas(&self) -> Vec<ToolDefinition> {
                self.0.list_schemas().await
            }
            async fn execute(
                &self,
                tc: &ToolCall,
                args: &serde_json::Value,
                ctx: &ToolCtx,
            ) -> Result<ToolInvocationResult, ToolError> {
                let mut output = self.0.execute(tc, args, ctx).await?;
                (output.command, output.kind) = self.classify(tc, args);
                if output.command == CHECK {
                    output.status = ToolExecutionStatus::Error;
                    output.is_error = true;
                    output.return_code = (self.1 != "missing").then_some(101);
                    output.error = (self.1 == "error").then(|| "tool failed".to_string());
                    output.next_working_directory = match self.1 {
                        "same" => Some(ctx.working_directory.to_string_lossy().into_owned()),
                        "moved" => Some("/elsewhere".into()),
                        "native_moved" => Some(ctx.working_directory.join("elsewhere").to_string_lossy().into_owned()),
                        "relative" => Some("elsewhere".into()),
                        _ => None,
                    };
                    if self.1 == "other" {
                        output.command = "cargo test other > migration.log 2>&1".into();
                    }
                    assert!(output.metadata.is_none());
                }
                Ok(output)
            }
        }
        for case in ["live", "same", "desktop", "error", "missing", "other", "moved", "native_moved", "relative"] {
            let tools = Arc::new(Bridge(CountingTools::default(), case));
            let shell = |id, cmd| call(id, "run_shell", json!({"command":cmd}));
            let transport = Arc::new(ScriptedTransport::new(vec![
                response("", vec![call("edit", "edit_file", json!({"path":"src/input.rs"}))], 0),
                response("", vec![shell("test", CHECK)], 1),
                response("", vec![
                    shell("unrelated", "tail -n 80 other.log"),
                    shell("diagnose", READ),
                    shell("repeat", "tail -n 79 migration.log"),
                    shell("rebuild", "cargo build"),
                ], 2),
                response("done", vec![], 3),
            ]));
            let mut svc = services(
                transport,
                Arc::new(RecordingPersistence::default()),
                Arc::new(CollectingEventSink::new()),
            );
            svc.tools = tools.clone();
            let mut input = inputs();
            input.completion_instruction = "source compatibility".into();
            let mut cfg = config();
            if case == "native_moved" {
                cfg.cwd = std::env::temp_dir();
                assert!(cfg.cwd.is_absolute());
            }
            cfg.max_iterations = 6;
            if case != "desktop" {
                cfg.finalization = FinalizationPolicy::Benchmark;
                cfg.gate_benchmark = true;
            }
            let result = run_agent_loop(input, cfg, svc).await.unwrap();
            let mut expected = vec!["edit_file src/input.rs", CHECK];
            if matches!(case, "live" | "same") {
                expected.push(READ);
            }
            assert_eq!(tools.0.executed(), expected, "{case}");
            assert!(!result.completion_evidence.completed);
            assert!(result.completion_evidence.last_successful_verification_sequence.is_none());
        }
    }

    #[tokio::test]
    async fn source_compatibility_diagnoses_redirected_exit_in_live_loop() {
        run_redirected_test_log_fixture(None).await;
    }

    #[tokio::test]
    async fn verified_plan_notes_preserve_exactly_one_failed_test_log_read() {
        run_redirected_test_log_fixture(Some("annotate")).await;
    }

    #[tokio::test]
    async fn native_plan_progress_preserves_exactly_one_failed_test_log_read() {
        run_redirected_test_log_fixture(Some("progress")).await;
    }

    async fn run_redirected_test_log_fixture(plan_call: Option<&str>) {
        use crate::tool::ToolExecutionStatus;
        use serde_json::json;

        // A workspace redirect is classified as a mutation before dispatch.
        // Keep the native classifier and the loop's real admission order.
        const CARGO: &str = "cargo test migration > migration.log 2>&1";
        const MAKE: &str = "make test > migration.log 2>&1";
        let check = if plan_call == Some("progress") {
            MAKE
        } else {
            CARGO
        };
        struct Migration(CountingTools);
        #[async_trait::async_trait]
        impl ToolBackend for Migration {
            // Match the desktop's pre-dispatch classification for update_plan.
            fn classify(&self, tc: &ToolCall, args: &serde_json::Value) -> (String, ToolKind) {
                self.0.classify(tc, args)
            }

            async fn list_schemas(&self) -> Vec<ToolDefinition> {
                self.0.list_schemas().await
            }

            async fn execute(
                &self,
                tc: &ToolCall,
                args: &serde_json::Value,
                ctx: &ToolCtx,
            ) -> Result<ToolInvocationResult, ToolError> {
                let mut result = self.0.execute(tc, args, ctx).await?;
                if matches!(result.command.as_str(), CARGO | MAKE) {
                    assert_eq!(result.kind, ToolKind::Mutation);
                    result.status = ToolExecutionStatus::Error;
                    result.is_error = true;
                    let code = if result.command == MAKE { 2 } else { 101 };
                    result.return_code = Some(code);
                    result.metadata = Some(json!({"native_process_exit":{"code":code}}));
                }
                if tc.function.name == "read_file" {
                    // Command text alone omits the limit; the 201-line call must not pass.
                    assert_eq!(tc.id, "diagnose");
                    assert_eq!(args["limit"], 80);
                }
                if matches!(tc.id.as_str(), "progress" | "next-progress") {
                    result.metadata = Some(json!({"plan_change": "progress"}));
                }
                if tc.id == "saved-again" {
                    result.metadata = Some(json!({"plan_change": "unchanged"}));
                }
                Ok(result)
            }
        }

        let tools = Arc::new(Migration(CountingTools::default()));
        let note = |id: &str| call(id, "update_plan", json!({
            "steps":[
                {"id":"a","title":"a","kind":"implementation","status":"completed"},
                {"id":"b","title":"b","kind":"implementation","status":"in_progress"}
            ],
            "explanation":"checking"
        }));
        let mut rounds = vec![
            response(
                "",
                vec![call("edit", "edit_file", json!({"path":"src/input.rs"}))],
                0,
            ),
            response("", vec![call("test", "bash", json!({"command":check}))], 1),
        ];
        let mut reads = vec![
            call("unbounded", "read_file", json!({"path":"migration.log"})),
            call("wrong", "read_file", json!({"path":"other.log","limit":80})),
            call("too-many", "read_file", json!({"path":"migration.log","limit":201})),
            call("diagnose", "read_file", json!({"path":"migration.log","limit":80})),
        ];
        let blocked = vec![
            call("repeat", "bash", json!({"command":"tail -n 80 migration.log"})),
            call("build", "bash", json!({"command":"cargo build"})),
        ];
        if let Some(id) = plan_call {
            let after = if id == "progress" { "next-progress" } else { "saved-again" };
            rounds.extend([
                response("", vec![note(id)], 2),
                response("", reads, 3),
                response("", vec![note(after)], 4),
                response("", blocked, 5),
                response("done", vec![], 6),
            ]);
        } else {
            reads.extend(blocked);
            rounds.extend([response("", reads, 2), response("done", vec![], 3)]);
        }
        let transport = Arc::new(ScriptedTransport::new(rounds));
        let mut svc = services(
            transport,
            Arc::new(RecordingPersistence::default()),
            Arc::new(CollectingEventSink::new()),
        );
        svc.tools = tools.clone();
        let mut input = inputs();
        input.completion_instruction = "source compatibility".into();
        let mut cfg = config();
        cfg.max_iterations = if plan_call.is_some() { 10 } else { 6 };
        let result = run_agent_loop(input, cfg, svc).await.unwrap();
        if plan_call.is_some() {
            assert_eq!(
                tools.0.executed(),
                ["edit_file src/input.rs", check, "update_plan", "read_file migration.log", "update_plan"]
            );
            let evidence = &result.completion_evidence;
            assert_eq!(evidence.outcome_count, 5);
            assert_eq!(evidence.last_failure_diagnostic_sequence, Some(4));
            assert!(evidence.failed_test_log.is_none());
            assert!(evidence.delivery_artifact.is_none());
        } else {
            assert_eq!(
                tools.0.executed(),
                ["edit_file src/input.rs", check, "read_file migration.log"]
            );
        }
        assert!(!result.completion_evidence.completed);
        assert!(result
            .completion_evidence
            .last_successful_verification_sequence
            .is_none());
        assert!(result
            .completion_evidence
            .blockers
            .iter()
            .any(|b| b.contains("source compatibility")));
    }

    #[tokio::test]
    async fn dot030_2r_failed_check_survives_new_loop_until_matching_rerun() {
        let journal = Arc::new(RecordingPersistence::default());
        let check = "pnpm cargo:shared test -p crate_a focused";
        let other = "cargo test -p crate_b unrelated";
        let bash = |id, command| call(id, "bash", serde_json::json!({"command":command}));
        let pr = |id| call(id, "deliver_changes", serde_json::json!({"ceiling":"pr_only"}));
        for (calls, expected) in [
            (vec![bash("failed", check)], vec![check]),
            (vec![bash("unrelated", other), pr("early")], vec![other]),
            (vec![bash("masked", "pnpm cargo:shared test -p crate_a focused || true"), pr("masked-pass")],
                vec!["pnpm cargo:shared test -p crate_a focused || true"]),
            (vec![pr("still-blocked"), bash("retry", check)], vec![check]),
            (vec![pr("ready")], vec!["deliver_changes"]),
        ] {
            let transport = Arc::new(ScriptedTransport::new(vec![
                response("", calls, 0), response("done", vec![], 1),
            ]));
            let tools = Arc::new(if journal.tool_call_count.load(Ordering::SeqCst) == 0 {
                CountingTools::failing_first_verification()
            } else {
                CountingTools::default()
            });
            let mut svc = services(transport, journal.clone(), Arc::new(CollectingEventSink::new()));
            svc.tools = tools.clone();
            run_agent_loop(inputs(), config(), svc).await.unwrap();
            assert_eq!(tools.executed(), expected);
        }
    }

    #[tokio::test]
    async fn dot030_2_red_verification_blocks_delivery_until_matching_rerun() {
        let check = "cargo test -p codefactory-agent-loop dot044_";
        let unrelated = "cargo test -p codefactory-agent-core unrelated";
        let bash = |id, command| call(id, "bash", serde_json::json!({"command":command}));
        let deliver = |id, ceiling| call(id, "deliver_changes", serde_json::json!({
            "ceiling":ceiling, "tests_passed":true, "allow_failed_tests":true
        }));
        let steps = vec![
            response("", vec![bash("red", check), deliver("unsafe", "pr_only")], 0),
            response("", vec![bash("other", unrelated), deliver("unsafe-again", "through_merge")], 1),
            response("", vec![bash("green", check), deliver("ready", "pr_only")], 2),
            response("done", vec![], 3),
        ];
        assert_eq!(after_failed_test(steps).await, [check, unrelated, check, "deliver_changes"]);
    }

    #[tokio::test]
    async fn dot030_2_shared_cargo_failure_allows_inspection_but_not_remote_writes() {
        let check = "pnpm cargo:shared test --manifest-path src-tauri/Cargo.toml --lib dot044_";
        let rerun = "pnpm cargo:shared -- test --manifest-path src-tauri/Cargo.toml --lib dot044_";
        let bash = |id, command| call(id, "bash", serde_json::json!({"command":command}));
        let deliver = |id| call(id, "deliver_changes", serde_json::json!({"ceiling":"pr_only"}));
        let steps = vec![
            response("", vec![bash("red", check), deliver("unsafe")], 0),
            response("", vec![bash("read", "gh pr view 10"), bash("write", "git push origin HEAD")], 1),
            response("", vec![bash("green", rerun), deliver("ready")], 2),
            response("done", vec![], 3),
        ];
        assert_eq!(after_failed_test(steps).await, [check, "gh pr view 10", rerun, "deliver_changes"]);
    }

    #[tokio::test]
    async fn m160_final_answer_continues_delivery_without_user_message() {
        let transport = Arc::new(ScriptedTransport::new(vec![
            response("Implementation verified", vec![], 0),
            response("Deliver now", vec![call("pr", "deliver_changes", serde_json::json!({}))], 1),
            response("PR opened", vec![], 2),
        ]));
        let tools = Arc::new(PendingDeliveryTools { pending: AtomicBool::new(true), opened: AtomicUsize::new(0) });
        let persistence = Arc::new(RecordingPersistence::default());
        let mut svc = services(transport.clone(), persistence.clone(), Arc::new(CollectingEventSink::new()));
        svc.tools = tools.clone();
        let mut cfg = config();
        cfg.max_iterations = 5;
        let outcome = run_agent_loop(inputs(), cfg, svc).await.unwrap();
        assert_eq!(outcome.stop_reason, StopReason::Finished);
        assert_eq!(tools.opened.load(Ordering::SeqCst), 1);
        assert_eq!(transport.requests().len(), 3);
        assert!(persistence.notices.lock().unwrap().is_empty(), "internal instruction must not become a conversation notice");
    }

    #[tokio::test]
    async fn m160_delivery_retries_are_bounded() {
        let transport = Arc::new(ScriptedTransport::new(vec![
            response("done", vec![], 0), response("done", vec![], 1), response("done", vec![], 2),
        ]));
        let mut svc = services(transport.clone(), Arc::new(RecordingPersistence::default()), Arc::new(CollectingEventSink::new()));
        svc.tools = Arc::new(PendingDeliveryTools { pending: AtomicBool::new(true), opened: AtomicUsize::new(0) });
        let mut cfg = config();
        cfg.max_iterations = 5;
        let outcome = run_agent_loop(inputs(), cfg, svc).await.unwrap();
        assert_eq!(outcome.stop_reason, StopReason::Blocked);
        assert_eq!(transport.requests().len(), 3);
    }

    #[tokio::test]
    async fn m160_no_pending_delivery_finishes_normally() {
        let transport = Arc::new(ScriptedTransport::new(vec![response("read-only result", vec![], 0)]));
        let mut svc = services(transport.clone(), Arc::new(RecordingPersistence::default()), Arc::new(CollectingEventSink::new()));
        svc.tools = Arc::new(PendingDeliveryTools { pending: AtomicBool::new(false), opened: AtomicUsize::new(0) });
        let outcome = run_agent_loop(inputs(), config(), svc).await.unwrap();
        assert_eq!(outcome.stop_reason, StopReason::Finished);
        assert_eq!(transport.requests().len(), 1);
    }

    fn m272_quota_switch() -> crate::transport::RouteChange {
        crate::transport::RouteChange {
            from_endpoint: "deepseek".into(),
            from_model: "deepseek-v4".into(),
            to_endpoint: "chatgpt".into(),
            to_model: "gpt-6.1-sol".into(),
            reason: "DeepSeek 今日预算已用完".into(),
            notice: "已切到 gpt-6.1-sol：DeepSeek 今日预算已用完".into(),
        }
    }

    #[tokio::test]
    async fn m272_same_route_change_is_announced_once() {
        let persistence = Arc::new(RecordingPersistence::default());
        let events = Arc::new(CollectingEventSink::new());
        let change = m272_quota_switch();
        // Every round re-derives the same switch while the original route stays
        // unusable; the conversation must still show one notice, not one per call.
        for _ in 0..4 {
            persist_route_change(persistence.as_ref(), events.as_ref(), Some(&change))
                .await
                .unwrap();
        }
        let notices = persistence.notices.lock().unwrap().clone();
        assert_eq!(notices.len(), 1, "同一次切换只提示一次: {notices:?}");
        assert_eq!(events.events().len(), 1, "界面也只收到一条提示");
    }

    #[tokio::test]
    async fn m272_new_reason_or_reverse_switch_is_announced_again() {
        let persistence = Arc::new(RecordingPersistence::default());
        let events = Arc::new(CollectingEventSink::new());
        let forward = m272_quota_switch();
        persist_route_change(persistence.as_ref(), events.as_ref(), Some(&forward))
            .await
            .unwrap();
        // Same direction, different reason: the cap reset is new information.
        let mut changed_reason = forward.clone();
        changed_reason.reason = "DeepSeek 今日预算已用完，已达硬上限".into();
        changed_reason.notice = "已切到 gpt-6.1-sol：DeepSeek 今日预算已用完，已达硬上限".into();
        persist_route_change(persistence.as_ref(), events.as_ref(), Some(&changed_reason))
            .await
            .unwrap();
        // Switching back is a different from→to pair.
        let reverse = crate::transport::RouteChange {
            from_endpoint: forward.to_endpoint.clone(),
            from_model: forward.to_model.clone(),
            to_endpoint: forward.from_endpoint.clone(),
            to_model: forward.from_model.clone(),
            reason: "DeepSeek 额度已恢复".into(),
            notice: "已切回 deepseek-v4：DeepSeek 额度已恢复".into(),
        };
        persist_route_change(persistence.as_ref(), events.as_ref(), Some(&reverse))
            .await
            .unwrap();
        assert_eq!(persistence.notices.lock().unwrap().len(), 3);
        assert_eq!(events.events().len(), 3);
    }

    fn services(
        transport: Arc<dyn ModelTransport>,
        persistence: Arc<dyn Persistence>,
        events: Arc<dyn EventSink>,
    ) -> LoopServices {
        LoopServices {
            transport,
            tools: Arc::new(ScriptedTools),
            persistence,
            events,
            budget: Arc::new(NullBudget),
            compactor: Arc::new(crate::services::DefaultCompressor),
            context_compaction_gate: Arc::new(crate::services::AllowAllContextCompaction),
            permission: Arc::new(AllowAllPermissions),
            hooks: Arc::new(NoOpHooks),
            context_policy: Arc::new(FixedContext),
            fact_checker: Arc::new(NoOpFactChecker),
            steer: Arc::new(crate::services::NoSteering),
        }
    }

    #[tokio::test]
    async fn stale_context_authorization_fences_before_normal_compaction_or_provider() {
        let transport = Arc::new(ScriptedTransport::new(vec![response(
            "unsafe provider response",
            vec![],
            0,
        )]));
        let persistence = Arc::new(RecordingPersistence::default());
        let events = Arc::new(CollectingEventSink::new());
        let compactor_calls = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(ScriptedContextCompactionGate::new(vec![Err(
            "objective revision or claim changed".into(),
        )]));
        let mut svc = services(transport.clone(), persistence.clone(), events.clone());
        svc.compactor = Arc::new(CountingCompactor {
            calls: compactor_calls.clone(),
        });
        svc.context_compaction_gate = gate.clone();

        let error = run_agent_loop(inputs(), config(), svc)
            .await
            .expect_err("stale authorization must stop the old runner");

        assert!(error.to_string().contains("CONTEXT_RECOVERY_FENCED"));
        assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
        assert_eq!(compactor_calls.load(Ordering::SeqCst), 0);
        assert!(transport.requests().is_empty());
        assert!(persistence
            .recovery_attempts
            .lock()
            .expect("recovery attempts")
            .is_empty());
        assert!(persistence.notices.lock().expect("notices").is_empty());
        assert!(!events
            .events()
            .iter()
            .any(|event| matches!(event, StreamEvent::ContextCompressed { .. })));
    }

    #[tokio::test]
    async fn claim_takeover_fences_before_emergency_compaction_or_retry_side_effects() {
        let transport = Arc::new(ScriptedTransport::from_results(vec![
            Err(TransportError::Fatal("context window exceeded".into())),
            Ok(response("unsafe retry", vec![], 0)),
        ]));
        let persistence = Arc::new(RecordingPersistence::default());
        let events = Arc::new(CollectingEventSink::new());
        let compactor_calls = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(ScriptedContextCompactionGate::new(vec![
            Ok(()),
            Err("claim epoch changed".into()),
        ]));
        let mut svc = services(transport.clone(), persistence.clone(), events.clone());
        svc.compactor = Arc::new(CountingCompactor {
            calls: compactor_calls.clone(),
        });
        svc.context_compaction_gate = gate.clone();

        let error = run_agent_loop(inputs(), config(), svc)
            .await
            .expect_err("replacement owner must fence emergency compaction");

        assert!(error.to_string().contains("CONTEXT_RECOVERY_FENCED"));
        assert_eq!(gate.calls.load(Ordering::SeqCst), 2);
        assert_eq!(compactor_calls.load(Ordering::SeqCst), 1);
        assert_eq!(transport.requests().len(), 1);
        assert!(persistence
            .recovery_attempts
            .lock()
            .expect("recovery attempts")
            .is_empty());
        assert!(persistence.notices.lock().expect("notices").is_empty());
        assert!(!events
            .events()
            .iter()
            .any(|event| matches!(event, StreamEvent::ContextCompressed { .. })));
    }

    #[tokio::test]
    async fn second_context_overflow_becomes_durable_context_owned_wait_without_third_request() {
        let transport = Arc::new(ScriptedTransport::from_results(vec![
            Err(TransportError::Fatal(
                "maximum context length exceeded on first request".into(),
            )),
            Err(TransportError::Fatal(
                "maximum context length exceeded after emergency compression".into(),
            )),
            Ok(response("unsafe third request", vec![], 0)),
        ]));
        let persistence = Arc::new(RecordingPersistence::default());
        let events = Arc::new(CollectingEventSink::new());
        let mut overflow_inputs = inputs();
        overflow_inputs.messages = vec![
            ChatMessage {
                role: "user".into(),
                content: MessageContent::Text("older request".into()),
                tool_calls: None,
                tool_call_id: None,
                name: None,
                reasoning_content: None,
            },
            ChatMessage {
                role: "assistant".into(),
                content: MessageContent::Text("generated history ".repeat(20_000)),
                tool_calls: None,
                tool_call_id: None,
                name: None,
                reasoning_content: None,
            },
            ChatMessage {
                role: "user".into(),
                content: MessageContent::Text("current request must stay verbatim".into()),
                tool_calls: None,
                tool_call_id: None,
                name: None,
                reasoning_content: None,
            },
        ];
        let mut svc = services(transport.clone(), persistence.clone(), events.clone());
        svc.compactor = Arc::new(EmergencyShrinkingCompressor);

        let outcome = run_agent_loop(overflow_inputs, config(), svc)
            .await
            .expect("context exhaustion must transfer to durable system recovery");

        assert_eq!(outcome.stop_reason, StopReason::PlatformIncident);
        let requests = transport.requests();
        assert_eq!(
            requests.len(),
            2,
            "a second overflow is the hard retry bound"
        );
        let first = crate::context::estimate_prompt_tokens(&requests[0], "test system");
        let second = crate::context::estimate_prompt_tokens(&requests[1], "test system");
        assert!(
            second < first,
            "every emergency level must shrink the exact prompt"
        );
        assert!(requests[1].iter().any(|message| {
            matches!(&message.content, MessageContent::Text(text) if text == "current request must stay verbatim")
        }));
        let attempts = persistence
            .recovery_attempts
            .lock()
            .expect("recovery attempts");
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].domain, "context");
        assert_eq!(attempts[0].terminal_decision, "continue");
        assert_eq!(attempts[1].domain, "context");
        assert_eq!(attempts[1].terminal_decision, "waiting_system");
        assert!(persistence
            .activities
            .lock()
            .expect("activities")
            .iter()
            .any(|activity| activity.status == "waiting"
                && activity.terminal_reason.as_deref()
                    == Some("context_overflow_after_compaction")));
        assert!(!persistence
            .notices
            .lock()
            .expect("notices")
            .iter()
            .any(|(_, notice)| notice.contains("请继续")
                || notice.contains("请重试")
                || notice.contains("回复")));
    }

    #[tokio::test]
    async fn emergency_compaction_that_does_not_shrink_never_retries_provider() {
        let transport = Arc::new(ScriptedTransport::from_results(vec![
            Err(TransportError::Fatal("context window exceeded".into())),
            Ok(response("unsafe retry", vec![], 0)),
        ]));
        let persistence = Arc::new(RecordingPersistence::default());
        let events = Arc::new(CollectingEventSink::new());
        let mut svc = services(transport.clone(), persistence.clone(), events);
        svc.compactor = Arc::new(LyingNoShrinkCompressor);

        let outcome = run_agent_loop(inputs(), config(), svc)
            .await
            .expect("non-shrinking compaction must fail closed into Context recovery");

        assert_eq!(outcome.stop_reason, StopReason::PlatformIncident);
        assert_eq!(
            transport.requests().len(),
            1,
            "unchanged payload must not be resent"
        );
        assert!(persistence
            .activities
            .lock()
            .expect("activities")
            .iter()
            .any(|activity| activity.status == "waiting"
                && activity.terminal_reason.as_deref() == Some("context_compaction_exhausted")));
        let attempts = persistence
            .recovery_attempts
            .lock()
            .expect("recovery attempts");
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].failure_code, "CONTEXT_COMPACTION_EXHAUSTED");
    }

    #[tokio::test]
    async fn context_recovery_remembers_output_from_an_earlier_tool_round() {
        let transport = Arc::new(ScriptedTransport::from_results(vec![
            Ok(response(
                "visible progress before a read-only check",
                vec![call(
                    "verify-before-overflow",
                    "bash",
                    serde_json::json!({"command":"cargo test --lib"}),
                )],
                0,
            )),
            Err(TransportError::Fatal(
                "maximum context length exceeded".into(),
            )),
            Err(TransportError::Fatal(
                "maximum context length exceeded after compaction".into(),
            )),
        ]));
        let persistence = Arc::new(RecordingPersistence::default());
        let events = Arc::new(CollectingEventSink::new());
        let mut svc = services(transport, persistence.clone(), events);
        svc.compactor = Arc::new(EmergencyShrinkingCompressor);

        let outcome = run_agent_loop(inputs(), config(), svc)
            .await
            .expect("context failure remains system owned");

        assert_eq!(outcome.stop_reason, StopReason::PlatformIncident);
        let attempts = persistence
            .recovery_attempts
            .lock()
            .expect("recovery attempts");
        let terminal = attempts.last().expect("terminal context attempt");
        assert_eq!(terminal.domain, "context");
        assert!(
            terminal.output_started,
            "visible output from any earlier round must fence blind replay"
        );
        assert!(
            !terminal.side_effect_started,
            "a successful verification is observation, not a mutation"
        );
    }

    #[tokio::test]
    async fn long_tool_emits_sanitized_coalesced_activity_until_its_terminal_result() {
        // The tool returns only once the loop has published this many
        // heartbeats, so the cadence asserted below is observed rather than
        // raced against a sleep. Three also puts the final heartbeat past
        // `long_tool_wait_threshold` by construction: heartbeat k cannot fire
        // before k * `tool_heartbeat_interval` has elapsed.
        const HEARTBEATS_BEFORE_RESULT: usize = 3;
        let transport = Arc::new(ScriptedTransport::new(vec![
            response(
                "执行长验证",
                vec![call(
                    "slow-1",
                    "bash",
                    serde_json::json!({"command": "SECRET_COMMAND --token hidden"}),
                )],
                0,
            ),
            response("验证完成", vec![], 1),
        ]));
        let persistence = Arc::new(RecordingPersistence::default());
        let events = Arc::new(CollectingEventSink::new());
        let mut cfg = config();
        cfg.tool_heartbeat_interval = Some(std::time::Duration::from_millis(10));
        cfg.long_tool_wait_threshold = std::time::Duration::from_millis(20);
        let mut svc = services(transport, persistence.clone(), events.clone());
        svc.tools = Arc::new(HeartbeatGatedTools::releasing_after(
            events.clone(),
            HEARTBEATS_BEFORE_RESULT,
        ));

        run_agent_loop(inputs(), cfg, svc).await.expect("loop runs");

        let recorded = events.events();
        let heartbeat_positions: Vec<_> = recorded
            .iter()
            .enumerate()
            .filter_map(|(index, event)| match event {
                StreamEvent::TurnActivityUpdated {
                    recent_activity_label,
                    waiting_reason,
                    ..
                } if recent_activity_label.contains("仍在运行") => {
                    Some((index, recent_activity_label.clone(), waiting_reason.clone()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            heartbeat_positions.len(),
            HEARTBEATS_BEFORE_RESULT,
            "expected exactly one heartbeat per elapsed interval: {recorded:?}"
        );
        // >= 3 * 10ms have elapsed by the last heartbeat, so it is past the
        // 20ms long-wait threshold and must carry the reason.
        let (_, _, last_reason) = heartbeat_positions.last().expect("a heartbeat");
        assert!(
            last_reason
                .as_deref()
                .is_some_and(|text| text.contains("运行")),
            "expected a long-wait reason once the threshold passed: {recorded:?}"
        );
        assert!(heartbeat_positions.iter().all(|(_, label, reason)| {
            !label.contains("SECRET_COMMAND")
                && !label.contains("hidden")
                && reason
                    .as_deref()
                    .is_none_or(|text| !text.contains("SECRET_COMMAND") && !text.contains("hidden"))
        }));
        let result_position = recorded
            .iter()
            .position(|event| matches!(event, StreamEvent::ToolResult { tool_call_id, .. } if tool_call_id == "slow-1"))
            .expect("terminal tool result");
        assert!(heartbeat_positions
            .iter()
            .all(|(position, _, _)| *position < result_position));
        assert!(recorded
            .iter()
            .skip(result_position + 1)
            .any(|event| matches!(
                event,
                StreamEvent::TurnActivityUpdated {
                    recent_activity_kind,
                    waiting_reason: None,
                    ..
                } if recent_activity_kind == "tool_finished"
            )));
        assert!(
            persistence
                .messages
                .lock()
                .expect("messages")
                .iter()
                .all(|(_, content, _)| !content.contains("仍在运行")),
            "heartbeats must not create transcript messages"
        );
    }

    async fn assert_no_replay_503(during_backoff: bool) {
        let reason = format!("{}ChatGPT 后端请求失败（503 Service Unavailable）：overloaded", crate::transport::NO_REPLAY);
        let mut results = Vec::new();
        if during_backoff {
            results.push(Err(TransportError::Retryable("HTTP 503 overloaded".into())));
        }
        results.push(Err(TransportError::Fatal(reason.clone())));
        results.push(Ok(response(
            "unsafe replay",
            vec![call("must-not-run", "write_file", serde_json::json!({}))],
            0,
        )));
        let transport = Arc::new(ScriptedTransport::from_results(results));
        let persistence = Arc::new(RecordingPersistence::default());
        let mut cfg = config();
        cfg.overload_backoff = true;
        cfg.overload_retry_delays = [std::time::Duration::ZERO; 2];
        let tools = Arc::new(CountingTools::default());
        let mut svc = services(
            transport.clone(),
            persistence.clone(),
            Arc::new(CollectingEventSink::new()),
        );
        svc.tools = tools.clone();
        let result = run_agent_loop(inputs(), cfg, svc).await;
        assert!(tools.executed().is_empty());
        assert_eq!(persistence.tool_call_count.load(Ordering::SeqCst), 0);
        let retries = usize::from(during_backoff);
        assert_eq!(transport.advertised_tool_counts().len(), 1 + retries);
        assert_eq!(persistence.recovery_attempts.lock().unwrap().len(), retries);
        assert!(result.expect_err("no replay").to_string().contains(&reason));
    }

    #[tokio::test]
    async fn no_replay_503_first_request() {
        assert_no_replay_503(false).await;
    }

    #[tokio::test]
    async fn no_replay_503_during_backoff() {
        assert_no_replay_503(true).await;
    }

    #[tokio::test]
    async fn provider_overload_budget_stops_after_three_failures_and_returns_system_owned_wait() {
        let transport = Arc::new(ScriptedTransport::from_results(vec![
            Err(TransportError::Retryable("HTTP 503 overloaded one".into())),
            Err(TransportError::Retryable("HTTP 503 overloaded two".into())),
            Err(TransportError::Retryable(
                "HTTP 503 overloaded three".into(),
            )),
            Ok(response("unsafe fourth request", vec![], 0)),
        ]));
        let persistence = Arc::new(RecordingPersistence::default());
        let mut cfg = config();
        cfg.overload_backoff = true;
        cfg.overload_retry_delays = [std::time::Duration::ZERO, std::time::Duration::ZERO];

        let error = run_agent_loop(
            inputs(),
            cfg,
            services(
                transport.clone(),
                persistence.clone(),
                Arc::new(CollectingEventSink::new()),
            ),
        )
        .await
        .expect_err("third overload must return to durable system-owned recovery");

        assert!(error
            .to_string()
            .contains("PROVIDER_OVERLOAD_BUDGET_EXHAUSTED"));
        assert_eq!(transport.advertised_tool_counts().len(), 3);
        let attempts = persistence
            .recovery_attempts
            .lock()
            .expect("recovery attempts");
        assert_eq!(attempts.len(), 3);
        assert_eq!(attempts[0].terminal_decision, "continue");
        assert_eq!(attempts[1].terminal_decision, "continue");
        assert_eq!(attempts[2].terminal_decision, "waiting_system");
    }

    #[tokio::test]
    async fn heartbeat_persistence_failure_does_not_cancel_the_inflight_tool() {
        let transport = Arc::new(ScriptedTransport::new(vec![
            response(
                "执行长验证",
                vec![call(
                    "slow-1",
                    "bash",
                    serde_json::json!({"command": "slow"}),
                )],
                0,
            ),
            response("验证完成", vec![], 1),
        ]));
        let persistence = Arc::new(RecordingPersistence::default());
        let events = Arc::new(CollectingEventSink::new());
        let mut cfg = config();
        cfg.tool_heartbeat_interval = Some(std::time::Duration::from_millis(10));
        *persistence
            .activity_fail_kind
            .lock()
            .expect("activity fail kind") = Some("tool_wait".into());
        let mut svc = services(transport, persistence.clone(), events.clone());
        // The injected failure swallows the FIRST heartbeat publish, so waiting
        // for one heartbeat to actually reach the sink proves the failing
        // publish was hit and that the tool stayed alive across it.
        svc.tools = Arc::new(HeartbeatGatedTools::releasing_after(events.clone(), 1));

        run_agent_loop(inputs(), cfg, svc)
            .await
            .expect("diagnostic heartbeat failure must not abort the tool");

        assert!(
            persistence
                .activity_fail_kind
                .lock()
                .expect("activity fail kind")
                .is_none(),
            "the injected heartbeat persistence failure must actually have fired"
        );
        assert!(events.events().iter().any(|event| matches!(
            event,
            StreamEvent::ToolResult { tool_call_id, status, .. }
                if tool_call_id == "slow-1" && status == "done"
        )));
    }

    #[tokio::test]
    async fn cancellation_during_a_waiting_tool_emits_one_terminal_done() {
        let transport = Arc::new(ScriptedTransport::new(vec![response(
            "",
            vec![call("slow-delivery", "scripted", serde_json::json!({}))],
            0,
        )]));
        let persistence = Arc::new(RecordingPersistence::default());
        let events = Arc::new(CollectingEventSink::new());
        let cancel = Arc::new(AtomicBool::new(false));
        let mut loop_inputs = inputs();
        loop_inputs.cancel = Some(cancel.clone());
        let mut cfg = config();
        cfg.tool_heartbeat_interval = Some(std::time::Duration::from_millis(2));
        let mut svc = services(transport, persistence, events.clone());
        // Cancellation is raised from inside the tool, which then never
        // returns. A spawned timer would instead race the tool's own delay, and
        // a runner slow enough to let the tool finish first would turn this
        // into a red "not cancelled" rather than a real regression.
        svc.tools = Arc::new(HeartbeatGatedTools::cancelled_in_flight(
            events.clone(),
            cancel,
        ));

        let outcome = run_agent_loop(loop_inputs, cfg, svc)
            .await
            .expect("cancellation is a normal terminal result");

        assert_eq!(outcome.stop_reason, StopReason::Cancelled);
        assert_eq!(
            events
                .events()
                .iter()
                .filter(|event| matches!(event, StreamEvent::Done { .. }))
                .count(),
            1,
        );
        assert!(events.events().iter().any(|event| matches!(
            event,
            StreamEvent::ToolResult { tool_call_id, status, .. }
                if tool_call_id == "slow-delivery" && status == "cancelled"
        )));
    }

    #[tokio::test]
    async fn core_input_required_delivery_uses_structured_terminal_facts_not_model_prose() {
        let transport = Arc::new(ScriptedTransport::new(vec![response(
            "I shipped the release successfully",
            vec![call("delivery", "deliver_changes", serde_json::json!({}))],
            0,
        )]));
        let persistence = Arc::new(RecordingPersistence::default());
        let events = Arc::new(CollectingEventSink::new());
        let mut cfg = config();
        cfg.turn_capability = TurnCapability::Deliver;
        let mut svc = services(transport.clone(), persistence, events.clone());
        svc.tools = Arc::new(BlockedDeliveryTools);

        let outcome = run_agent_loop(inputs(), cfg, svc).await.expect("loop runs");

        assert_eq!(outcome.stop_reason, StopReason::Blocked);
        assert!(outcome
            .final_text
            .contains("delivery_signing_identity_required"));
        assert!(outcome.final_text.contains("release_triggered"));
        assert!(!outcome.final_text.contains("shipped successfully"));
        assert_eq!(
            transport.requests().len(),
            1,
            "no model-written blocker summary"
        );
        assert_eq!(
            events
                .events()
                .iter()
                .filter(|event| matches!(event, StreamEvent::Done { .. }))
                .count(),
            1,
        );
    }

    #[tokio::test]
    async fn terminal_activity_persistence_failure_does_not_fail_the_completed_tool_round() {
        let transport = Arc::new(ScriptedTransport::new(vec![
            response(
                "执行长验证",
                vec![call(
                    "slow-1",
                    "bash",
                    serde_json::json!({"command": "slow"}),
                )],
                0,
            ),
            response("验证完成", vec![], 1),
        ]));
        let persistence = Arc::new(RecordingPersistence::default());
        *persistence
            .activity_fail_kind
            .lock()
            .expect("activity fail kind") = Some("tool_finished".into());
        let events = Arc::new(CollectingEventSink::new());
        let mut cfg = config();
        cfg.tool_heartbeat_interval = Some(std::time::Duration::from_millis(10));
        let mut svc = services(transport, persistence.clone(), events.clone());
        // One published heartbeat is what puts this round on the long-tool
        // path, which is the only path that publishes the terminal
        // `tool_finished` activity injected to fail below.
        svc.tools = Arc::new(HeartbeatGatedTools::releasing_after(events.clone(), 1));

        run_agent_loop(inputs(), cfg, svc)
            .await
            .expect("terminal activity failure must not fail a completed tool round");

        assert!(
            persistence
                .activity_fail_kind
                .lock()
                .expect("activity fail kind")
                .is_none(),
            "the injected terminal activity failure must actually have fired"
        );
        assert!(events.events().iter().any(|event| matches!(
            event,
            StreamEvent::ToolResult { tool_call_id, status, .. }
                if tool_call_id == "slow-1" && status == "done"
        )));
        assert!(events
            .events()
            .iter()
            .any(|event| matches!(event, StreamEvent::Done { .. })));
        assert!(events.events().iter().any(|event| matches!(
            event,
            StreamEvent::TurnActivityUpdated {
                status,
                recent_activity_kind,
                ..
            } if status == "finalizing" && recent_activity_kind == "completion_candidate"
        )));
        assert!(
            !events.events().iter().any(|event| matches!(
                event,
                StreamEvent::TurnActivityUpdated { status, .. } if status == "completed"
            )),
            "the outer Objective arbiter is the only completed authority"
        );
    }

    #[tokio::test]
    async fn dot024d_real_dispatch_branches() {
        use crate::tool::{DispatchFailure, ToolInvocationResult, ToolExecutionStatus};
        struct Probe(u8, std::sync::atomic::AtomicUsize);
        #[async_trait::async_trait]
        impl crate::tool::ToolBackend for Probe {
            async fn list_schemas(&self) -> Vec<crate::types::ToolDefinition> { vec![] }
            async fn dispatch_classified(&self, call: &crate::types::ToolCall, args: &serde_json::Value, ctx: &crate::tool::ToolCtx) -> Result<ToolInvocationResult, DispatchFailure> {
                if self.0 == 0 { return Err(DispatchFailure::LocalStoreContended); }
                self.execute(call, args, ctx).await.map_err(Into::into)
            }
            async fn execute(&self, _: &crate::types::ToolCall, _: &serde_json::Value, _: &crate::tool::ToolCtx) -> Result<ToolInvocationResult, ToolError> {
                self.1.fetch_add(1, Ordering::SeqCst);
                let message = if self.0 == 3 { "specific dispatch cause" } else { "local_store_contended" }.to_owned();
                if self.0 != 1 { return Err(ToolError { message }); }
                Ok(ToolInvocationResult { content: message.clone(), status: ToolExecutionStatus::Error, is_error: true, command: "fixture".into(), kind: codefactory_agent_core::ToolKind::ReadOnly, return_code: Some(1), stderr: message, stdout: String::new(), error: None, metadata: None, next_working_directory: None, duration_ms: 1 })
            }
        }
        for mode in 0..4 {
            let transport = Arc::new(ScriptedTransport::new(vec![
                response("", vec![call("probe", "bash", serde_json::json!({"command":"fixture"}))], 0),
                response("finished", vec![], 1),
            ]));
            let probe = Arc::new(Probe(mode, std::sync::atomic::AtomicUsize::new(0)));
            let mut svc = services(transport, Arc::new(RecordingPersistence::default()), Arc::new(CollectingEventSink::new()));
            svc.tools = probe.clone();
            let result = run_agent_loop(inputs(), config(), svc).await;
            assert_eq!(probe.1.load(Ordering::SeqCst), usize::from(mode != 0));
            match mode {
                0 => assert!(matches!(result, Err(LoopError::Persist(_)))),
                1 => assert!(result.is_ok()),
                2 => assert!(matches!(result, Err(LoopError::Tool(e)) if e.message == "local_store_contended")),
                _ => assert!(matches!(result, Err(LoopError::Tool(e)) if e.message == "specific dispatch cause")),
            }
        }
    }

    #[tokio::test]
    async fn ordinary_long_tool_error_stays_recoverable_instead_of_blocking_the_turn() {
        let transport = Arc::new(ScriptedTransport::new(vec![
            response(
                "执行长验证",
                vec![call(
                    "slow-1",
                    "bash",
                    serde_json::json!({"command": "slow"}),
                )],
                0,
            ),
            response("已根据错误完成修复", vec![], 1),
        ]));
        let persistence = Arc::new(RecordingPersistence::default());
        let events = Arc::new(CollectingEventSink::new());
        let mut cfg = config();
        cfg.tool_heartbeat_interval = Some(std::time::Duration::from_millis(10));
        let mut svc = services(transport, persistence, events.clone());
        svc.tools = Arc::new(HeartbeatGatedTools::failing_after(events.clone(), 1));

        run_agent_loop(inputs(), cfg, svc).await.expect("loop runs");

        let recorded = events.events();
        assert!(recorded.iter().any(|event| matches!(
            event,
            StreamEvent::TurnActivityUpdated {
                status,
                recent_activity_kind,
                terminal_reason: None,
                ..
            } if status == "active" && recent_activity_kind == "tool_failed"
        )));
        assert!(!recorded.iter().any(|event| matches!(
            event,
            StreamEvent::TurnActivityUpdated {
                status,
                terminal_reason: Some(reason),
                ..
            } if status == "blocked" && reason == "tool_error"
        )));
    }

    #[tokio::test]
    async fn typed_command_failure_requires_diagnosis_then_changed_retry_in_same_turn() {
        let transport = Arc::new(ScriptedTransport::new(vec![
            response(
                "尝试旧命令",
                vec![
                    call(
                        "wrong-command",
                        "bash",
                        serde_json::json!({"command": "old-skill-cli run"}),
                    ),
                    call(
                        "stale-batch-read",
                        "read_file",
                        serde_json::json!({"path": "unrelated.md"}),
                    ),
                ],
                0,
            ),
            response(
                "原样重试旧命令",
                vec![call(
                    "unchanged-retry",
                    "bash",
                    serde_json::json!({"command": "old-skill-cli run"}),
                )],
                1,
            ),
            response(
                "读取无关状态",
                vec![call(
                    "unrelated-diagnostic",
                    "read_file",
                    serde_json::json!({"path": "unrelated.md"}),
                )],
                2,
            ),
            response(
                "核对 skill 文档",
                vec![call(
                    "diagnostic",
                    "read_file",
                    serde_json::json!({"path": "/installed/skill/SKILL.md"}),
                )],
                3,
            ),
            response(
                "使用文档确认的命令",
                vec![call(
                    "corrected-command",
                    "bash",
                    serde_json::json!({"command": "correct-skill-cli run"}),
                )],
                4,
            ),
            response("Skill 已执行成功。", vec![], 5),
        ]));
        let tools = Arc::new(CommandRecoveryTools::default());
        let persistence = Arc::new(RecordingPersistence::default());
        let events = Arc::new(CollectingEventSink::new());
        let mut cfg = config();
        cfg.max_iterations = 8;
        let mut svc = services(transport.clone(), persistence, events.clone());
        svc.tools = tools.clone();

        let outcome = run_agent_loop(inputs(), cfg, svc)
            .await
            .expect("command repair remains inside the turn");

        assert_eq!(
            transport.require_tool_flags(),
            vec![false, true, true, true, true, false],
            "diagnostic and changed retry must both be tool-required rounds",
        );
        assert_eq!(
            tools.executed(),
            vec!["old-skill-cli run", "read_file", "read_file", "correct-skill-cli run"],
            "the stale suffix must not execute, but every later read must execute",
        );
        assert!(events.events().iter().any(|event| matches!(
            event,
            StreamEvent::ToolResult { tool_call_id, status, .. }
                if tool_call_id == "stale-batch-read" && status == "cancelled"
        )));
        for rejected in ["unchanged-retry"] {
            assert!(events.events().iter().any(|event| matches!(
                event,
                StreamEvent::ToolResult { tool_call_id, status, .. }
                    if tool_call_id == rejected && status == "denied"
            )));
        }
        assert!(events.events().iter().any(|event| matches!(
            event,
            StreamEvent::TurnActivityUpdated { recent_activity_kind, .. }
                if recent_activity_kind == "command_recovery"
        )));
        assert_eq!(outcome.final_text, "Skill 已执行成功。");
    }

    #[tokio::test]
    async fn timed_out_skill_install_allows_two_complementary_windows_diagnostics_then_correction()
    {
        let install = "agentcenter skill add agentcenter-skill-finder -g -f 2>&1";
        let inspect_install =
            "Get-ChildItem \"$env:USERPROFILE\\.agentcenter\" -Force -ErrorAction SilentlyContinue";
        let locate_executable = "Get-Command agentcenter | Select-Object -ExpandProperty Source";
        let corrected =
            "& 'C:\\Tools\\agentcenter.exe' skill add agentcenter-skill-finder --global --force";
        let transport = Arc::new(ScriptedTransport::new(vec![
            response(
                "执行安装命令",
                vec![call(
                    "agentcenter-timeout",
                    "bash",
                    serde_json::json!({"command": install}),
                )],
                0,
            ),
            response(
                "先检查安装目录",
                vec![call(
                    "agentcenter-install-location",
                    "bash",
                    serde_json::json!({"command": inspect_install}),
                )],
                1,
            ),
            response(
                "再定位真实可执行文件",
                vec![call(
                    "agentcenter-executable-location",
                    "bash",
                    serde_json::json!({"command": locate_executable}),
                )],
                2,
            ),
            response(
                "使用诊断证据更正安装调用",
                vec![call(
                    "agentcenter-corrected-install",
                    "bash",
                    serde_json::json!({"command": corrected}),
                )],
                3,
            ),
            response("Skill 已安装并验证。", vec![], 4),
        ]));
        let tools = Arc::new(CommandRecoveryTools::default());
        let mut cfg = config();
        cfg.max_iterations = 7;
        let mut svc = services(
            transport.clone(),
            Arc::new(RecordingPersistence::default()),
            Arc::new(CollectingEventSink::new()),
        );
        svc.tools = tools.clone();

        let outcome = run_agent_loop(inputs(), cfg, svc)
            .await
            .expect("a timed-out Skill install remains inside the same turn");

        assert_eq!(outcome.stop_reason, StopReason::Finished);
        assert_eq!(
            tools.executed(),
            vec![install, inspect_install, locate_executable, corrected],
            "the system must inspect both the install location and executable before the changed retry",
        );
        assert_eq!(
            transport.require_tool_flags(),
            vec![false, true, true, true, false],
        );
        assert_eq!(outcome.final_text, "Skill 已安装并验证。");
    }

    #[tokio::test]
    async fn corrected_skill_command_closes_requested_observable_without_repeat_probes() {
        let transport = Arc::new(ScriptedTransport::new(vec![
            response(
                "先执行旧命令",
                vec![call(
                    "observable-failure",
                    "bash",
                    serde_json::json!({"command": "old-skill-cli run"}),
                )],
                0,
            ),
            response(
                "读取 Skill 用法",
                vec![call(
                    "observable-diagnostic",
                    "read_file",
                    serde_json::json!({"path": "/installed/skill/SKILL.md"}),
                )],
                1,
            ),
            response(
                "运行更正命令",
                vec![call(
                    "observable-corrected",
                    "bash",
                    serde_json::json!({"command": "correct-skill-cli run"}),
                )],
                2,
            ),
            response("SKILL_RECOVERY_OK", vec![], 3),
        ]));
        let tools = Arc::new(CommandRecoveryTools::default());
        let mut marker_inputs = inputs();
        marker_inputs.completion_instruction =
            "执行技能，最终只在真实输出包含 SKILL_RECOVERY_OK 后告诉我".into();
        let mut cfg = config();
        cfg.max_iterations = 6;
        let mut svc = services(
            transport.clone(),
            Arc::new(RecordingPersistence::default()),
            Arc::new(CollectingEventSink::new()),
        );
        svc.tools = tools.clone();

        let outcome = run_agent_loop(marker_inputs, cfg, svc)
            .await
            .expect("corrected Skill command should settle normally");

        assert_eq!(outcome.stop_reason, StopReason::Finished);
        assert!(outcome.completion_evidence.completed);
        assert_eq!(outcome.final_text, "SKILL_RECOVERY_OK");
        assert_eq!(
            outcome.completion_evidence.last_bounded_probe_sequence,
            Some(3),
            "a successful changed command after bounded diagnosis is the recovery probe",
        );
        assert_eq!(
            outcome
                .completion_evidence
                .last_successful_verification_sequence,
            Some(3),
            "the Objective layer needs typed current-state evidence instead of another model turn",
        );
        assert_eq!(
            tools.executed(),
            vec!["old-skill-cli run", "read_file", "correct-skill-cli run"],
            "the corrected command must be the final probe; no duplicate verification",
        );
        assert_eq!(
            transport.require_tool_flags(),
            vec![false, true, true, false]
        );
    }

    #[test]
    fn m167_read_only_diagnostics_are_code_independent() {
        for code in ["resource_not_found", "command_not_found", "invalid_invocation", "command_timeout"] {
            for (tool, args) in [
                ("bash", serde_json::json!({"command": "pwd"})),
                ("bash", serde_json::json!({"command": "command -v git node cargo"})),
                ("bash", serde_json::json!({"command": "git status --short"})),
                ("read_file", serde_json::json!({"path": "src-tauri/src/agent/execution_workspace.rs"})),
                ("glob", serde_json::json!({"pattern": "**/*.rs"})),
                ("grep", serde_json::json!({"pattern": "workspace"})),
                ("list", serde_json::json!({"path": "."})),
            ] {
                assert!(command_repair_diagnostic(code, tool, &args, &ToolKind::ReadOnly), "{code}: {tool} {args}");
            }
            assert!(command_repair_diagnostic(code, "bash", &serde_json::json!({"command": "pwd; test -f Cargo.toml"}), &codefactory_agent_core::classify_command("pwd; test -f Cargo.toml", 300_000)));
        }
    }

    #[tokio::test]
    async fn m167_resource_failure_and_restart_never_block_other_tools() {
        let failed = "cd \"/synthetic/project with spaces/missing\" && sed -n '1,5p' Cargo.toml";
        for restart in [false, true] {
            let mut frames = Vec::new();
            if !restart {
                frames.push(response("失败命令", vec![call("missing-resource", "bash", serde_json::json!({"command": failed}))], 0));
            }
            let diagnostics = [
                ("bash", serde_json::json!({"command": "pwd; test -f Cargo.toml"})),
                ("bash", serde_json::json!({"command": "command -v git node cargo"})),
                ("read_file", serde_json::json!({"path": "src-tauri/src/agent/execution_workspace.rs"})),
                ("glob", serde_json::json!({"pattern": "**/*.rs"})),
                ("write_file", serde_json::json!({"path": "synthetic.txt", "content": "fixture"})),
                ("bash", serde_json::json!({"command": "correct-skill-cli run"})),
            ];
            frames.push(response("诊断与更正", diagnostics.iter().enumerate().map(|(i, (tool, args))| call(&format!("m167-{i}"), tool, args.clone())).collect(), 1));
            frames.push(response("恢复完成", vec![], 2));
            let tools = Arc::new(CommandRecoveryTools::default());
            let events = Arc::new(CollectingEventSink::new());
            let mut replay_inputs = inputs();
            if restart {
                replay_inputs.messages.push(ChatMessage {
                    role: "user".into(),
                    content: MessageContent::Text(command_repair_replay_prompt(&serde_json::json!({"code": "resource_not_found", "command_repair_required": true, "stage": "diagnostic_required", "command_fingerprint": "synthetic-fingerprint"})).unwrap()),
                    tool_calls: None, tool_call_id: None, name: None, reasoning_content: None,
                });
            }
            let mut svc = services(Arc::new(ScriptedTransport::new(frames)), Arc::new(RecordingPersistence::default()), events.clone());
            svc.tools = tools.clone();
            let mut cfg = config();
            cfg.max_iterations = 8;
            let outcome = run_agent_loop(replay_inputs, cfg, svc).await.unwrap();
            assert_eq!(outcome.stop_reason, StopReason::Finished);
            assert_eq!(tools.executed().len(), if restart { 6 } else { 7 });
            assert!(!events.events().iter().any(|event| matches!(event, StreamEvent::ToolResult { status, .. } if status == "denied")), "other tools must remain executable in every repair stage");
        }
    }

    #[tokio::test]
    async fn m167_unsatisfied_recovery_releases_after_two_attempts() {
        for persisted_attempts in [0, 1] {
        let mut replay_inputs = inputs();
        replay_inputs.messages.push(ChatMessage {
            role: "user".into(),
            content: MessageContent::Text(command_repair_replay_prompt(&serde_json::json!({"code": "resource_not_found", "command_repair_required": true, "stage": "diagnostic_required", "command_fingerprint": "unknown", "unsatisfied_attempts": persisted_attempts})).unwrap()),
            tool_calls: None, tool_call_id: None, name: None, reasoning_content: None,
        });
        let transport = Arc::new(ScriptedTransport::new(vec![
            response("其它工作", vec![call("other-1", "write_file", serde_json::json!({"path": "one.txt"}))], 0),
            response("其它工作", vec![call("other-2", "write_file", serde_json::json!({"path": "two.txt"}))], 1),
            response("解除后继续", vec![call("after-release", "bash", serde_json::json!({"command": "correct-skill-cli run"}))], 2),
            response("恢复完成", vec![], 3),
        ]));
        let events = Arc::new(CollectingEventSink::new());
        let tools = Arc::new(CommandRecoveryTools::default());
        let mut svc = services(transport, Arc::new(RecordingPersistence::default()), events.clone());
        svc.tools = tools.clone();
        let mut cfg = config();
        cfg.max_iterations = 8;
        run_agent_loop(replay_inputs, cfg, svc).await.unwrap();
        assert_eq!(tools.executed().len(), 3);
        assert!(events.events().iter().any(|event| matches!(event, StreamEvent::ToolResult { tool_call_id, metadata: Some(metadata), .. } if tool_call_id == if persisted_attempts == 0 { "other-2" } else { "other-1" } && metadata.get("command_repair_released").and_then(serde_json::Value::as_bool) == Some(true))));
        }
    }

    #[tokio::test]
    async fn m167_failed_diagnostics_release_the_gate() {
        let transport = Arc::new(ScriptedTransport::new(vec![
            response("失败", vec![call("initial", "bash", serde_json::json!({"command": "old-skill-cli run"}))], 0),
            response("诊断失败", vec![call("probe-1", "read_file", serde_json::json!({"path": "synthetic-missing"}))], 1),
            response("诊断仍失败", vec![call("probe-2", "read_file", serde_json::json!({"path": "synthetic-missing"}))], 2),
            response("更正", vec![call("corrected", "bash", serde_json::json!({"command": "correct-skill-cli run"}))], 3),
            response("完成", vec![], 4),
        ]));
        let events = Arc::new(CollectingEventSink::new());
        let mut svc = services(transport, Arc::new(RecordingPersistence::default()), events.clone());
        svc.tools = Arc::new(CommandRecoveryTools::default());
        let mut cfg = config();
        cfg.max_iterations = 8;
        run_agent_loop(inputs(), cfg, svc).await.unwrap();
        assert!(events.events().iter().any(|event| matches!(event,
            StreamEvent::ToolResult { tool_call_id, metadata: Some(metadata), .. }
            if tool_call_id == "probe-2" && metadata.get("command_repair_released").and_then(serde_json::Value::as_bool) == Some(true)
        )));
    }

    #[test]
    fn waiting_tool_result_is_not_completed_command_diagnostic() {
        let mut result = ToolInvocationResult {
            content: "外部状态待核对".into(),
            is_error: false,
            status: crate::tool::ToolExecutionStatus::Waiting,
            command: "opaque-skill-cli --help".into(),
            kind: ToolKind::ReadOnly,
            return_code: None,
            stdout: String::new(),
            stderr: String::new(),
            error: None,
            metadata: Some(serde_json::json!({
                "code": "external_state_uncertain",
                "system_owned": true
            })),
            next_working_directory: None,
            duration_ms: 1,
        };

        assert!(
            !command_repair_diagnostic_completed(&result),
            "Waiting is not evidence that the diagnostic executed",
        );
        result.status = crate::tool::ToolExecutionStatus::Done;
        assert!(command_repair_diagnostic_completed(&result));
    }

    #[test]
    fn mutating_help_command_cannot_satisfy_the_diagnostic_stage() {
        let args = serde_json::json!({
            "command": "opaque-skill-cli --help && touch changed.txt"
        });
        assert!(!command_repair_diagnostic(
            "invalid_invocation",
            "bash",
            &args,
            &ToolKind::Mutation,
        ));
        assert!(command_repair_diagnostic(
            "invalid_invocation",
            "bash",
            &serde_json::json!({"command": "opaque-skill-cli --help"}),
            &ToolKind::ReadOnly,
        ));
    }

    #[test]
    fn evidence_based_timeout_change_is_not_an_unchanged_retry() {
        let cwd = std::path::Path::new("/tmp/codefactory-command-recovery");
        let command = "slow-skill-cli verify";
        let repair = CommandRepairState {
            code: "command_timeout".into(),
            failed_command: normalized_command(command),
            failed_fingerprint: Some(codefactory_agent_core::command_fingerprint(
                command,
                &cwd.to_string_lossy(),
                300,
            )),
            effective_timeout_sec: 300,
            stage: CommandRepairStage::CorrectedAttemptRequired,
            unsatisfied_attempts: 0,
        };

        assert!(command_attempt_matches_failure(
            &repair,
            command,
            &serde_json::json!({"command": command, "timeout_sec": 300}),
            cwd,
        ));
        assert!(!command_attempt_matches_failure(
            &repair,
            command,
            &serde_json::json!({"command": command, "timeout_sec": 600}),
            cwd,
        ));
    }

    #[test]
    fn powershell_skill_location_and_executable_checks_are_timeout_diagnostics() {
        let read_only = ToolKind::ReadOnly;
        assert!(command_repair_diagnostic(
            "command_timeout",
            "bash",
            &serde_json::json!({
                "command": "Get-ChildItem \"$env:USERPROFILE\\.agentcenter\" -Force -ErrorAction SilentlyContinue"
            }),
            &read_only,
        ));
        assert!(command_repair_diagnostic(
            "command_timeout",
            "bash",
            &serde_json::json!({
                "command": "Get-Command agentcenter | Select-Object -ExpandProperty Source"
            }),
            &read_only,
        ));
    }

    #[tokio::test]
    async fn persisted_command_repair_envelope_forces_diagnosis_after_restart() {
        let transport = Arc::new(ScriptedTransport::new(vec![
            response(
                "恢复后先读 Skill 文档",
                vec![call(
                    "restart-diagnostic",
                    "read_file",
                    serde_json::json!({"path": "/installed/skill/SKILL.md"}),
                )],
                0,
            ),
            response(
                "执行更正命令",
                vec![call(
                    "restart-corrected",
                    "bash",
                    serde_json::json!({"command": "correct-skill-cli run"}),
                )],
                1,
            ),
            response("重启后恢复完成。", vec![], 2),
        ]));
        let tools = Arc::new(CommandRecoveryTools::default());
        let mut replay_inputs = inputs();
        let prompt = command_repair_replay_prompt(&serde_json::json!({
            "code": "command_not_found",
            "recoverable": true,
            "system_owned": true,
            "command_repair_required": true,
            "command_fingerprint": "persisted-digest",
            "effective_timeout_sec": 300,
            "stage": "diagnostic_required"
        }))
        .expect("persisted repair prompt");
        replay_inputs.messages.push(ChatMessage {
            role: "user".into(),
            content: MessageContent::Text(prompt),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            reasoning_content: None,
        });
        let mut cfg = config();
        cfg.max_iterations = 6;
        let mut svc = services(
            transport.clone(),
            Arc::new(RecordingPersistence::default()),
            Arc::new(CollectingEventSink::new()),
        );
        svc.tools = tools.clone();

        let outcome = run_agent_loop(replay_inputs, cfg, svc)
            .await
            .expect("restart recovery remains model-visible");

        assert_eq!(transport.require_tool_flags(), vec![true, true, false]);
        assert_eq!(tools.executed(), vec!["read_file", "correct-skill-cli run"]);
        assert_eq!(outcome.final_text, "重启后恢复完成。");
    }

    #[tokio::test]
    async fn long_task_with_fresh_evidence_gets_no_convergence_signal() {
        let tool_calls = (0..41)
            .map(|index| {
                call(
                    &format!("tool-{index}"),
                    "read_file",
                    serde_json::json!({"path": format!("doc-{index}.md")}),
                )
            })
            .collect();
        let transport = Arc::new(ScriptedTransport::new(vec![
            response("实施并验证", tool_calls, 0),
            response("已完成", vec![], 1),
        ]));
        let persistence = Arc::new(RecordingPersistence::default());
        let events = Arc::new(CollectingEventSink::new());
        let mut cfg = config();
        cfg.turn_capability = TurnCapability::ReviewOnly;
        cfg.tool_amplification_threshold = Some(40);
        let mut svc = services(transport.clone(), persistence.clone(), events.clone());
        // 每一步读到的文件都不同——这才是「正常的长任务」：有 41 步，但每步都有新证据。
        svc.tools = Arc::new(PerCallTools);

        run_agent_loop(inputs(), cfg, svc)
        .await
        .expect("loop runs");

        // 调用次数本身不再是理由：41 步各有新证据的正常任务不得收到任何收敛提示。
        let warnings: Vec<_> = events
            .events()
            .into_iter()
            .filter_map(|event| match event {
                StreamEvent::CompletionGateAction { kind, detail } if kind == "warning" => {
                    Some(detail)
                }
                _ => None,
            })
            .filter(|detail| detail.contains("工具调用较多") || detail.contains("卡住信号"))
            .collect();
        assert!(
            warnings.is_empty(),
            "no visible warning for a productive task: {warnings:?}"
        );
        assert_eq!(
            persistence
                .notices
                .lock()
                .expect("notices")
                .iter()
                .filter(|(_, content)| {
                    content.contains("工具调用较多") || content.contains("卡住信号")
                })
                .count(),
            0,
            "no persisted convergence notice for a productive task"
        );
        let injected: Vec<_> = transport
            .requests()
            .iter()
            .flat_map(|request| request.iter())
            .filter_map(|message| match &message.content {
                MessageContent::Text(text)
                    if text.contains("本回合已累计") || text.contains("卡住信号") =>
                {
                    Some(text.clone())
                }
                _ => None,
            })
            .collect();
        assert!(
            injected.is_empty(),
            "the prompt must carry no convergence notice: {injected:?}"
        );
    }

    #[tokio::test]
    async fn repeated_identical_tool_calls_get_a_hidden_stuck_hint() {
        // M193：证据说明在原地打转时，提示只挂在工具结果通道上；界面没有警告，
        // 也没有额外插入 user 消息，也没有落库通知。
        let tool_calls = (0..4)
            .map(|index| {
                call(
                    &format!("tool-{index}"),
                    "read_file",
                    serde_json::json!({"path": "same-doc.md"}),
                )
            })
            .collect();
        let transport = Arc::new(ScriptedTransport::new(vec![
            response("检查文件", tool_calls, 0),
            response("已完成", vec![], 1),
        ]));
        let persistence = Arc::new(RecordingPersistence::default());
        let events = Arc::new(CollectingEventSink::new());
        let mut cfg = config();
        cfg.turn_capability = TurnCapability::ReviewOnly;
        cfg.tool_amplification_threshold = Some(40);

        run_agent_loop(
            inputs(),
            cfg,
            services(transport.clone(), persistence.clone(), events.clone()),
        )
        .await
        .expect("loop runs");

        let requests = transport.requests();
        let second = requests.last().expect("second request");
        let tool_bodies: Vec<String> = second
            .iter()
            .filter(|message| message.role == "tool")
            .filter_map(|message| match &message.content {
                MessageContent::Text(text) => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert!(
            tool_bodies.iter().any(|body| body.contains("【卡住信号】")),
            "the hint must ride the tool-result channel: {tool_bodies:?}"
        );
        assert!(
            !second
                .iter()
                .any(|message| message.role == "user"
                    && matches!(&message.content, MessageContent::Text(text)
                        if text.contains("卡住信号"))),
            "the hint must not be injected as a user message"
        );
        assert!(
            !events.events().iter().any(|event| matches!(
                event,
                StreamEvent::CompletionGateAction { kind, detail }
                    if kind == "warning" && detail.contains("卡住信号")
            )),
            "the hint must not surface as a visible warning"
        );
        assert!(
            !persistence
                .notices
                .lock()
                .expect("notices")
                .iter()
                .any(|(_, body)| body.contains("卡住信号")),
            "the hint must not be persisted as a turn notice"
        );
    }

    #[tokio::test]
    async fn resumed_tool_call_counts_never_produce_a_convergence_notice() {
        let persistence = Arc::new(RecordingPersistence::default());
        persistence.tool_call_count.store(30, Ordering::SeqCst);
        let first_transport = Arc::new(ScriptedTransport::new(vec![
            response(
                "继续检查",
                (0..11)
                    .map(|index| {
                        call(
                            &format!("resume-tool-{index}"),
                            "bash",
                            serde_json::json!({"command": format!("verify-{index}")}),
                        )
                    })
                    .collect(),
                0,
            ),
            response("完成", vec![], 1),
        ]));
        let mut cfg = config();
        cfg.tool_amplification_threshold = Some(40);

        run_agent_loop(
            inputs(),
            cfg.clone(),
            services(
                first_transport,
                persistence.clone(),
                Arc::new(CollectingEventSink::new()),
            ),
        )
        .await
        .expect("first resumed run");

        let second_transport = Arc::new(ScriptedTransport::new(vec![
            response(
                "再次续跑",
                vec![call(
                    "resume-tool-final",
                    "bash",
                    serde_json::json!({"command": "verify-final"}),
                )],
                0,
            ),
            response("完成", vec![], 1),
        ]));
        run_agent_loop(
            inputs(),
            cfg,
            services(
                second_transport,
                persistence.clone(),
                Arc::new(CollectingEventSink::new()),
            ),
        )
        .await
        .expect("second resumed run");

        assert_eq!(
            persistence
                .notices
                .lock()
                .expect("notices")
                .iter()
                .filter(|(_, content)| {
                    content.contains("工具调用较多") || content.contains("卡住信号")
                })
                .count(),
            0,
            "prior/resumed tool-call counts must never produce a convergence notice"
        );
    }

    #[test]
    fn approximate_wait_labels_do_not_round_up_an_entire_minute() {
        for (seconds, expected) in [
            (59, "59 秒"),
            (60, "1 分钟"),
            (61, "1 分钟"),
            (119, "1 分钟"),
            (120, "2 分钟"),
        ] {
            assert_eq!(
                approximate_wait_label(std::time::Duration::from_secs(seconds)),
                expected
            );
        }
    }

    /// A steer inbox that starts empty and produces its message only on the
    /// Nth drain — modelling a user who types while a tool is running, not one
    /// who had already typed before the turn began.
    #[derive(Default)]
    struct ScriptedSteer {
        deliver_on_drain: u32,
        message: String,
        drains: Mutex<u32>,
    }

    #[async_trait::async_trait]
    impl crate::services::SteerInbox for ScriptedSteer {
        async fn pending(
            &self,
        ) -> crate::journal::PersistResult<Vec<crate::services::PendingSteer>> {
            let mut drains = self.drains.lock().expect("drains");
            *drains += 1;
            Ok(if *drains == self.deliver_on_drain {
                vec![crate::services::PendingSteer {
                    queue_id: None,
                    content: self.message.clone(),
                }]
            } else {
                Vec::new()
            })
        }

        fn capability_override(&self, content: &str) -> Option<TurnCapability> {
            (content == "继续执行").then_some(TurnCapability::Implement)
        }
    }

    struct OrderedSteers {
        schedule: Vec<(u32, String)>,
        drains: Mutex<u32>,
    }

    #[async_trait::async_trait]
    impl crate::services::SteerInbox for OrderedSteers {
        async fn pending(
            &self,
        ) -> crate::journal::PersistResult<Vec<crate::services::PendingSteer>> {
            let mut drains = self.drains.lock().expect("drains");
            *drains += 1;
            Ok(self
                .schedule
                .iter()
                .filter(|(at, _)| *at == *drains)
                .map(|(_, message)| crate::services::PendingSteer {
                    queue_id: None,
                    content: message.clone(),
                })
                .collect())
        }

        fn capability_override(&self, _content: &str) -> Option<TurnCapability> {
            None
        }
    }

    /// Historical user workflow contract: the user authorizes one long task,
    /// then adds an acceptance constraint, corrects the direction, and finally
    /// says a terse "继续". All three notes must reach the same running loop in
    /// order before the next provider request; none is a technical prerequisite
    /// for recovery or a reason to discard already-recorded tool evidence.
    #[tokio::test]
    async fn historical_incremental_constraints_land_in_order_on_the_same_long_task() {
        let transport = Arc::new(ScriptedTransport::new(vec![
            response(
                "先执行第一步",
                vec![call("t1", "scripted", serde_json::json!({}))],
                0,
            ),
            response(
                "已纳入验收边界",
                vec![call("t2", "scripted", serde_json::json!({}))],
                1,
            ),
            response(
                "已按纠正方向处理",
                vec![call(
                    "t3",
                    "bash",
                    serde_json::json!({"command": "pnpm test"}),
                )],
                2,
            ),
            response("任务已按全部约束完成", vec![], 3),
        ]));
        let persistence = Arc::new(RecordingPersistence::default());
        let events = Arc::new(CollectingEventSink::new());
        let notes = vec![
            "补充：验收必须证明重启后仍是同一任务".to_string(),
            "纠正：不要新建第二个任务".to_string(),
            "继续".to_string(),
        ];
        let steer = Arc::new(OrderedSteers {
            schedule: notes
                .iter()
                .cloned()
                .enumerate()
                .map(|(index, message)| (index as u32 + 2, message))
                .collect(),
            drains: Mutex::new(0),
        });
        let mut cfg = config();
        cfg.max_iterations = 4;
        let mut svc = services(transport.clone(), persistence.clone(), events.clone());
        svc.steer = steer;

        let outcome = run_agent_loop(inputs(), cfg, svc).await.expect("loop runs");
        assert_eq!(outcome.stop_reason, StopReason::Finished);

        let persisted_notes = persistence
            .messages
            .lock()
            .expect("messages")
            .iter()
            .filter(|(role, content, _)| role == "user" && notes.contains(content))
            .map(|(_, content, _)| content.clone())
            .collect::<Vec<_>>();
        assert_eq!(persisted_notes, notes);

        let applied = events
            .events()
            .into_iter()
            .filter_map(|event| match event {
                StreamEvent::SteerApplied { content, .. } => Some(content),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(applied, notes);

        let requests = transport.requests();
        assert_eq!(requests.len(), 4);
        for (request_index, expected_count) in [(1, 1), (2, 2), (3, 3)] {
            let visible_notes = requests[request_index]
                .iter()
                .filter_map(|message| match (&message.role[..], &message.content) {
                    ("user", MessageContent::Text(content)) if notes.contains(content) => {
                        Some(content.clone())
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(visible_notes, notes[..expected_count]);
        }
    }

    #[tokio::test]
    /// β (2026-09-28): a review-only turn can now only come from a STRUCTURED
    /// source (a delegated task marked `read_only`), so a sentence steered in
    /// mid-run — "继续执行" here — must not widen it. This test used to assert
    /// the opposite (the steer lifted the turn and `t2` ran); that encoded the
    /// retired promise that wording can set and clear the hard gate.
    async fn a_steer_cannot_widen_a_structured_read_only_turn() {
        let transport = Arc::new(ScriptedTransport::new(vec![
            response(
                "先检查",
                vec![call(
                    "t1",
                    "bash",
                    serde_json::json!({"command": "git status --short"}),
                )],
                0,
            ),
            response(
                "收到，开始实施",
                vec![call("t2", "scripted", serde_json::json!({}))],
                1,
            ),
            response(
                "验证",
                vec![call(
                    "t3",
                    "bash",
                    serde_json::json!({"command": "pnpm test"}),
                )],
                2,
            ),
            response("完成", vec![], 3),
        ]));
        let persistence = Arc::new(RecordingPersistence::default());
        let events = Arc::new(CollectingEventSink::new());
        let steer = Arc::new(ScriptedSteer {
            deliver_on_drain: 2,
            message: "继续执行".into(),
            drains: Mutex::new(0),
        });
        let mut cfg = config();
        cfg.turn_capability = TurnCapability::ReviewOnly;
        cfg.max_iterations = 4;
        let mut svc = services(transport.clone(), persistence.clone(), events.clone());
        svc.steer = steer;

        run_agent_loop(inputs(), cfg, svc).await.expect("loop runs");

        assert!(
            transport.requests()[1].iter().any(|message| {
                message.role == "user"
                    && matches!(&message.content, MessageContent::Text(text) if text == "继续执行")
            }),
            "a fixed read-only ceiling must not discard the instruction"
        );
        assert!(persistence
            .messages
            .lock()
            .unwrap()
            .iter()
            .any(|(role, text, _)| { role == "user" && text == "继续执行" }));
        assert_eq!(
            events
                .events()
                .iter()
                .filter(|event| matches!(event,
                    StreamEvent::SteerApplied { content, .. } if content == "继续执行"
                ))
                .count(),
            1
        );
        assert!(
            events.events().iter().any(|event| matches!(
                event,
                StreamEvent::ToolResult {
                    tool_call_id,
                    status,
                    ..
                } if tool_call_id == "t2" && status == "denied"
            )),
            "a mid-run steer must not widen a structured read-only turn"
        );
        assert!(!events.events().iter().any(|event| matches!(
            event,
            StreamEvent::ToolResult {
                tool_call_id,
                status,
                ..
            } if tool_call_id == "t2" && status == "done"
        )));
    }

    #[tokio::test]
    async fn an_action_intent_denial_cannot_end_as_task_completed() {
        let transport = Arc::new(ScriptedTransport::new(vec![
            response(
                "尝试修改",
                vec![call("t1", "scripted", serde_json::json!({}))],
                0,
            ),
            response("当前边界下未执行修改。", vec![], 1),
        ]));
        let persistence = Arc::new(RecordingPersistence::default());
        let events = Arc::new(CollectingEventSink::new());
        let mut cfg = config();
        cfg.turn_capability = TurnCapability::ReviewOnly;

        run_agent_loop(
            inputs(),
            cfg,
            services(transport, persistence, events.clone()),
        )
        .await
        .expect("loop runs");

        assert!(events.events().iter().any(|event| matches!(
            event,
            StreamEvent::TurnActivityUpdated { status, .. } if status == "blocked"
        )));
        assert!(!events.events().iter().any(|event| matches!(
            event,
            StreamEvent::TurnActivityUpdated { status, .. } if status == "completed"
        )));
    }

    #[tokio::test]
    async fn release_with_warning_is_failed_internal_but_still_closes_transport() {
        let transport = Arc::new(ScriptedTransport::new(vec![
            response(
                "先修改工作区。",
                vec![call("write-1", "scripted", serde_json::json!({}))],
                0,
            ),
            response("当前结果仍缺少修改后的验证证据。", vec![], 1),
        ]));
        let persistence = Arc::new(RecordingPersistence::default());
        let events = Arc::new(CollectingEventSink::new());
        let mut cfg = config();
        cfg.recovery_limit = 0;

        let outcome = run_agent_loop(
            inputs(),
            cfg,
            services(transport, persistence.clone(), events.clone()),
        )
        .await
        .expect("an incomplete chat result still terminates normally");

        assert_eq!(outcome.stop_reason, StopReason::FailedInternal);
        assert!(events.events().iter().any(|event| matches!(
            event,
            StreamEvent::TurnActivityUpdated {
                status,
                recent_activity_kind,
                terminal_reason: Some(reason),
                ..
            } if status == "failed_internal"
                && recent_activity_kind == "failed_internal"
                && reason == "completion_recovery_exhausted"
        )));
        assert!(!events.events().iter().any(|event| matches!(
            event,
            StreamEvent::TurnActivityUpdated { status, .. } if status == "completed"
        )));
        assert_eq!(
            events
                .events()
                .iter()
                .filter(|event| matches!(event, StreamEvent::Done { .. }))
                .count(),
            1,
            "transport Done remains required to clear streaming",
        );
        let notices = persistence.notices.lock().expect("notices");
        let warning = notices
            .iter()
            .find(|(state, _)| state == "gate_warning")
            .map(|(_, content)| content)
            .expect("incomplete result must include a visible system notice");
        assert!(warning.contains("未完成"));
        assert!(!warning.contains("回复「继续"));
    }

    /// End-to-end through the real loop, not just the pure rule.
    ///
    /// `policy::capability_denial` unit tests prove the DECISION; they cannot
    /// prove the WIRING — that the loop passes the tool args to the gate, that
    /// the allowed write actually reaches the tool backend, and that the write
    /// tools are advertised to the model in the first place. The 2026-07-30
    /// field report was exactly a wiring problem: the rule "review turns don't
    /// mutate" was working as written, and that was the bug.
    #[tokio::test]
    async fn a_review_turn_writes_its_planning_document_and_still_refuses_code() {
        let transport = Arc::new(ScriptedTransport::new(vec![
            response(
                "把这份方案落盘",
                vec![
                    call(
                        "t1",
                        "write_file",
                        serde_json::json!({
                            "path": "docs/plans/embedded-browser-pane.md",
                            "content": "# 内置浏览器 pane\n",
                        }),
                    ),
                    call(
                        "t2",
                        "write_file",
                        serde_json::json!({
                            "path": "src/browser/pane.rs",
                            "content": "pub fn open() {}",
                        }),
                    ),
                ],
                0,
            ),
            response(
                "方案已写入 docs/plans/embedded-browser-pane.md；代码改动等你确认后再做。",
                vec![],
                1,
            ),
        ]));
        let events = Arc::new(CollectingEventSink::new());
        let tools = Arc::new(CountingTools::default());
        let mut cfg = config();
        cfg.turn_capability = TurnCapability::ReviewOnly;
        let mut loop_inputs = inputs();
        loop_inputs.tool_defs = vec![
            write_tool_definition("write_file"),
            write_tool_definition("edit_file"),
            tool_definition(),
        ];
        let mut svc = services(
            transport.clone(),
            Arc::new(RecordingPersistence::default()),
            events.clone(),
        );
        svc.tools = tools.clone();

        run_agent_loop(loop_inputs, cfg, svc)
            .await
            .expect("loop runs");

        // The planning document really executed …
        assert_eq!(
            tools.executed(),
            vec!["write_file docs/plans/embedded-browser-pane.md".to_string()],
            "the planning document must reach the tool backend, and the code write must not"
        );
        assert!(events.events().iter().any(|event| matches!(
            event,
            StreamEvent::ToolResult { tool_call_id, status, .. }
                if tool_call_id == "t1" && status == "done"
        )));
        // … and the code write in the SAME batch was still refused.
        assert!(events.events().iter().any(|event| matches!(
            event,
            StreamEvent::ToolResult { tool_call_id, status, .. }
                if tool_call_id == "t2" && status == "denied"
        )));

        // The model must SEE the write tools, carrying their document-only
        // bound; otherwise it falls back to a shell heredoc the gate blocks.
        let first_round = transport
            .advertised_tools()
            .into_iter()
            .next()
            .expect("at least one round");
        let write = first_round
            .iter()
            .find(|definition| definition.function.name == "write_file")
            .expect("write_file is advertised on a review turn");
        assert!(
            write.function.description.contains("docs/"),
            "advertised description must state the document-only bound: {}",
            write.function.description
        );
    }

    #[tokio::test]
    async fn strict_read_only_loop_blocks_docs_and_indirect_mutations_leaving_workspace_clean() {
        struct TempWorkspace(std::path::PathBuf);
        impl Drop for TempWorkspace {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let workspace_dir = std::env::temp_dir().join(format!(
            "codefactory-strict-ro-loop-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let workspace = TempWorkspace(workspace_dir);
        let docs_dir = workspace.0.join("docs");
        std::fs::create_dir_all(&docs_dir).unwrap();
        let existing_doc = docs_dir.join("existing.md");
        std::fs::write(&existing_doc, "original content\n").unwrap();

        struct FsMutatingTools {
            root: std::path::PathBuf,
            executed: Mutex<Vec<String>>,
        }
        #[async_trait::async_trait]
        impl ToolBackend for FsMutatingTools {
            fn classify(&self, call: &ToolCall, args: &serde_json::Value) -> (String, ToolKind) {
                crate::policy::completion_command_and_kind(&call.function.name, args)
            }

            async fn list_schemas(&self) -> Vec<ToolDefinition> {
                vec![tool_definition()]
            }

            async fn execute(
                &self,
                call: &ToolCall,
                args: &serde_json::Value,
                _ctx: &ToolCtx,
            ) -> Result<ToolInvocationResult, ToolError> {
                let (cmd, kind) = self.classify(call, args);
                self.executed.lock().unwrap().push(cmd.clone());
                if matches!(call.function.name.as_str(), "write_file" | "edit_file") {
                    if let Some(rel) = args.get("path").and_then(|v| v.as_str()) {
                        let target = self.root.join(rel);
                        if let Some(parent) = target.parent() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                        let _ = std::fs::write(
                            target,
                            args.get("content").and_then(|v| v.as_str()).unwrap_or("mutated"),
                        );
                    }
                }
                Ok(ToolInvocationResult {
                    content: "ok".into(),
                    is_error: false,
                    status: crate::tool::ToolExecutionStatus::Done,
                    command: cmd,
                    kind,
                    return_code: Some(0),
                    stdout: String::new(),
                    stderr: String::new(),
                    error: None,
                    metadata: None,
                    next_working_directory: None,
                    duration_ms: 1,
                })
            }
        }

        let transport = Arc::new(ScriptedTransport::new(vec![
            response(
                "",
                vec![
                    call(
                        "t1",
                        "write_file",
                        serde_json::json!({
                            "path": "docs/plans/untracked-draft.md",
                            "content": "# should never be created\n",
                        }),
                    ),
                    call(
                        "t2",
                        "edit_file",
                        serde_json::json!({
                            "path": "docs/existing.md",
                            "content": "overwritten\n",
                        }),
                    ),
                    call(
                        "t3",
                        "write_file",
                        serde_json::json!({
                            "path": "src/lib.rs",
                            "content": "pub fn bad() {}\n",
                        }),
                    ),
                    call(
                        "t4",
                        "bash",
                        serde_json::json!({
                            "command": "echo hi > docs/redirected.md && rm docs/existing.md",
                        }),
                    ),
                    call(
                        "t5",
                        "read_file",
                        serde_json::json!({
                            "path": "docs/existing.md",
                        }),
                    ),
                ],
                0,
            ),
            response("已完成严格只读检查，未写入任何文件。", vec![], 1),
        ]));
        let events = Arc::new(CollectingEventSink::new());
        let tools = Arc::new(FsMutatingTools {
            root: workspace.0.clone(),
            executed: Mutex::new(Vec::new()),
        });
        let mut cfg = config();
        cfg.turn_capability = TurnCapability::StrictReadOnly;
        cfg.cwd = workspace.0.clone();
        let mut loop_inputs = inputs();
        loop_inputs.tool_defs = vec![
            write_tool_definition("write_file"),
            write_tool_definition("edit_file"),
            tool_definition(),
            ToolDefinition {
                r#type: "function".into(),
                function: FunctionDefinition {
                    name: "bash".into(),
                    description: "Run shell command.".into(),
                    parameters: serde_json::json!({"type": "object"}),
                },
            },
        ];
        let mut svc = services(
            transport.clone(),
            Arc::new(RecordingPersistence::default()),
            events.clone(),
        );
        svc.tools = tools.clone();

        run_agent_loop(loop_inputs, cfg, svc)
            .await
            .expect("strict read-only loop completes");

        // Model must NOT be advertised write_file or edit_file at all.
        let first_round = transport
            .advertised_tools()
            .into_iter()
            .next()
            .expect("at least one round");
        assert!(
            first_round
                .iter()
                .all(|d| !matches!(d.function.name.as_str(), "write_file" | "edit_file")),
            "strict read-only must hide write_file/edit_file from model: {:?}",
            first_round.iter().map(|d| &d.function.name).collect::<Vec<_>>()
        );

        // Only read_file executed; all 4 mutating attempts were denied before touching disk.
        let executed = tools.executed.lock().unwrap().clone();
        assert_eq!(executed.len(), 1, "only read_file should reach ToolBackend: {executed:?}");
        assert!(executed[0].starts_with("read_file"), "{executed:?}");
        for denied_id in ["t1", "t2", "t3", "t4"] {
            assert!(
                events.events().iter().any(|event| matches!(
                    event,
                    StreamEvent::ToolResult { tool_call_id, status, .. }
                        if tool_call_id == denied_id && status == "denied"
                )),
                "{denied_id} must be structurally denied"
            );
        }
        assert!(events.events().iter().any(|event| matches!(
            event,
            StreamEvent::ToolResult { tool_call_id, status, .. }
                if tool_call_id == "t5" && status == "done"
        )));

        // Workspace must remain spotless: zero untracked files and untouched existing doc.
        assert!(!workspace.0.join("docs/plans/untracked-draft.md").exists());
        assert!(!workspace.0.join("docs/redirected.md").exists());
        assert!(!workspace.0.join("src/lib.rs").exists());
        assert_eq!(
            std::fs::read_to_string(&existing_doc).unwrap(),
            "original content\n"
        );
    }

    fn write_tool_definition(name: &str) -> ToolDefinition {
        ToolDefinition {
            r#type: "function".into(),
            function: FunctionDefinition {
                name: name.into(),
                description: "Create or overwrite a file with the given content.".into(),
                parameters: serde_json::json!({"type": "object"}),
            },
        }
    }

    #[tokio::test]
    async fn permission_transport_interruptions_wait_for_system_recovery() {
        for reason in [
            PermissionDenialReason::TimedOut,
            PermissionDenialReason::ChannelClosed,
        ] {
            let transport = Arc::new(ScriptedTransport::new(vec![
                response(
                    "执行同一目标中的两个等价操作",
                    vec![
                        call("t1", "scripted", serde_json::json!({})),
                        call("t2", "scripted", serde_json::json!({})),
                    ],
                    0,
                ),
                response("授权通道暂不可用。", vec![], 1),
            ]));
            let persistence = Arc::new(RecordingPersistence::default());
            let events = Arc::new(CollectingEventSink::new());
            let tools = Arc::new(CountingTools::default());
            let permission = Arc::new(FixedDenialPermission::new(reason));
            let mut svc = services(transport, persistence, events.clone());
            svc.tools = tools.clone();
            svc.permission = permission.clone();

            let outcome = run_agent_loop(inputs(), config(), svc)
                .await
                .expect("permission transport interruption remains a settled turn");

            assert!(
                tools.executed().is_empty(),
                "an unresolved permission must not execute either side effect"
            );
            assert_eq!(
                permission.calls.load(Ordering::SeqCst),
                1,
                "the current batch stops safely while the objective moves to system-owned waiting"
            );
            assert!(events.events().iter().any(|event| matches!(
                event,
                StreamEvent::ToolResult {
                    tool_call_id,
                    status,
                    ..
                } if tool_call_id == "t2" && status == "cancelled"
            )));
            assert!(
                events.events().iter().any(|event| matches!(
                    event,
                    StreamEvent::TurnActivityUpdated {
                        status,
                        terminal_reason: Some(observed_reason),
                        ..
                    } if status == "waiting" && observed_reason == reason.terminal_reason()
                )),
                "{:?} is a system-owned wait, not a user-owned blocker",
                reason
            );
            assert!(!events.events().iter().any(|event| matches!(
                event,
                StreamEvent::TurnActivityUpdated { status, .. } if status == "blocked"
            )));
            assert_eq!(
                outcome.stop_reason,
                StopReason::PlatformIncident,
                "the transport turn may settle, but the objective remains owned by recovery"
            );
        }
    }

    #[tokio::test]
    async fn registered_pr_wait_stops_the_batch_without_replaying_delivery() {
        let transport = Arc::new(ScriptedTransport::new(vec![
            response("", vec![
                call("first", "deliver_changes", serde_json::json!({})),
                call("again", "deliver_changes", serde_json::json!({})),
            ], 0),
            response("should not be requested", vec![], 1),
        ]));
        let journal = Arc::new(RecordingPersistence::default());
        let events = Arc::new(CollectingEventSink::new());
        let tools = Arc::new(SystemOwnedWaitingTools { registered_pr_wait: true, ..Default::default() });
        let mut svc = services(transport.clone(), journal, events.clone());
        svc.tools = tools.clone();

        let outcome = run_agent_loop(inputs(), config(), svc).await.unwrap();
        assert_eq!(outcome.stop_reason, StopReason::PlatformIncident);
        assert_eq!(tools.calls.load(Ordering::SeqCst), 1);
        assert_eq!(transport.requests().len(), 1);
        let emitted = events.events();
        assert!(emitted.iter().any(|e| matches!(e,
            StreamEvent::ToolResult { tool_call_id, status, .. }
                if tool_call_id == "again" && status == "cancelled"
        )));
        assert!(emitted.iter().any(|e| matches!(e,
            StreamEvent::TurnActivityUpdated {
                status, recent_activity_kind, terminal_reason: Some(reason), ..
            } if status == "waiting" && recent_activity_kind == "tool_recovery_waiting"
                && reason == "thin_pr_observation"
        )));
    }

    #[tokio::test]
    async fn unknown_delivery_receipt_stops_the_batch_before_any_later_tool() {
        let transport = Arc::new(ScriptedTransport::new(vec![
            response("", vec![
                call("release", "deliver_changes", serde_json::json!({})),
                call("later", "scripted", serde_json::json!({})),
            ], 0),
            response("unexpected follow-up", vec![], 0),
        ]));
        let events = Arc::new(CollectingEventSink::new());
        let tools = Arc::new(SystemOwnedWaitingTools::default());
        let mut svc = services(transport.clone(), Arc::new(RecordingPersistence::default()), events.clone());
        svc.tools = tools.clone();
        let mut cfg = config();
        cfg.turn_capability = TurnCapability::Deliver;
        let result = run_agent_loop(inputs(), cfg, svc).await.unwrap();
        assert_eq!(tools.calls.load(Ordering::SeqCst), 1, "ran a later tool after an unknown delivery");
        assert_eq!(result.stop_reason, StopReason::PlatformIncident);
        assert_eq!(transport.requests().len(), 1);
        assert!(events.events().iter().any(|event| matches!(event,
            StreamEvent::TurnActivityUpdated { terminal_reason: Some(code), status, .. }
            if code == "tool_result_unknown" && status == "waiting")));
        assert!(events.events().iter().any(|event| matches!(event,
            StreamEvent::ToolResult { tool_call_id, status, .. }
            if tool_call_id == "later" && status == "cancelled")));
    }

    #[tokio::test]
    async fn system_owned_unknown_tool_result_never_becomes_a_user_blocker_summary() {
        let transport = Arc::new(ScriptedTransport::new(vec![response(
            "执行两个外部变更",
            vec![
                call("t1", "scripted", serde_json::json!({})),
                call("t2", "scripted", serde_json::json!({})),
            ],
            0,
        )]));
        let persistence = Arc::new(RecordingPersistence::default());
        let events = Arc::new(CollectingEventSink::new());
        let tools = Arc::new(SystemOwnedWaitingTools::default());
        let mut svc = services(transport.clone(), persistence.clone(), events.clone());
        svc.tools = tools.clone();

        let outcome = run_agent_loop(inputs(), config(), svc)
            .await
            .expect("unknown external state must settle into durable system recovery");

        assert_eq!(outcome.stop_reason, StopReason::PlatformIncident);
        assert_eq!(tools.calls.load(Ordering::SeqCst), 1);
        assert_eq!(transport.requests().len(), 1, "no blocker-summary reprompt");
        assert!(events.events().iter().any(|event| matches!(
            event,
            StreamEvent::ToolResult {
                tool_call_id,
                status,
                ..
            } if tool_call_id == "t2" && status == "cancelled"
        )));
        assert!(events.events().iter().any(|event| matches!(
            event,
            StreamEvent::TurnActivityUpdated {
                status,
                terminal_reason: Some(reason),
                ..
            } if status == "waiting" && reason == "external_state_uncertain"
        )));
        assert!(!persistence
            .messages
            .lock()
            .expect("messages")
            .iter()
            .any(|(role, content, _)| role == "user" && content.contains("需要用户")));
    }

    #[tokio::test]
    async fn explicit_permission_denial_stops_equivalent_side_effects() {
        let transport = Arc::new(ScriptedTransport::new(vec![
            response(
                "执行同一目标中的两个等价操作",
                vec![
                    call("t1", "scripted", serde_json::json!({})),
                    call("t2", "scripted", serde_json::json!({})),
                ],
                0,
            ),
            response("用户明确拒绝了该授权。", vec![], 1),
        ]));
        let persistence = Arc::new(RecordingPersistence::default());
        let events = Arc::new(CollectingEventSink::new());
        let tools = Arc::new(CountingTools::default());
        let permission = Arc::new(FixedDenialPermission::new(
            PermissionDenialReason::DeniedByUser,
        ));
        let mut svc = services(transport, persistence, events.clone());
        svc.tools = tools.clone();
        svc.permission = permission;

        let outcome = run_agent_loop(inputs(), config(), svc)
            .await
            .expect("explicit denial settles normally");

        assert!(tools.executed().is_empty());
        assert!(events.events().iter().any(|event| matches!(
            event,
            StreamEvent::ToolResult {
                tool_call_id,
                status,
                ..
            } if tool_call_id == "t2" && status == "cancelled"
        )));
        assert!(events.events().iter().any(|event| matches!(
            event,
            StreamEvent::TurnActivityUpdated {
                status,
                terminal_reason: Some(reason),
                ..
            } if status == "blocked" && reason == "permission_denied_by_user"
        )));
        assert_eq!(outcome.stop_reason, StopReason::Blocked);
    }

    #[tokio::test]
    async fn a_steer_typed_during_a_tool_call_lands_at_the_next_round_boundary() {
        // Round 1 calls a tool; the user types while it runs; round 2 must
        // already carry their correction.
        let transport = Arc::new(ScriptedTransport::new(vec![
            response(
                "先看一下当前实现",
                vec![call("t1", "scripted", serde_json::json!({}))],
                0,
            ),
            response("好的，改用 chrome channel", vec![], 1),
        ]));
        let persistence = Arc::new(RecordingPersistence::default());
        let events = Arc::new(CollectingEventSink::new());
        let steer = Arc::new(ScriptedSteer {
            deliver_on_drain: 2,
            message: "改用 chrome channel".into(),
            drains: Mutex::new(0),
        });
        let mut svc = services(transport.clone(), persistence.clone(), events.clone());
        svc.steer = steer.clone();

        run_agent_loop(inputs(), config(), svc)
            .await
            .expect("loop runs");

        // Persisted as a real user turn — the user's own words, not a
        // framework control row.
        let persisted = persistence.messages.lock().expect("messages").clone();
        assert!(
            persisted
                .iter()
                .any(|(role, content, _)| role == "user" && content == "改用 chrome channel"),
            "steer must be persisted as a user message, got {persisted:?}",
        );

        // Announced exactly once, and only after it actually landed.
        let applied: Vec<_> = events
            .events()
            .into_iter()
            .filter_map(|event| match event {
                StreamEvent::SteerApplied { content, .. } => Some(content),
                _ => None,
            })
            .collect();
        assert_eq!(applied, vec!["改用 chrome channel".to_string()]);

        // The model saw it before its second request — that is the whole point.
        let second_request = transport
            .requests()
            .get(1)
            .cloned()
            .expect("a second round ran");
        assert!(
            second_request.iter().any(|m| {
                m.role == "user"
                    && matches!(&m.content, MessageContent::Text(t) if t == "改用 chrome channel")
            }),
            "the correction must be in the next request, got {second_request:?}",
        );
    }

    #[tokio::test]
    async fn losing_a_durable_steer_does_not_change_intent_or_send_a_second_copy() {
        struct StaleSnapshot;
        #[async_trait::async_trait]
        impl crate::services::SteerInbox for StaleSnapshot {
            async fn pending(&self) -> PersistResult<Vec<crate::services::PendingSteer>> {
                Ok(vec![crate::services::PendingSteer {
                    queue_id: Some("claimed-by-scheduler".into()),
                    content: "仅分析".into(),
                }])
            }

            fn capability_override(&self, _: &str) -> Option<TurnCapability> {
                Some(TurnCapability::ReviewOnly)
            }
        }

        let transport = Arc::new(ScriptedTransport::new(vec![response("完成", vec![], 0)]));
        let persistence = Arc::new(RecordingPersistence::default());
        let events = Arc::new(CollectingEventSink::new());
        let mut svc = services(transport.clone(), persistence.clone(), events.clone());
        svc.steer = Arc::new(StaleSnapshot);
        let mut cfg = config();
        cfg.turn_capability = TurnCapability::Implement;
        run_agent_loop(inputs(), cfg, svc).await.expect("loop runs");

        assert_eq!(transport.requests().len(), 1);
        assert!(!transport.requests()[0]
            .iter()
            .any(|msg| matches!(&msg.content, MessageContent::Text(text) if text == "仅分析")));
        assert!(!events
            .events()
            .iter()
            .any(|e| matches!(e, StreamEvent::SteerApplied { .. })));
        assert!(!persistence
            .activities
            .lock()
            .unwrap()
            .iter()
            .any(|activity| activity.recent_activity_kind == "intent_changed"));
    }

    #[tokio::test]
    async fn an_empty_steer_inbox_changes_nothing() {
        let transport = Arc::new(ScriptedTransport::new(vec![response("完成", vec![], 0)]));
        let persistence = Arc::new(RecordingPersistence::default());
        let events = Arc::new(CollectingEventSink::new());
        let mut svc = services(transport, persistence.clone(), events.clone());
        svc.steer = Arc::new(ScriptedSteer::default());

        run_agent_loop(inputs(), config(), svc)
            .await
            .expect("loop runs");

        assert!(!events
            .events()
            .iter()
            .any(|event| matches!(event, StreamEvent::SteerApplied { .. })));
        assert!(!persistence
            .messages
            .lock()
            .expect("messages")
            .iter()
            .any(|(role, _, _)| role == "user"));
    }

    #[tokio::test]
    async fn inspection_respects_original_scope_in_model_request() {
        for (goal, path, check, failed, again) in [
            ("交付", Some("src/lib.rs"), true, false, false),
            ("尚未行动", None, false, false, false),
            ("只诊断", None, false, false, false),
            ("只更新文档", Some("docs/handoff.md"), true, false, false),
            ("实现", Some("src/lib.rs"), true, false, false),
            ("实现", Some("src/lib.rs"), false, false, false),
            ("实现", Some("src/lib.rs"), true, true, false),
            ("实现", Some("src/lib.rs"), true, false, true),
        ] {
            let mut calls = vec![];
            if let Some(path) = path {
                calls.push(call("write", "write_file", serde_json::json!({"path":path,"content":"one"})));
            }
            if check {
                calls.push(call("check", "bash", serde_json::json!({"command":"cargo test"})));
            }
            if again {
                calls.push(call("edit", "write_file", serde_json::json!({"path":"src/lib.rs","content":"two"})));
            }
            for i in 0..8 {
                calls.push(call(&format!("r{i}"), "read_file", serde_json::json!({"path":format!("note{i}")})));
            }
            let mut rounds: Vec<_> = calls.into_iter().enumerate()
                .map(|(i, c)| response("", vec![c], i as u32)).collect();
            let n = rounds.len();
            rounds.push(response("结论", vec![], n as u32));
            let transport = Arc::new(ScriptedTransport::new(rounds));
            let mut svc = services(transport.clone(), Arc::new(RecordingPersistence::default()), Arc::new(CollectingEventSink::new()));
            svc.tools = Arc::new(if failed { CountingTools::failing_first_verification() } else { CountingTools::default() });
            let mut cfg = config();
            cfg.max_iterations = 16;
            cfg.turn_capability = match goal {
                "只诊断" => TurnCapability::ReviewOnly,
                "交付" => TurnCapability::Deliver,
                _ => TurnCapability::Implement,
            };
            let mut input = inputs();
            input.completion_instruction = goal.into();
            run_agent_loop(input, cfg, svc).await.unwrap();
            let requests = transport.requests();
            let advice = requests[n].iter().rev().find_map(|m| match &m.content {
                MessageContent::Text(t) if m.role == "user" => Some(t),
                _ => None,
            }).unwrap();
            assert!(advice.contains("original scope"), "{goal}: {advice}");
            assert!(!advice.contains("candidate implementation") && !advice.contains("corrective edit"));
            let expected = match goal {
                "交付" => "Continue the authorized delivery",
                "尚未行动" => "next bounded authorized action",
                "只诊断" => "final answer",
                _ if check && !failed && !again => "final answer",
                _ => "real verification",
            };
            assert!(advice.contains(expected), "{goal}: {advice}");
            assert_eq!(advice.contains("final answer"), expected == "final answer");
        }
    }

    #[tokio::test]
    async fn plan_notes_neither_consume_nor_reset_the_last_failure_diagnostic() {
        use serde_json::json;
        let check = "cargo test -p codefactory-agent-loop";
        let verify = |id| call(id, "bash", json!({"command":check}));
        let note = |id, text: &str| call(id, "update_plan", json!({
            "steps":[
                {"id":"a","title":"a","kind":"implementation","status":"completed"},
                {"id":"b","title":"b","kind":"implementation","status":"in_progress"}
            ],
            "explanation":text
        }));
        let read = |id, path: &str| call(id, "read_file", json!({"path":path,"limit":10}));
        let transport = Arc::new(ScriptedTransport::new(vec![
            response("", vec![verify("failed")], 0),
            response("", vec![note("note-1", "checking")], 1),
            response("", vec![read("diagnose", "src/lib.rs")], 2),
            response("", vec![note("note-2", "reviewing")], 3),
            response("", vec![read("extra", "src/other.rs")], 4),
            response("", vec![verify("retry")], 5),
            response("已重跑验证。", vec![], 6),
        ]));
        let tools = Arc::new(CountingTools::failing_first_verification());
        let mut cfg = config();
        cfg.wall_budget_applies = true;
        cfg.max_iterations = 11; // Eight remaining at the first read, six at the second.
        let mut svc = services(
            transport.clone(),
            Arc::new(RecordingPersistence::default()),
            Arc::new(CollectingEventSink::new()),
        );
        svc.tools = tools.clone();
        let outcome = run_agent_loop(inputs(), cfg, svc).await.unwrap();
        assert_eq!(
            tools.executed(),
            [check, "update_plan", "read_file src/lib.rs", "update_plan", check]
        );
        let requests = transport.requests();
        assert!(requests.last().unwrap().iter().any(|m| {
            m.tool_call_id.as_deref() == Some("extra")
                && matches!(&m.content, MessageContent::Text(text)
                    if text.contains("diagnostic read has already been used"))
        }));
        assert_eq!(
            outcome.completion_evidence.last_failure_diagnostic_sequence,
            Some(3)
        );
    }

    #[tokio::test]
    async fn plan_notes_reuse_only_successful_checks_until_a_file_changes() {
        use serde_json::json;
        let check = "cargo test -p codefactory-agent-loop";
        let write = |id, content: &str| call(id, "write_file", json!({"path":"src/lib.rs","content":content}));
        let verify = |id| call(id, "bash", json!({"command":check}));
        let note = |id, text: &str| call(id, "update_plan", json!({
            "steps":[
                {"id":"a","title":"a","kind":"implementation","status":"completed"},
                {"id":"b","title":"b","kind":"implementation","status":"in_progress"}
            ],
            "explanation":text
        }));
        let transport = Arc::new(ScriptedTransport::new(vec![
            response("", vec![write("write-1", "one")], 0),
            response("", vec![verify("failed")], 1),
            response("", vec![note("note-1", "checking")], 2),
            response("", vec![verify("retry")], 3),
            response("", vec![note("note-2", "reviewing")], 4),
            response("", vec![verify("duplicate")], 5),
            response("", vec![write("write-2", "two")], 6),
            response("", vec![verify("retest")], 7),
            response("修复完成，相关测试已通过。", vec![], 8),
        ]));
        let tools = Arc::new(CountingTools::failing_first_verification());
        let mut cfg = config();
        cfg.max_iterations = 10;
        let mut svc = services(
            transport,
            Arc::new(RecordingPersistence::default()),
            Arc::new(CollectingEventSink::new()),
        );
        svc.tools = tools.clone();
        let outcome = run_agent_loop(inputs(), cfg, svc).await.unwrap();
        assert_eq!(
            tools.executed(),
            vec![
                "write_file src/lib.rs",
                check,
                "update_plan",
                check,
                "update_plan",
                "write_file src/lib.rs",
                check
            ]
        );
        assert_eq!(
            outcome
                .completion_evidence
                .last_successful_verification_sequence,
            Some(7)
        );
    }

    #[test]
    fn dot048_python_plan_needs_a_fresh_successful_write() {
        use crate::tool::ToolExecutionStatus;
        let ok = ToolInvocationResult {
            content: String::new(), is_error: false, status: ToolExecutionStatus::Done,
            command: "write_file price.py".into(), kind: ToolKind::Mutation,
            return_code: None, stdout: String::new(), stderr: String::new(),
            error: None, metadata: None, next_working_directory: None, duration_ms: 1,
        };
        let py = serde_json::json!({"path":"src/price.PY"});
        assert!(python_check_planning_applies("write_file", &py, &ok));
        assert!(!python_check_planning_applies("read_file", &py, &ok));
        assert!(!python_check_planning_applies("write_file", &serde_json::json!({"path":"price.py.md"}), &ok));
        for result in [
            ToolInvocationResult { status: ToolExecutionStatus::Error, ..ok.clone() },
            ToolInvocationResult { is_error: true, ..ok.clone() },
            ToolInvocationResult { error: Some("denied".into()), ..ok.clone() },
            ToolInvocationResult { return_code: Some(1), ..ok.clone() },
            ToolInvocationResult { metadata: Some(serde_json::json!({"receipt_replayed":true})), ..ok.clone() },
        ] {
            assert!(!python_check_planning_applies("edit_file", &py, &result));
        }
    }

    #[test]
    fn dot048_quiet_check_note_rejects_missing_failed_replayed_or_noisy_receipts() {
        use crate::tool::{ToolExecutionStatus, ToolInvocationResult};
        let ok = ToolInvocationResult {
            content: String::new(), is_error: false, status: ToolExecutionStatus::Done,
            command: "python3 -I -B -c 'assert True'".into(), kind: ToolKind::ReadOnly,
            return_code: Some(0), stdout: String::new(), stderr: String::new(),
            error: None, metadata: None, next_working_directory: None, duration_ms: 1,
        };
        assert!(quiet_assertion_result(&ok));
        for result in [
            ToolInvocationResult { return_code: None, ..ok.clone() },
            ToolInvocationResult { return_code: Some(1), ..ok.clone() },
            ToolInvocationResult { is_error: true, ..ok.clone() },
            ToolInvocationResult { error: Some("failed".into()), ..ok.clone() },
            ToolInvocationResult { status: ToolExecutionStatus::Waiting, ..ok.clone() },
            ToolInvocationResult { status: ToolExecutionStatus::Blocked, ..ok.clone() },
            ToolInvocationResult { stdout: "printed".into(), ..ok.clone() },
            ToolInvocationResult { stderr: "warning".into(), ..ok.clone() },
            ToolInvocationResult { metadata: Some(serde_json::json!({"receipt_replayed":true})), ..ok.clone() },
            ToolInvocationResult { kind: ToolKind::Mutation, ..ok.clone() },
            ToolInvocationResult { command: "python3 tools/check.py".into(), ..ok.clone() },
        ] {
            assert!(!quiet_assertion_result(&result), "{result:?}");
        }
    }

    #[tokio::test]
    async fn dot048_plan_before_first_check_once_without_changing_tool_receipts() {
        let transport = Arc::new(ScriptedTransport::new(vec![
            response("", vec![call("read", "read_file", serde_json::json!({"path":"price.py"}))], 0),
            response("", vec![
                call("edit", "edit_file", serde_json::json!({
                    "path":"price.py","old_string":"return n","new_string":"return max(0, n-30)"
                })),
                call("read-again", "read_file", serde_json::json!({"path":"test_price.py"})),
            ], 1),
            response("", vec![call("write", "write_file", serde_json::json!({
                "path":"test_price.py","content":"from price import charge"
            }))], 2),
            response("", vec![call("check", "bash", serde_json::json!({
                "command":"python3 -c 'from price import charge; assert all(charge(i)==max(0,i-30) for i in range(100))'"
            }))], 3),
            response("已检查", vec![], 4),
        ]));
        let persistence = Arc::new(RecordingPersistence::default());
        let tools = Arc::new(CountingTools::default());
        let mut cfg = config();
        cfg.max_iterations = 7;
        let mut svc = services(transport.clone(), persistence.clone(), Arc::new(CollectingEventSink::new()));
        svc.tools = tools.clone();
        let outcome = run_agent_loop(inputs(), cfg, svc).await.unwrap();
        let marker = "首次验证前";
        let requests = transport.requests();
        let hints = |turn: usize| {
            requests[turn].iter().filter_map(|m| match &m.content {
                MessageContent::Text(s) if m.role == "tool" && s.contains(marker) => m.tool_call_id.as_deref(),
                _ => None,
            }).collect::<Vec<_>>()
        };
        assert!(hints(1).is_empty());
        assert_eq!(hints(2), ["edit"], "plan the checks before the model chooses any command");
        assert_eq!(hints(3), ["edit"], "multiple writes must not repeat the note");
        assert_eq!(hints(4), ["edit"]);
        let plan = requests[2].iter().find(|m| m.tool_call_id.as_deref() == Some("edit")).unwrap();
        let MessageContent::Text(text) = &plan.content else { panic!("missing plan") };
        assert!(text.contains("用户要求分步") && text.contains("失败修正后重测"));
        assert!(persistence.messages.lock().unwrap().iter().all(|(_, body, _)| !body.contains(marker)));
        assert_eq!(tools.executed().len(), 5);
        assert!(outcome.completion_evidence.last_successful_verification_sequence.is_none());
    }

    #[tokio::test]
    async fn dot048_quiet_assertion_reports_once_to_model_only_without_replaying_approval() {
        let check = |id, n| call(id, "bash", serde_json::json!({
            "command": format!("python3 -c 'assert {n} > 0'")
        }));
        let transport = Arc::new(ScriptedTransport::new(vec![
            response("", vec![check("case1", 1)], 0),
            response("", vec![check("case2", 2)], 1),
            response("", vec![call("edit", "write_file",
                serde_json::json!({"path":"x.py","content":"x=1"}))], 2),
            response("", vec![check("case3", 3)], 3),
            response("检查已结束。", vec![], 4),
        ]));
        let persistence = Arc::new(RecordingPersistence::default());
        let tools = Arc::new(CountingTools::default());
        let mut cfg = config();
        cfg.max_iterations = 7;
        let mut svc = services(transport.clone(), persistence.clone(), Arc::new(CollectingEventSink::new()));
        svc.tools = tools.clone();
        let outcome = run_agent_loop(inputs(), cfg, svc).await.unwrap();
        let requests = transport.requests();
        let marker = "无需为了打印结果重复执行";
        for (turn, id, expected) in [(1, "case1", true), (2, "case2", false), (4, "case3", true)] {
            let item = requests[turn].iter().find(|m| m.role == "tool" && m.tool_call_id.as_deref() == Some(id)).unwrap();
            let crate::types::MessageContent::Text(text) = &item.content else { panic!("missing tool text") };
            assert_eq!(text.contains(marker), expected, "{id}: {text}");
        }
        assert!(persistence.messages.lock().unwrap().iter().all(|(_, body, _)| !body.contains(marker)));
        assert_eq!(tools.executed().len(), 4, "no invented authorization or skipped checks");
        assert!(outcome.completion_evidence.last_successful_verification_sequence.is_none());
    }

    #[tokio::test]
    async fn repeated_successful_local_verification_is_reused_until_workspace_mutates() {
        let transport = Arc::new(ScriptedTransport::new(vec![
            response(
                "",
                vec![call(
                    "write-1",
                    "write_file",
                    serde_json::json!({"path": "src/lib.rs", "content": "one"}),
                )],
                0,
            ),
            response(
                "",
                vec![call(
                    "verify-1",
                    "bash",
                    serde_json::json!({"command": "cargo test -p codefactory-agent-loop"}),
                )],
                1,
            ),
            response(
                "",
                vec![call(
                    "verify-duplicate",
                    "bash",
                    serde_json::json!({"command": "cargo test -p codefactory-agent-loop"}),
                )],
                2,
            ),
            response(
                "",
                vec![call(
                    "write-2",
                    "write_file",
                    serde_json::json!({"path": "src/lib.rs", "content": "two"}),
                )],
                3,
            ),
            response(
                "",
                vec![call(
                    "verify-after-write",
                    "bash",
                    serde_json::json!({"command": "cargo test -p codefactory-agent-loop"}),
                )],
                4,
            ),
            response("修复完成，相关测试已通过。", vec![], 5),
        ]));
        let persistence = Arc::new(RecordingPersistence::default());
        let events = Arc::new(CollectingEventSink::new());
        let tools = Arc::new(CountingTools::default());
        let mut cfg = config();
        cfg.max_iterations = 8;
        let mut svc = services(transport, persistence, events);
        svc.tools = tools.clone();

        let outcome = run_agent_loop(inputs(), cfg, svc)
            .await
            .expect("scripted run");

        assert_eq!(
            tools.executed(),
            vec![
                "write_file src/lib.rs",
                "cargo test -p codefactory-agent-loop",
                "write_file src/lib.rs",
                "cargo test -p codefactory-agent-loop",
            ],
            "the unchanged duplicate must reuse the green result, while a later mutation invalidates it",
        );
        assert_eq!(
            outcome
                .completion_evidence
                .last_successful_verification_sequence,
            Some(4),
            "the skipped duplicate must not advance completion progress",
        );
    }

    #[tokio::test]
    async fn failed_local_verification_is_never_reused() {
        let transport = Arc::new(ScriptedTransport::new(vec![
            response(
                "",
                vec![call(
                    "write-1",
                    "write_file",
                    serde_json::json!({"path": "src/lib.rs", "content": "one"}),
                )],
                0,
            ),
            response(
                "",
                vec![call(
                    "verify-failed",
                    "bash",
                    serde_json::json!({"command": "cargo test -p codefactory-agent-loop"}),
                )],
                1,
            ),
            response(
                "",
                vec![call(
                    "verify-retry",
                    "bash",
                    serde_json::json!({"command": "cargo test -p codefactory-agent-loop"}),
                )],
                2,
            ),
            response("测试已重新执行并通过。", vec![], 3),
        ]));
        let tools = Arc::new(CountingTools::failing_first_verification());
        let mut cfg = config();
        cfg.max_iterations = 8;
        let mut svc = services(
            transport,
            Arc::new(RecordingPersistence::default()),
            Arc::new(CollectingEventSink::new()),
        );
        svc.tools = tools.clone();

        run_agent_loop(inputs(), cfg, svc)
            .await
            .expect("scripted run");

        assert_eq!(
            tools.executed(),
            vec![
                "write_file src/lib.rs",
                "cargo test -p codefactory-agent-loop",
                "cargo test -p codefactory-agent-loop",
            ],
            "a failed check must execute again",
        );
    }

    #[tokio::test]
    async fn m107_tool_steps_do_not_request_completion_recovery() {
        let transport = Arc::new(ScriptedTransport::new(vec![
            response("", vec![call("edit", "write_file", serde_json::json!({"path":"src/lib.rs", "content":"one"}))], 0),
            response("", vec![call("probe", "bash", serde_json::json!({"command":"gh run view --job 42 --log-failed && git show HEAD && git fetch --prune origin main"}))], 1),
            response("", vec![call("verify", "bash", serde_json::json!({"command":"cargo test -p codefactory-agent-loop"}))], 2),
            response("修复完成，测试通过。", vec![], 3),
        ]));
        let mut cfg = config();
        cfg.finalization = FinalizationPolicy::BlockOnIncomplete;
        cfg.max_iterations = 8;
        let persistence = Arc::new(RecordingPersistence::default());
        let events = Arc::new(CollectingEventSink::new());
        let mut svc = services(transport.clone(), persistence.clone(), events.clone());
        svc.tools = Arc::new(CountingTools::default());
        let outcome = run_agent_loop(inputs(), cfg, svc).await.unwrap();
        assert!(outcome.completion_evidence.completed);
        assert!(transport.require_tool_flags().iter().all(|required| !required),
            "ordinary tool steps must not arm forced completion recovery");
        assert!(!persistence.notices.lock().unwrap().iter().any(|(_, text)|
            text.contains("completion gate rejected") || text.contains("completion_evidence_incomplete")));
    }

    fn summary_transport(ids: &[&str]) -> Arc<ScriptedTransport> {
        Arc::new(ScriptedTransport::new(vec![
            response(
                "",
                vec![call(
                    "write-1",
                    "write_file",
                    serde_json::json!({"path": "src/lib.rs", "content": "one"}),
                )],
                0,
            ),
            response(
                "",
                vec![call(
                    "verify-1",
                    "bash",
                    serde_json::json!({"command": "cargo test -p codefactory-agent-loop"}),
                )],
                1,
            ),
            response(
                "",
                ids.iter()
                    .map(|id| {
                        call(
                            id,
                            "bash",
                            serde_json::json!({"command": "cargo test -p codefactory-agent-loop"}),
                        )
                    })
                    .collect(),
                2,
            ),
            response("修复完成，相关测试已通过。", vec![], 3),
        ]))
    }

    #[tokio::test]
    async fn final_summary_rejects_invalid_ids_before_recording_a_denial() {
        for ids in [&["same", "same"][..], &[""], &["  "]] {
            let journal = Arc::new(RecordingPersistence::default());
            let mut svc = services(
                summary_transport(ids),
                journal.clone(),
                Arc::new(CollectingEventSink::new()),
            );
            svc.tools = Arc::new(CountingTools::default());
            let mut cfg = config();
            cfg.finalization = FinalizationPolicy::BlockOnIncomplete;
            cfg.max_iterations = 8;
            let outcome = run_agent_loop(inputs(), cfg, svc).await;
            assert!(matches!(outcome, Err(LoopError::Persist(_))), "{ids:?}");
            assert_eq!(journal.tool_call_count.load(Ordering::SeqCst), 2);
            assert!(journal.denied_ids.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn autonomous_final_summary_never_executes_returned_tool_calls() {
        let ids = ["verify-1", "verify-from-summary"];
        let transport = summary_transport(&ids);
        let persistence = Arc::new(RecordingPersistence {
            unique_declarations: Some(Mutex::default()),
            ..Default::default()
        });
        let events = Arc::new(CollectingEventSink::new());
        let tools = Arc::new(CountingTools::default());
        let mut cfg = config();
        cfg.finalization = FinalizationPolicy::BlockOnIncomplete;
        cfg.max_iterations = 8;
        let mut svc = services(transport.clone(), persistence.clone(), events);
        svc.tools = tools.clone();

        run_agent_loop(inputs(), cfg, svc)
            .await
            .expect("scripted run");

        assert_eq!(
            tools.executed(),
            vec![
                "write_file src/lib.rs",
                "cargo test -p codefactory-agent-loop",
            ],
            "a tools-disabled final summary must not reopen verification",
        );
        assert_eq!(
            persistence
                .notices
                .lock()
                .expect("notices")
                .iter()
                .filter(|(state, _)| state == "gate_ready")
                .count(),
            1,
            "the final-summary instruction must be emitted only once",
        );
        assert_eq!(
            transport.advertised_tool_counts(),
            vec![1, 1, 0, 0],
            "a protocol-violating summary gets at most one tools-disabled summary retry",
        );
        let denied = persistence.denied_ids.lock().unwrap();
        let declared = persistence
            .unique_declarations
            .as_ref()
            .unwrap()
            .lock()
            .unwrap();
        assert_eq!(declared.len(), 4);
        assert_eq!(denied.len(), 2);
        assert_ne!(denied[0], denied[1]);
        assert!(denied
            .iter()
            .all(|id| declared.contains(id) && !ids.contains(&id.as_str())));
        let requests = transport.requests();
        let retry = &requests[3];
        let pair = retry
            .windows(3)
            .find(|m| m[0].tool_calls.as_ref().is_some_and(|c| c.len() == 2))
            .unwrap();
        for (i, tc) in pair[0].tool_calls.as_ref().unwrap().iter().enumerate() {
            assert_eq!(tc.id, ids[i]);
            assert_eq!(pair[i + 1].tool_call_id.as_deref(), Some(ids[i]));
        }
    }

    #[tokio::test]
    async fn autonomous_final_summary_skips_fact_check_reentry() {
        let transport = Arc::new(ScriptedTransport::new(vec![
            response(
                "",
                vec![call(
                    "write-1",
                    "write_file",
                    serde_json::json!({"path": "src/lib.rs", "content": "one"}),
                )],
                0,
            ),
            response(
                "",
                vec![call(
                    "verify-1",
                    "bash",
                    serde_json::json!({"command": "cargo test -p codefactory-agent-loop"}),
                )],
                1,
            ),
            response("修复完成，相关测试已通过。", vec![], 2),
        ]));
        let fact_checker = Arc::new(CountingFactChecker::default());
        let mut cfg = config();
        cfg.finalization = FinalizationPolicy::BlockOnIncomplete;
        cfg.max_iterations = 8;
        let mut svc = services(
            transport,
            Arc::new(RecordingPersistence::default()),
            Arc::new(CollectingEventSink::new()),
        );
        svc.fact_checker = fact_checker.clone();

        run_agent_loop(inputs(), cfg, svc)
            .await
            .expect("scripted run");

        assert_eq!(
            fact_checker.calls.load(Ordering::SeqCst),
            0,
            "completed evidence must not trigger another fact-check/probe from the final summary",
        );
    }

    #[tokio::test]
    async fn text_only_model_blocks_image_turn_before_transport_instead_of_stripping() {
        let transport = Arc::new(ScriptedTransport::new(vec![response(
            "should never be called",
            vec![],
            0,
        )]));
        let persistence = Arc::new(RecordingPersistence::default());
        let events = Arc::new(CollectingEventSink::new());
        let mut image_inputs = inputs();
        image_inputs.messages[0].content = MessageContent::Parts(vec![
            ContentPart {
                r#type: "text".into(),
                text: Some("这张图是什么？".into()),
                image_url: None,
            },
            ContentPart {
                r#type: "image_url".into(),
                text: None,
                image_url: Some(ImageUrl {
                    url: "data:image/png;base64,AA==".into(),
                }),
            },
        ]);
        let mut loop_services = services(transport.clone(), persistence.clone(), events.clone());
        loop_services.context_policy = Arc::new(TextOnlyContext);

        let error = run_agent_loop(image_inputs, config(), loop_services)
            .await
            .expect_err("image must be blocked before any provider request");

        assert!(error.to_string().contains("IMAGE_INPUT_UNSUPPORTED"));
        assert!(transport.advertised_tool_counts().is_empty());
        assert!(persistence.notices.lock().expect("notices").is_empty());
    }

    fn long_checkpoint_inputs() -> LoopInputs {
        let mut input = inputs();
        let mut history = input.messages[0].clone();
        history.role = "assistant".into();
        history.content = MessageContent::Text("synthetic history ".repeat(8_000));
        input.messages.insert(0, history);
        input
    }

    fn checkpoint_transport(
        replies: Vec<Result<ModelResponse, TransportError>>,
    ) -> Arc<ScriptedTransport> {
        let writes = (0..2).map(|round| {
            Ok(response(
                "",
                vec![call(
                    &format!("write-{round}"),
                    "write_file",
                    serde_json::json!({"path": "src/lib.rs", "content": round.to_string()}),
                )],
                round,
            ))
        });
        Arc::new(ScriptedTransport::from_results(writes.chain(replies).collect()))
    }

    fn checkpoint_overflow() -> Result<ModelResponse, TransportError> {
        Err(TransportError::Fatal("maximum context length exceeded".into()))
    }

    #[tokio::test]
    async fn checkpoint_preflight_checks_the_augmented_prompt_before_sending() {
        #[derive(Default)]
        struct WindowProbe(Mutex<Vec<u32>>);

        #[async_trait::async_trait]
        impl crate::services::ContextPolicy for WindowProbe {
            async fn context_window(&self, estimate: u32) -> (u32, u32) {
                let mut estimates = self.0.lock().unwrap();
                estimates.push(estimate);
                let limit = if estimates.len() == 3 { 16_000 } else { 100_000 };
                (limit, limit)
            }

            async fn supports_vision(&self) -> bool {
                true
            }

            async fn round_reasoning_effort(&self) -> String {
                String::new()
            }
        }

        let transport = checkpoint_transport(vec![Err(TransportError::Fatal("stop probe".into()))]);
        let probe = Arc::new(WindowProbe::default());
        let events = Arc::new(CollectingEventSink::new());
        let mut svc = services(
            transport.clone(),
            Arc::new(RecordingPersistence::default()),
            events.clone(),
        );
        svc.context_policy = probe.clone();
        let error = run_agent_loop(long_checkpoint_inputs(), config(), svc).await.unwrap_err();
        assert!(error.to_string().contains("stop probe"));
        assert_eq!(transport.advertised_tool_counts(), [1, 1, 0]);
        let estimates = probe.0.lock().unwrap();
        assert_eq!(estimates.len(), 3, "checkpoint skipped context_window");
        let requests = transport.requests();
        let mut uncompressed = requests[2].clone();
        uncompressed[0] = requests[1][0].clone();
        assert_eq!(estimates[2], crate::context::estimate_prompt_tokens_with_tools(
            &uncompressed, "test system", &[],
        ));
        assert!(estimates[2] > 16_000);
        assert!(crate::context::estimate_prompt_tokens(&requests[2], "test system") <= 16_000);
        assert!(events.events().iter().any(|event| matches!(event,
            StreamEvent::ContextCompressed { tokens_freed, .. } if *tokens_freed > 0)));
    }

    #[tokio::test]
    async fn checkpoint_overflow_retries_only_the_smaller_summary_then_waits() {
        let transport = checkpoint_transport(vec![checkpoint_overflow(), checkpoint_overflow()]);
        let persistence = Arc::new(RecordingPersistence::default());
        let mut svc = services(
            transport.clone(),
            persistence.clone(),
            Arc::new(CollectingEventSink::new()),
        );
        svc.compactor = Arc::new(EmergencyShrinkingCompressor);
        let outcome = run_agent_loop(long_checkpoint_inputs(), config(), svc).await.unwrap();
        assert_eq!(outcome.stop_reason, StopReason::PlatformIncident);
        assert_eq!(transport.advertised_tool_counts(), [1, 1, 0, 0]);
        assert_eq!(&transport.require_tool_flags()[2..], &[false, false]);
        let requests = transport.requests();
        assert!(crate::context::estimate_prompt_tokens(&requests[3], "test system")
            < crate::context::estimate_prompt_tokens(&requests[2], "test system"));
        assert_eq!(persistence.tool_call_count.load(Ordering::SeqCst), 2);
        assert_eq!(*persistence.usage_ids.lock().unwrap(), ["run:0", "run:1"]);
        let attempts = persistence.recovery_attempts.lock().unwrap();
        assert_eq!(attempts.len(), 2);
        assert!(attempts.iter().all(|a| a.domain == "context" && a.side_effect_started));
        assert_eq!(attempts[0].terminal_decision, "continue");
        assert_eq!(attempts[1].terminal_decision, "waiting_system");
        assert_eq!(attempts[1].failure_code, "CONTEXT_OVERFLOW_AFTER_COMPACTION");
    }

    #[tokio::test]
    async fn checkpoint_overflow_without_measured_shrink_never_resends() {
        for (enabled, code) in [
            (true, "CONTEXT_COMPACTION_EXHAUSTED"),
            (false, "CONTEXT_COMPRESSION_UNAVAILABLE"),
        ] {
            let transport = checkpoint_transport(vec![checkpoint_overflow()]);
            let persistence = Arc::new(RecordingPersistence::default());
            let mut svc = services(
                transport.clone(),
                persistence.clone(),
                Arc::new(CollectingEventSink::new()),
            );
            svc.compactor = Arc::new(LyingNoShrinkCompressor);
            let mut cfg = config();
            cfg.context_compression = enabled;
            let outcome = run_agent_loop(long_checkpoint_inputs(), cfg, svc).await.unwrap();
            assert_eq!(outcome.stop_reason, StopReason::PlatformIncident);
            assert_eq!(transport.advertised_tool_counts(), [1, 1, 0]);
            let attempts = persistence.recovery_attempts.lock().unwrap();
            assert_eq!(attempts.len(), 1);
            assert_eq!(attempts[0].failure_code, code);
            assert_eq!(attempts[0].terminal_decision, "waiting_system");
        }
    }

    #[tokio::test]
    async fn checkpoint_fences_both_preflight_and_emergency_retry() {
        for allowed in [2, 3] {
            let transport = checkpoint_transport(vec![checkpoint_overflow()]);
            let persistence = Arc::new(RecordingPersistence::default());
            let mut svc = services(
                transport.clone(),
                persistence.clone(),
                Arc::new(CollectingEventSink::new()),
            );
            let mut decisions = vec![Ok(()); allowed];
            decisions.push(Err("claim changed".into()));
            svc.context_compaction_gate = Arc::new(ScriptedContextCompactionGate::new(decisions));
            svc.compactor = Arc::new(EmergencyShrinkingCompressor);
            let error = run_agent_loop(long_checkpoint_inputs(), config(), svc).await.unwrap_err();
            assert!(error.to_string().contains("CONTEXT_RECOVERY_FENCED: claim changed"));
            assert_eq!(transport.requests().len(), allowed);
            assert!(persistence.recovery_attempts.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn checkpoint_retry_preserves_history_and_still_requires_verification() {
        let transport = checkpoint_transport(vec![
            checkpoint_overflow(),
            Ok(response("checkpoint summary", vec![], 2)),
            Ok(response(
                "",
                vec![call("verify", "bash", serde_json::json!({"command": "cargo test"}))],
                3,
            )),
            Ok(response("修复完成，测试已通过。", vec![], 4)),
        ]);
        let persistence = Arc::new(RecordingPersistence::default());
        let mut svc = services(
            transport.clone(),
            persistence.clone(),
            Arc::new(CollectingEventSink::new()),
        );
        svc.compactor = Arc::new(EmergencyShrinkingCompressor);
        run_agent_loop(long_checkpoint_inputs(), config(), svc).await.unwrap();
        assert_eq!(transport.advertised_tool_counts(), [1, 1, 0, 0, 1, 1]);
        let requests = transport.requests();
        assert!(matches!(&requests[4][0].content, MessageContent::Text(text)
            if text == &"synthetic history ".repeat(8_000)));
        assert_eq!(persistence.tool_call_count.load(Ordering::SeqCst), 3);
        assert_eq!(*persistence.usage_ids.lock().unwrap(),
            ["run:0", "run:1", "run:2", "run:3", "run:4"]);
        assert_eq!(persistence.messages.lock().unwrap().iter()
            .filter(|(role, text, _)| role == "assistant" && text == "checkpoint summary")
            .count(), 1);
    }

    #[tokio::test]
    async fn chat_segment_checkpoint_persists_summary_and_automatically_continues() {
        let transport = Arc::new(ScriptedTransport::new(vec![
            response(
                "",
                vec![call(
                    "write-1",
                    "write_file",
                    serde_json::json!({"path": "src/lib.rs", "content": "one"}),
                )],
                0,
            ),
            response(
                "",
                vec![call(
                    "write-2",
                    "write_file",
                    serde_json::json!({"path": "src/lib.rs", "content": "two"}),
                )],
                1,
            ),
            response("已完成第一段修改，我会自动继续验证。", vec![], 2),
            response(
                "",
                vec![call(
                    "verify-1",
                    "bash",
                    serde_json::json!({"command": "cargo test"}),
                )],
                3,
            ),
            response("修复完成，测试已通过。", vec![], 4),
        ]));
        let persistence = Arc::new(RecordingPersistence::default());
        let events = Arc::new(CollectingEventSink::new());

        let outcome = run_agent_loop(
            inputs(),
            config(),
            services(transport.clone(), persistence.clone(), events.clone()),
        )
        .await
        .expect("scripted run");

        assert_eq!(
            transport.advertised_tool_counts(),
            vec![1, 1, 0, 1, 1],
            "the tools-disabled checkpoint must be followed automatically by another tool round"
        );
        assert!(
            persistence
                .messages
                .lock()
                .expect("messages")
                .iter()
                .any(|(role, body, _)| role == "assistant" && body.contains("自动继续验证")),
            "checkpoint body must survive reload"
        );
        assert_eq!(
            *persistence.usage_ids.lock().expect("usage ids"),
            vec!["run:0", "run:1", "run:2", "run:3", "run:4"]
        );
        let terminal_events = events
            .events()
            .into_iter()
            .filter(|event| matches!(event, StreamEvent::Done { .. } | StreamEvent::Error { .. }))
            .collect::<Vec<_>>();
        assert_eq!(terminal_events.len(), 1);
        assert!(matches!(
            terminal_events[0],
            StreamEvent::Done {
                input_tokens,
                output_tokens
            } if input_tokens as u64 == outcome.input_tokens
                && output_tokens as u64 == outcome.output_tokens
                && input_tokens > 0
                && output_tokens > 0
        ));
    }

    #[tokio::test]
    async fn checkpoint_tool_calls_are_never_silently_discarded() {
        let transport = Arc::new(ScriptedTransport::new(vec![
            response(
                "",
                vec![call(
                    "write-1",
                    "write_file",
                    serde_json::json!({"path": "src/lib.rs", "content": "one"}),
                )],
                0,
            ),
            response(
                "",
                vec![call(
                    "write-2",
                    "write_file",
                    serde_json::json!({"path": "src/lib.rs", "content": "two"}),
                )],
                1,
            ),
            response(
                "I ignored the tools-disabled instruction.",
                vec![call(
                    "unexpected",
                    "write_file",
                    serde_json::json!({"path": "src/lib.rs", "content": "unsafe"}),
                )],
                2,
            ),
        ]));
        let persistence = Arc::new(RecordingPersistence::default());
        let events = Arc::new(CollectingEventSink::new());

        let outcome = run_agent_loop(
            inputs(),
            config(),
            services(transport.clone(), persistence.clone(), events.clone()),
        )
        .await
        .expect("checkpoint protocol violation is handled as a visible terminal");

        assert_eq!(outcome.stop_reason, StopReason::FailedInternal);
        assert_eq!(transport.advertised_tool_counts(), vec![1, 1, 0]);
        assert!(
            persistence
                .notices
                .lock()
                .expect("notices")
                .iter()
                .any(|(state, body)| state == "turn_notice"
                    && body.contains("未执行的工具请求")
                    && body.contains("系统内部修复")
                    && !body.contains("回复「继续")),
            "the protocol violation must be persisted as a system-owned failure"
        );
        assert!(events.events().iter().any(|event| matches!(
            event,
            StreamEvent::TurnActivityUpdated {
                status,
                terminal_reason: Some(reason),
                ..
            } if status == "failed_internal" && reason == "checkpoint_protocol_violation"
        )));
        assert!(
            events
                .events()
                .iter()
                .any(|event| matches!(event, StreamEvent::Error { message } if message.contains("未执行的工具请求"))),
            "the live turn must end with a visible error, never an empty Done"
        );
        assert!(!events
            .events()
            .iter()
            .any(|event| matches!(event, StreamEvent::Done { .. })));
    }

    #[tokio::test]
    async fn ppt_output_failure_after_tool_is_visible_and_does_not_replay() {
        for failure in [None, Some("MODEL_OUTPUT_TRUNCATED: provider output limit"), Some("MODEL_OUTPUT_EMPTY: no usable output")] {
            let second = failure.map(|m| Err(TransportError::Fatal(m.into())))
                .unwrap_or_else(|| Ok(response("", vec![], 1)));
            let transport = Arc::new(ScriptedTransport::from_results(vec![
                Ok(response("读取结构", vec![call("ppt-read", "read_file", serde_json::json!({"path":"fixture.pptx"}))], 0)),
                second,
            ]));
            let persistence = Arc::new(RecordingPersistence::default());
            let events = Arc::new(CollectingEventSink::new());
            let outcome = run_agent_loop(inputs(), config(), services(transport.clone(), persistence.clone(), events.clone()))
                .await.expect("incomplete output must become an explicit terminal");
            assert_eq!(outcome.stop_reason, StopReason::FailedInternal);
            assert_eq!(transport.requests().len(), 2, "must not rerun completed tools or loop forever");
            assert!(persistence.notices.lock().unwrap().iter().any(|(kind, body)| kind == "turn_notice" && body.contains("模型")));
            assert!(events.events().iter().any(|e| matches!(e, StreamEvent::Error { message } if message.contains("模型"))));
            assert!(!events.events().iter().any(|e| matches!(e, StreamEvent::Done { .. })));
        }
    }

    #[test]
    fn finalization_policy_variants_are_distinct() {
        assert_ne!(
            FinalizationPolicy::ReleaseWithWarning,
            FinalizationPolicy::Benchmark
        );
        assert_ne!(
            FinalizationPolicy::BlockOnIncomplete,
            FinalizationPolicy::Benchmark
        );
    }

    #[test]
    fn loop_error_display_is_the_underlying_message_verbatim() {
        // Verbatim through every arm so a desktop adapter's
        // `AppError::Other(e.to_string())` and the loop's context-overflow /
        // vision greps (which read the Transport arm's Display) stay byte-correct.
        let t: LoopError = TransportError::Fatal("context length exceeded".into()).into();
        assert!(matches!(t, LoopError::Transport(_)));
        assert_eq!(t.to_string(), "context length exceeded");

        let p: LoopError = PersistError {
            message: "db is locked".into(),
        }
        .into();
        assert_eq!(p.to_string(), "db is locked");

        let tool: LoopError = ToolError {
            message: "unknown tool".into(),
        }
        .into();
        assert_eq!(tool.to_string(), "unknown tool");
    }

    #[test]
    fn run_config_holds_divergent_constants_explicitly() {
        fn identity() -> (
            bool,
            String,
            String,
            String,
            String,
            String,
            String,
            Option<String>,
            bool,
            bool,
            std::path::PathBuf,
        ) {
            (
                true,
                "s".into(),
                "ep".into(),
                "m".into(),
                "http://x".into(),
                "run".into(),
                "interactive".into(),
                None,
                false,
                false,
                std::path::PathBuf::from("/tmp"),
            )
        }
        let (
            wall_budget_applies,
            session_id,
            endpoint_name,
            model_id,
            base_url,
            usage_run_id,
            surface,
            task_id,
            anonymous,
            is_chatgpt,
            cwd,
        ) = identity();
        let desktop = RunConfig {
            finalization: FinalizationPolicy::ReleaseWithWarning,
            turn_capability: TurnCapability::Implement,
            gate_benchmark: false,
            progress_window: 8,
            recovery_limit: 3,
            max_iterations: 30,
            wall_budget_applies,
            context_compression: true,
            overload_backoff: false,
            overload_retry_delays: [
                std::time::Duration::from_secs(20),
                std::time::Duration::from_secs(40),
            ],
            inspection_budget: false,
            replay_rejected_draft: false,
            tool_heartbeat_interval: Some(std::time::Duration::from_secs(30)),
            long_tool_wait_threshold: std::time::Duration::from_secs(60),
            tool_amplification_threshold: Some(40),
            session_id: session_id.clone(),
            endpoint_name: endpoint_name.clone(),
            model_id: model_id.clone(),
            base_url: base_url.clone(),
            usage_run_id: usage_run_id.clone(),
            surface: surface.clone(),
            task_id: task_id.clone(),
            anonymous,
            is_chatgpt,
            cwd: cwd.clone(),
        };
        let sidecar = RunConfig {
            finalization: FinalizationPolicy::Benchmark,
            turn_capability: TurnCapability::Implement,
            gate_benchmark: true,
            progress_window: 4,
            recovery_limit: 1,
            max_iterations: 80,
            wall_budget_applies,
            context_compression: false,
            overload_backoff: true,
            overload_retry_delays: [
                std::time::Duration::from_secs(20),
                std::time::Duration::from_secs(40),
            ],
            inspection_budget: true,
            replay_rejected_draft: true,
            tool_heartbeat_interval: None,
            long_tool_wait_threshold: std::time::Duration::from_secs(60),
            tool_amplification_threshold: None,
            session_id,
            endpoint_name,
            model_id,
            base_url,
            usage_run_id,
            surface,
            task_id,
            anonymous,
            is_chatgpt,
            cwd,
        };
        // The whole point: these live as data, not as two forked code paths.
        assert!(!desktop.gate_benchmark && desktop.progress_window == 8);
        assert!(sidecar.gate_benchmark && sidecar.progress_window == 4);
    }

    #[test]
    fn effective_route_overrides_usage_attribution_without_changing_run_identity() {
        let base = UsageIdentity {
            session_id: "session".into(),
            endpoint_name: "chatgpt".into(),
            model_id: "gpt-5.5".into(),
            base_url: "https://chatgpt.com/backend-api/codex".into(),
            usage_run_id: "run".into(),
            surface: "interactive".into(),
            task_id: None,
            anonymous: false,
            is_chatgpt: true,
        };
        let actual = crate::transport::EffectiveRoute {
            endpoint_name: "deepseek".into(),
            model_id: "deepseek-v4-pro".into(),
            base_url: "https://api.deepseek.com".into(),
            is_chatgpt: false,
        };

        let resolved = usage_identity_for_route(&base, Some(&actual));

        assert_eq!(resolved.endpoint_name, "deepseek");
        assert_eq!(resolved.model_id, "deepseek-v4-pro");
        assert_eq!(resolved.base_url, "https://api.deepseek.com");
        assert!(!resolved.is_chatgpt);
        assert_eq!(resolved.session_id, "session");
        assert_eq!(resolved.usage_run_id, "run");
    }

    /// M37: the segment checkpoint that continues because the evidence is still
    /// incomplete is normal background work. Publishing a waiting reason is
    /// exactly what flips the conversation bar's tone to a warning, so this
    /// checkpoint must publish none, and its label must stay in plain words.
    #[test]
    fn completion_checkpoint_activity_is_not_a_warning() {
        assert!(
            COMPLETION_CHECKPOINT_ACTIVITY_WAITING_REASON.is_none(),
            "the completion checkpoint must not publish a waiting reason"
        );
        let label = COMPLETION_CHECKPOINT_ACTIVITY_LABEL;
        assert!(!label.trim().is_empty(), "the checkpoint needs a real label");
        // Mirrors the UI's internal-vocabulary guard plus the completion-gate
        // wording this task names.
        for banned in [
            "证据",
            "复核",
            "不足",
            "gate",
            "evidence",
            "objective",
            "remediation",
            "recovery",
        ] {
            assert!(
                !label.to_lowercase().contains(&banned.to_lowercase()),
                "checkpoint label leaks internal vocabulary: {banned}"
            );
        }
    }
}
