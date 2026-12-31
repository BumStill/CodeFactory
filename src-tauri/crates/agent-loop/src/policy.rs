// SPDX-License-Identifier: Apache-2.0
//! The completion-gate mode policy (keystone slice 4.6, sub-step 1).
//!
//! These are the PURE finalization/recovery/tool-control decisions the loop
//! makes each round. Moved verbatim out of `agent/mod.rs` and re-parameterized
//! by [`FinalizationPolicy`] + `recovery_limit` + `wall_budget_applies` instead
//! of the desktop `AgentMode`, so the shared loop can drive them with no
//! desktop coupling. The desktop keeps thin `AgentMode`-taking wrappers that map
//! to these, so its call sites and the #135/#136 gate tests are unchanged and
//! pin behaviour byte-for-byte.
//!
//! Mapping (desktop): Interactive/Execute → `ReleaseWithWarning`, recovery 1,
//! `wall_budget_applies=false`; Autonomous → `BlockOnIncomplete`, recovery 1,
//! wall budget on. The `Benchmark` arm serves the sidecar (4.8) and is never
//! produced on the desktop path.

use crate::run::{FinalizationPolicy, TurnCapability};
use crate::types::{StreamEvent, ToolDefinition};
use codefactory_agent_core::{
    build_completion_recovery_prompt, classify_command,
    evaluate_budget_command_with_time_in_directory, CompletionBlocker, CompletionEvidence,
    CompletionGate, DeliveryArtifact,
    PolicyDecision, ProgressTracker, ToolKind, ToolOutcome,
};
use std::path::Path;

/// Record one completed tool call against the completion gate + progress tracker
/// and return the progress-nudge prompt (if any). Moved out of the bin loop
/// (keystone slice 4.6b) with its `tools::ToolOutput` param flattened to
/// `(content, is_error)` — the only two fields it ever read — so it carries no
/// bin type. Timestamps stay 0 and `return_code` still derives from `is_error`.
#[allow(clippy::too_many_arguments)]
pub fn record_completion_outcome(
    gate: &mut CompletionGate,
    progress: &mut ProgressTracker,
    sequence: &mut u64,
    working_directory: &Path,
    request_id: &str,
    result: &crate::tool::ToolInvocationResult,
) -> CompletionRecord {
    record_tool_completion("", gate, progress, sequence, working_directory, request_id, result)
}

/// Only the dispatch identity and native receipt can identify a plan annotation.
#[allow(clippy::too_many_arguments)]
pub fn record_tool_completion(
    tool_name: &str,
    gate: &mut CompletionGate,
    progress: &mut ProgressTracker,
    sequence: &mut u64,
    working_directory: &Path,
    request_id: &str,
    result: &crate::tool::ToolInvocationResult,
) -> CompletionRecord {
    record_dispatched_completion(
        tool_name, gate, progress, sequence, working_directory, request_id, result, None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn record_dispatched_completion(
    tool_name: &str,
    gate: &mut CompletionGate,
    progress: &mut ProgressTracker,
    sequence: &mut u64,
    working_directory: &Path,
    request_id: &str,
    result: &crate::tool::ToolInvocationResult,
    sidecar_command: Option<&str>,
) -> CompletionRecord {
    if matches!(result.status, crate::tool::ToolExecutionStatus::Waiting) {
        return CompletionRecord {
            progress_prompt: None,
            succeeded: false,
            plan_annotation: false,
        };
    }
    *sequence += 1;
    // The BACKEND supplies `command`/`kind` and the real shell streams (keystone
    // slice 4.8c b2). Previously this synthesized them from `(tool_name, args)`
    // via `completion_command_and_kind`, which only calls `classify_command`
    // when `tool_name == "bash"` — fine for the desktop (whose backend now
    // applies exactly that rule), but it silently classified EVERY eval-sidecar
    // call as `ReadOnly` (its tool is named `run_shell`), so the gate would
    // never have seen a `Mutation`.
    let mut outcome = ToolOutcome {
        request_id: request_id.to_string(),
        command: result.command.clone(),
        working_directory: Some(working_directory.to_string_lossy().into_owned()),
        kind: result.kind.clone(),
        sequence: *sequence,
        started_at_ms: 0,
        finished_at_ms: 0,
        return_code: result.return_code.or(Some(match result.status {
            crate::tool::ToolExecutionStatus::Done => 0,
            crate::tool::ToolExecutionStatus::Waiting
            | crate::tool::ToolExecutionStatus::Blocked
            | crate::tool::ToolExecutionStatus::Error => 1,
        })),
        stdout: if result.stdout.is_empty() {
            result.content.clone()
        } else {
            result.stdout.clone()
        },
        stderr: result.stderr.clone(),
        error: result.error.clone().or_else(|| {
            matches!(
                result.status,
                crate::tool::ToolExecutionStatus::Blocked | crate::tool::ToolExecutionStatus::Error
            )
            .then(|| result.content.clone())
        }),
        semantic_failure: false,
    }
    .with_detected_semantic_failure();
    let succeeded = outcome.succeeded();
    // The desktop persists a native exit receipt. The live sidecar instead
    // receives a tool_result checked against this call ID by read_tool_result.
    // Never infer an exit from content, a bridge error or a replay.
    let process_exit = result.return_code.filter(|code| {
        if !matches!(result.status, crate::tool::ToolExecutionStatus::Error) || !result.is_error {
            return false;
        }
        if tool_name == "run_shell" {
            return sidecar_command == Some(result.command.as_str())
                && !request_id.is_empty()
                && result.error.is_none()
                && result.metadata.is_none();
        }
        result.metadata.as_ref().is_some_and(|metadata| {
            metadata["native_process_exit"]["code"].as_i64() == Some(i64::from(*code))
        })
    });
    let native_plan = tool_name == "update_plan"
        && result.command == "update_plan"
        && matches!(result.status, crate::tool::ToolExecutionStatus::Done)
        && !result.is_error
        && succeeded
        && result.next_working_directory.is_none()
        && matches!(result.kind, ToolKind::Mutation);
    let plan_change = result
        .metadata
        .as_ref()
        .filter(|_| native_plan)
        .and_then(|m| m.get("plan_change"))
        .and_then(|v| v.as_str());
    let plan_annotation = matches!(plan_change, Some("explanation_only" | "unchanged"));
    if plan_annotation {
        // Evidence only: keep the native mutation classification for authorization.
        outcome.kind = ToolKind::ReadOnly;
        gate.record_plan_annotation(&outcome);
    } else if plan_change == Some("progress") {
        gate.record_plan_progress(&outcome);
    } else {
        gate.record_with_process_exit(&outcome, process_exit);
    }
    if result.command.starts_with("deliver_changes") {
        if let Some(metadata) = result.metadata.as_ref() {
            if let (Some(requested), Some(reached)) = (
                metadata
                    .get("requested_ceiling")
                    .and_then(serde_json::Value::as_str),
                metadata
                    .get("reached_state")
                    .and_then(serde_json::Value::as_str),
            ) {
                gate.record_delivery_completion(
                    requested,
                    reached,
                    delivery_completion_satisfied(metadata),
                );
            }
        }
    }
    CompletionRecord {
        progress_prompt: progress.record(&outcome),
        succeeded,
        plan_annotation,
    }
}

fn delivery_completion_satisfied(metadata: &serde_json::Value) -> bool {
    if metadata
        .get("delivery_state")
        .and_then(serde_json::Value::as_str)
        != Some("delivered")
    {
        return false;
    }
    let rank = |state: &str| match state {
        "local" => Some(0),
        "committed" => Some(1),
        "pushed" => Some(2),
        "pr_open" => Some(3),
        "ci_green" => Some(4),
        "merge_queued" => Some(5),
        "merged" => Some(6),
        "release_triggered" => Some(7),
        "deployment_succeeded" => Some(8),
        "live_verified" => Some(9),
        _ => None,
    };
    let reached = metadata
        .get("reached_state")
        .and_then(serde_json::Value::as_str)
        .and_then(rank);
    let required = match metadata
        .get("requested_ceiling")
        .and_then(serde_json::Value::as_str)
    {
        Some("pr_only") => Some(3),
        Some("through_ci_green") => Some(4),
        Some("through_merge") => Some(6),
        Some("through_release") => Some(9),
        _ => None,
    };
    let remote_identity_present = required.is_some_and(|required| {
        required < 3
            || (metadata
                .get("pr_number")
                .and_then(serde_json::Value::as_u64)
                .is_some()
                && metadata
                    .get("commit_sha")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|sha| !sha.is_empty()))
    });
    reached
        .zip(required)
        .is_some_and(|(reached, required)| reached >= required)
        && remote_identity_present
}

#[derive(Debug)]
pub struct CompletionRecord {
    pub progress_prompt: Option<String>,
    pub succeeded: bool,
    pub(crate) plan_annotation: bool,
}

/// Cache only deterministic local test/build commands. Remote observations,
/// runtime probes, and broad shell assertions can change without a workspace
/// mutation and must always execute.
pub fn reusable_local_verification_key(
    command: &str,
    kind: &ToolKind,
    working_directory: &Path,
) -> Option<String> {
    if !matches!(kind, ToolKind::Verification) {
        return None;
    }
    let normalized = command.split_whitespace().collect::<Vec<_>>().join(" ");
    let lower = normalized.to_ascii_lowercase();
    let deterministic_local = [
        "pytest",
        "unittest",
        "vitest",
        "jest",
        "playwright test",
        "tsc --noemit",
        "tsc -p",
        "tsc -b",
        "cargo check",
        "cargo build",
        "cargo test",
        "npm run build",
        "npm run lint",
        "npm test",
        "pnpm build",
        "pnpm lint",
        "pnpm test",
        "yarn build",
        "yarn test",
        "bun test",
        "make check",
        "make test",
        "ctest",
        "go test",
        "mvn test",
        "gradle test",
    ]
    .iter()
    .any(|marker| lower.contains(marker));
    let dynamic_observation = [
        "gh ",
        "github.com",
        "http://",
        "https://",
        "curl ",
        "wget ",
        "sleep ",
        "while ",
        "until ",
    ]
    .iter()
    .any(|marker| lower.contains(marker));
    (deterministic_local && !dynamic_observation).then(|| {
        format!(
            "{}\n{}",
            working_directory.to_string_lossy(),
            normalized.trim()
        )
    })
}

/// The four-way finalization decision for a tool-call-free "final" response.
#[derive(Debug, PartialEq, Eq)]
pub enum CompletionFinalization {
    Complete,
    Recover(String),
    /// Chat surfaces after recovery exhaustion: the reply is only a provisional
    /// transport payload. The business turn is `failed_internal`, never
    /// completed and never a user-owned "continue" gate.
    ReleaseWithWarning(String),
    /// Unattended Autonomous runs only — the scheduler treats this as an
    /// incomplete attempt and respawns.
    Blocked(String),
}

pub fn completion_finalization(
    evidence: &CompletionEvidence,
    attempts: u32,
    policy: FinalizationPolicy,
    recovery_limit: u32,
) -> CompletionFinalization {
    if evidence.completed {
        return CompletionFinalization::Complete;
    }
    if attempts < recovery_limit {
        return CompletionFinalization::Recover(build_completion_recovery_prompt(evidence));
    }
    match policy {
        FinalizationPolicy::BlockOnIncomplete => {
            CompletionFinalization::Blocked(completion_blocked_message(evidence))
        }
        FinalizationPolicy::ReleaseWithWarning => {
            CompletionFinalization::ReleaseWithWarning(unverified_release_warning(evidence))
        }
        // The sidecar's 2-way completed/recovery branch: release the final text
        // with neither amber warning nor Error. Provisional (refined when the
        // sidecar joins in 4.8); never produced on the desktop path.
        FinalizationPolicy::Benchmark => CompletionFinalization::Complete,
    }
}

/// User-facing system-owned failure notice when a chat turn exhausts completion
/// recovery without complete verification. Chinese, plain language, no gate
/// terminology. It deliberately has no "reply continue" escape hatch: technical
/// recovery is the platform's job.
///
/// The sentence follows the evidence instead of asserting one fixed story. A
/// turn that changed nothing used to be told its "modifications" lacked
/// verification, which is how pure-analysis turns ended up hunting for evidence
/// of work they never did. The unmet checks ship with the warning rather than
/// going to the log alone, because a user staring at a stopped turn otherwise
/// has no way to tell what the gate wanted.
///
/// The run's delivery reference, when delivery already landed and nothing else
/// is still open against it.
///
/// A turn whose remaining gap IS delivery has not delivered anything, so an
/// open `delivery_completion_open` blocker disqualifies the reference.
fn delivered_reference(evidence: &CompletionEvidence) -> Option<String> {
    let artifact = evidence.delivery_artifact.as_ref()?;
    let delivery_open = evidence
        .blockers_structured
        .iter()
        .any(|blocker| blocker.kind == "delivery_completion_open");
    (!delivery_open).then(|| artifact.reference.clone())
}

/// R4: the changes are already delivered (a PR exists, or the workspace has
/// commits) and the only remaining gap is verification evidence. The summary
/// must state that fact and name the specific checks.
///
/// The blanket "本轮任务未完成，目标未达成" wording was *lying* here: the U18
/// session had just reported a completed task with an open PR and a green full
/// suite when the gate ruled it incomplete three times and then told the user
/// nothing had been achieved.
pub fn delivered_but_unverified_summary(
    evidence: &CompletionEvidence,
    delivered: &str,
) -> String {
    let mut summary = format!(
        "改动已交付到{delivered}；系统未能确认以下检查已按要求重跑并通过，因此本轮的自动验收没有闭环："
    );
    for blocker in evidence.blockers_structured.iter().take(6) {
        summary.push_str("\n- ");
        summary.push_str(&blocker.message);
    }
    if evidence.blockers_structured.is_empty() {
        summary.push_str("\n- 未记录到具体的未满足检查。");
    }
    summary.push_str("\n改动本身已经落地，可在对应的 PR 里继续核对以上检查。");
    summary
}

pub fn unverified_release_warning(evidence: &CompletionEvidence) -> String {
    tracing::info!(
        "releasing chat turn with unverified blockers: {}",
        evidence.blockers.join("; ")
    );
    if let Some(delivered) = delivered_reference(evidence) {
        return delivered_but_unverified_summary(evidence, &delivered);
    }
    let cause = if evidence.last_mutation_sequence.is_some() {
        "修改后仍有检查未复验，或失败检查尚未修复并重跑"
    } else {
        "本轮未修改任何文件，但要求的检查没有跑通"
    };
    let mut warning = format!(
        "⚠ 本轮任务未完成：{cause}。系统已将本轮记录为内部失败；以上内容仅为阶段性结果，不代表任务完成。"
    );
    if !evidence.blockers.is_empty() {
        warning.push_str("\n未满足的检查：");
        warning.push_str(&evidence.blockers.join("；"));
    }
    warning
}

pub fn completion_blocked_message(evidence: &CompletionEvidence) -> String {
    format!(
        "Completion blocked because required verification is still missing: {}",
        evidence.blockers.join("; ")
    )
}

pub fn iteration_ceiling_terminal_event(
    evidence: &CompletionEvidence,
    policy: FinalizationPolicy,
) -> StreamEvent {
    // Error only when the run must block on incompleteness (Autonomous); every
    // other policy ends the ceiling-hit turn with a plain Done.
    if evidence.completed || !matches!(policy, FinalizationPolicy::BlockOnIncomplete) {
        StreamEvent::Done {
            input_tokens: 0,
            output_tokens: 0,
        }
    } else {
        StreamEvent::Error {
            message: completion_blocked_message(evidence),
        }
    }
}

/// The per-segment round count remains an internal checkpoint cadence, never a
/// task-level completion boundary for chat. Two full segments without material
/// completion-evidence progress are enough to stop an accidental tool loop,
/// while a productive run automatically receives another segment.
pub const MAX_STALLED_CHAT_SEGMENTS: u32 = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SegmentCheckpointDecision {
    /// Completion evidence is satisfied; the tools-disabled checkpoint response
    /// becomes the final user-facing answer.
    Complete,
    /// Persist the checkpoint summary and automatically open the next segment.
    Continue,
    /// Stop a demonstrably stalled loop and transfer it to system remediation.
    Pause(String),
    /// Non-chat policies retain their existing terminal ceiling semantics.
    Terminal,
}

pub fn segment_checkpoint_decision(
    evidence: &CompletionEvidence,
    policy: FinalizationPolicy,
    material_progress: bool,
    stalled_segments_before: u32,
) -> SegmentCheckpointDecision {
    if evidence.completed {
        return SegmentCheckpointDecision::Complete;
    }
    // R5: a segment checkpoint is not a completion verdict. While the evidence
    // ledger is still materially advancing, another segment is the right answer
    // — the 2026-09-29 16:18/16:20 sessions were ruled failures twice within
    // six minutes of starting, while the work was still underway.
    //
    // The safety cap is deliberately unchanged: a checkpoint with no material
    // progress keeps the old stop, so a loop that is going in circles is still
    // cut off at the cap.
    let retryable = matches!(
        policy,
        FinalizationPolicy::ReleaseWithWarning | FinalizationPolicy::BlockOnIncomplete
    );
    if retryable && (material_progress || stalled_segments_before + 1 < MAX_STALLED_CHAT_SEGMENTS) {
        return SegmentCheckpointDecision::Continue;
    }
    if !matches!(policy, FinalizationPolicy::ReleaseWithWarning) {
        return SegmentCheckpointDecision::Terminal;
    }
    SegmentCheckpointDecision::Pause(
        "连续两个执行段未取得可验证进展，已停止自动重试以避免原地循环。\
当前进度和失败证据已保存，并已转入系统内部修复；本轮不标记为完成。"
            .to_string(),
    )
}

/// Force one tools-disabled response at a segment checkpoint. It is a natural
/// assistant progress update, not an internal status card, and is persisted as
/// ordinary assistant history before the next segment starts.
pub fn segment_checkpoint_summary_prompt(evidence: &CompletionEvidence) -> String {
    let blockers = if evidence.blockers.is_empty() {
        "尚无结构化 blocker；请根据刚完成的工具结果判断下一步。".to_string()
    } else {
        evidence.blockers.join("; ")
    };
    format!(
        "这是内部连续执行检查点，不是任务轮次上限，也不是让用户接手。\
请用简洁自然的对话说明已经完成的具体进展、当前验证状态和紧接着要做的动作。\
当前结构化阻塞：{blockers}。\
除非验收条件确实已经满足，否则不得宣称任务完成、不得要求用户回复继续；\
明确说明你将自动继续执行。此轮禁用工具，只输出进度总结。"
    )
}

pub fn completion_recovery_prompt(
    evidence: &CompletionEvidence,
    attempts: u32,
    policy: FinalizationPolicy,
    recovery_limit: u32,
) -> Option<String> {
    match completion_finalization(evidence, attempts, policy, recovery_limit) {
        CompletionFinalization::Recover(prompt) => Some(prompt),
        CompletionFinalization::Complete
        | CompletionFinalization::ReleaseWithWarning(_)
        | CompletionFinalization::Blocked(_) => None,
    }
}

pub fn completion_recovery_attempts_after_tool_batch(
    attempts: u32,
    _material_evidence_progress: bool,
) -> u32 {
    // This is a total turn budget, not a "consecutive no progress" counter.
    // Material progress may clear stagnation heuristics, but it must not grant a
    // fresh set of rejected-final-response recovery rounds.
    attempts
}

/// CF-MSP-R3: only a round that changed nothing spends the technical recovery
/// budget. A rejected final response that still produced a fresh mutation or a
/// fresh passing verification is progress, not a recovery: charging it let a
/// genuinely advancing task run a productive sequence straight into
/// `technical_recovery_exhausted` (the 2026-10-10 report burned 16 minutes of
/// improving rounds that way, tests going from 3 failing to 50 passing).
///
/// The ceiling still exists. Every round that changed nothing still increments,
/// so a model that keeps re-answering without doing any work is bounded exactly
/// as before; progress can never reach the limit by itself, which is what the
/// spec's "有进展的多轮不触发 exhausted" requires.
pub fn completion_recovery_attempts_after_rejection(
    attempts: u32,
    material_progress: bool,
) -> u32 {
    if material_progress {
        attempts
    } else {
        attempts.saturating_add(1)
    }
}

pub fn completion_recovery_attempts_after_steer(attempts: u32) -> u32 {
    // A steer may refine or authorize the objective, but it must never mint a
    // fresh set of recovery rounds for the same root turn.
    attempts
}

/// Only unattended execution enters an automatic tools-disabled finalization
/// round as soon as its evidence ledger is complete. Interactive/Execute may
/// still have later planned mutations, so they finalize when the model
/// actually attempts a tool-free answer.
///
/// Both unattended arms qualify: `BlockOnIncomplete` (desktop Autonomous) and
/// `Benchmark` (the eval sidecar, which has no human in the loop at all). #260
/// narrowed this to `BlockOnIncomplete` while rewording the rule as "unattended
/// execution" — that dropped the sidecar's tools-disabled finalization round
/// even though the sidecar is exactly the surface the rule describes.
pub fn completion_ready_applies(policy: FinalizationPolicy) -> bool {
    matches!(
        policy,
        FinalizationPolicy::BlockOnIncomplete | FinalizationPolicy::Benchmark
    )
}

pub fn openai_tool_controls(
    tool_defs: &[ToolDefinition],
    require_tool: bool,
) -> (Option<Vec<ToolDefinition>>, serde_json::Value) {
    if tool_defs.is_empty() {
        (None, serde_json::json!("none"))
    } else {
        (
            Some(tool_defs.to_vec()),
            serde_json::json!(if require_tool { "required" } else { "auto" }),
        )
    }
}

pub fn active_tool_definitions(
    tool_defs: &[ToolDefinition],
    finalization_pending: bool,
) -> Vec<ToolDefinition> {
    if finalization_pending {
        Vec::new()
    } else {
        tool_defs.to_vec()
    }
}

pub fn active_tool_definitions_for_capability(
    tool_defs: &[ToolDefinition],
    finalization_pending: bool,
    capability: TurnCapability,
) -> Vec<ToolDefinition> {
    if finalization_pending {
        return Vec::new();
    }
    tool_defs
        .iter()
        .filter(|definition| tool_visible_for_capability(capability, &definition.function.name))
        .cloned()
        .map(|mut definition| {
            if matches!(capability, TurnCapability::ReviewOnly)
                && matches!(
                    definition.function.name.as_str(),
                    "write_file" | "edit_file"
                )
            {
                definition
                    .function
                    .description
                    .push_str(REVIEW_WRITE_SCOPE_NOTE);
            }
            definition
        })
        .collect()
}

// The display command can come from an unrelated tool's "command" argument.
// Bind the diagnostic to the tool that will actually consume it.
pub(crate) fn evidence_for_call(
    gate: &CompletionGate,
    tool: &str,
    args: &serde_json::Value,
    sidecar_shell: bool,
) -> CompletionEvidence {
    let mut evidence = gate.evidence();
    if evidence.failed_test_log.is_some() {
        let valid = match tool {
            "bash" | "run_shell" if tool == "bash" || sidecar_shell => args["command"]
                .as_str()
                .is_some_and(|cmd| cmd.starts_with("tail -n ")),
            "read_file" => {
                args.get("command").is_none() && args.get("pattern").is_none()
                && args["path"].is_string()
                // Native read_file defaults to 2,000 lines without a limit.
                && matches!(args["limit"].as_u64(), Some(1..=200))
            }
            _ => false,
        };
        if !valid {
            evidence.failed_test_log = None;
        }
    }
    evidence
}

pub fn completion_command_and_kind(
    tool_name: &str,
    args: &serde_json::Value,
) -> (String, ToolKind) {
    // Native file reads only consume path. Extra arguments cannot name a
    // different, already-approved source file in the budget evaluator.
    if tool_name == "read_file" {
        let path = args["path"].as_str().unwrap_or_default();
        return (format!("read_file {path}"), ToolKind::ReadOnly);
    }
    let command = args
        .get("command")
        .and_then(|value| value.as_str())
        .map(str::to_owned)
        .or_else(|| {
            let pattern = args
                .get("pattern")
                .and_then(|value| value.as_str())
                .unwrap_or("");
            let path = args
                .get("path")
                .and_then(|value| value.as_str())
                .unwrap_or("");
            let base = match (pattern.is_empty(), path.is_empty()) {
                (false, false) => Some(format!("{tool_name} {pattern} {path}")),
                (false, true) => Some(format!("{tool_name} {pattern} .")),
                (true, false) => Some(format!("{tool_name} {path}")),
                (true, true) => None,
            }?;
            let glob = args
                .get("glob")
                .and_then(|value| value.as_str())
                .filter(|value| !value.is_empty());
            Some(match glob {
                Some(glob) => format!("{base} --glob {glob}"),
                None => base,
            })
        })
        .unwrap_or_else(|| tool_name.to_owned());
    let kind = if tool_name == "bash" {
        classify_command(&command, 300_000)
    } else if tool_name == "browser_session" {
        match args.get("action").and_then(serde_json::Value::as_str) {
            Some("click" | "fill" | "press") => ToolKind::Mutation,
            Some("screenshot") => ToolKind::Mutation,
            Some("open" | "attach" | "snapshot" | "tabs" | "select_tab" | "close") => {
                ToolKind::RuntimeProbe
            }
            _ => ToolKind::Mutation,
        }
    } else if tool_name.starts_with("write_")
        || tool_name.starts_with("edit_")
        || matches!(
            tool_name,
            "write_file"
                | "edit_file"
                | "delegate_tasks"
                | "dispatch_parallel_tasks"
                | "deliver_changes"
                | "skill_create"
                | "skill_update"
                | "skill_delete"
                | "skill_fetch"
        )
    {
        ToolKind::Mutation
    } else {
        ToolKind::ReadOnly
    };
    (command, kind)
}

#[cfg(test)]
mod m138_tests {
    use super::*;

    fn denial(command: &str) -> Option<String> {
        capability_denial(TurnCapability::ReviewOnly, "bash", command,
            &ToolKind::Mutation, &serde_json::json!({"command": command}))
    }

    #[test]
    fn m138_readonly_compositions_are_allowed() {
        for command in [
            "git status --short; git log -1 --oneline; gh pr view --json number,state 2>/dev/null; ps -eo pid,etime,args | grep '[s]leep 60'",
            "ls > /dev/null", "ps | grep x", "git status && gh pr checks || gh run list\ndate",
            "git branch; git remote -v; git rev-parse HEAD; git ls-files",
            "unknown-query --summary | head", "grep 'rm x; git commit; > output' README.md",
            "find . -name '*.rs'", "env; which git; cat a | wc -l",
        ] {
            assert!(denial(command).is_none(), "{command}: {:?}", denial(command));
        }
    }

    #[test]
    fn m138_explicit_side_effects_are_denied() {
        for command in [
            "git status; git commit -m x", "cat a > b", "ls >> /tmp/m138-output",
            "unknown-query > output", "ps | tee output", "git branch -D synthetic",
            "git -C repo push", "gh pr create", "gh workflow run ci", "npm install x",
            "curl -X POST https://example.invalid", "curl -XPUT https://example.invalid",
            "find . -delete", "find . -exec rm {} \\;", "chmod +x a", "touch a",
            "env rm a", "bash -c 'git status; rm a'", "echo $(touch a)",
            "(git status; rm a)", "bash -c 'touch a'", "gem install x",
            "cat a 1>output", "ls >| output", "curl --request=DELETE https://example.invalid",
            "git status && mkdir a", "git status || cp a b", "git status\nmv a b",
        ] {
            assert!(denial(command).is_some(), "{command}");
        }
    }

    #[test]
    fn m138_denial_names_segment_and_reason() {
        let denial = denial("git status; git commit -m x").unwrap();
        assert!(denial.contains("git commit -m x"), "{denial}");
        assert!(!denial.contains("git status"), "{denial}");
        assert!(denial.contains("写入") || denial.contains("副作用"), "{denial}");
        assert!(denial.chars().count() < 160, "{denial}");
        assert!(!denial.contains("high-risk"), "{denial}");
    }
}

#[cfg(test)]
mod m130_tests {
    use super::*;

    #[test]
    fn m130_remote_classification_handles_flags_and_keeps_queries_local() {
        for command in ["git -C repo push origin HEAD", "git.exe push", "glab mr create", "gh api repos/example/project/pulls -X POST", "git\tpush origin HEAD"] {
            assert!(is_delivery_command(command), "{command}");
            assert!(capability_denial(TurnCapability::ReviewOnly, "bash", command,
                &ToolKind::ReadOnly, &serde_json::json!({})).is_some(), "read-only must reject remote writes even if backend classification is stale: {command}");
        }
        for command in ["git commit -m synthetic", "git switch -c synthetic", "git stash", "git status --short", "gh pr view 7 --json state", "grep -n 'git push' README.md"] {
            assert!(!is_delivery_command(command), "{command}");
        }
    }

    #[test]
    fn m130_local_git_writes_follow_write_permission() {
        for command in ["git commit -m synthetic", "git switch -c synthetic", "git stash"] {
            assert!(capability_denial(TurnCapability::Implement, "bash", command,
                &ToolKind::Mutation, &serde_json::json!({"command": command})).is_none(), "{command}");
            assert!(capability_denial(TurnCapability::ReviewOnly, "bash", command,
                &ToolKind::Mutation, &serde_json::json!({"command": command})).is_some());
        }
    }

    #[test]
    fn m130_remote_actions_reach_shared_permission_gateway() {
        for capability in [TurnCapability::Implement, TurnCapability::Deliver] {
            assert!(tool_visible_for_capability(capability, "deliver_changes"));
            for command in ["git push origin HEAD", "gh pr create", "glab mr create", "git tag v-test"] {
                assert!(capability_denial(capability, "bash", command,
                    &ToolKind::Mutation, &serde_json::json!({"command": command})).is_none(), "{capability:?}: {command}");
            }
        }
    }
}

pub fn is_delivery_command(command: &str) -> bool {
    // Read-only searches may quote delivery commands as data, not execute them.
    if codefactory_agent_core::command_is_read_only_probe(command) { return false; }
    // M172-R1: judge each executable segment on its own. Before this, one
    // word anywhere in the pipeline decided for the whole command, so a mixed
    // read-only command (`git fetch … && gh pr view 12`) asked for remote
    // authorization it did not need.
    let segments = codefactory_agent_core::command_executable_segments(command);
    if segments.is_empty() { return delivery_command_words(command); }
    segments.iter().any(|segment| {
        !codefactory_agent_core::command_segment_is_read_only_probe(segment)
            && delivery_command_words(segment)
    })
}

/// M172 regression tests: a read-only segment must not launder, or be laundered
/// by, a remote write elsewhere in the same command.
#[cfg(test)]
mod m172_delivery_segments {
    use super::is_delivery_command;

    #[test]
    fn m172_mixed_read_only_command_is_not_a_delivery_request() {
        assert!(!is_delivery_command("git fetch --prune origin main && gh pr view 12"));
        assert!(!is_delivery_command(
            "git fetch --prune origin main && git merge-base --is-ancestor origin/main HEAD"
        ));
        assert!(!is_delivery_command("gh pr view 12"));
        assert!(!is_delivery_command("gh auth status"));
        assert!(!is_delivery_command("ls src-tauri"));
    }

    #[test]
    fn m172_remote_write_in_any_segment_is_a_delivery_request() {
        assert!(is_delivery_command("gh pr view 12 && gh pr merge 12"));
        assert!(is_delivery_command("gh pr merge 12"));
        assert!(is_delivery_command("git push origin main"));
        assert!(is_delivery_command("gh release delete v1.0.0"));
    }

    #[test]
    fn m172_credential_read_is_never_delivery_or_probe() {
        assert!(!is_delivery_command("gh auth status --show-token"));
        assert!(!is_delivery_command("gh auth token"));
    }
}

fn delivery_command_words(command: &str) -> bool {
    let lower = command.to_ascii_lowercase();
    let normalized = lower.replace(['\'', '"', '\t', '\n', ';', '|', '&', ',', '[', ']', '(', ')'], " ");
    let words = normalized.split_whitespace().collect::<Vec<_>>();
    for (index, word) in words.iter().enumerate() {
        let binary = word.rsplit(['/', '\\']).next().unwrap_or(word).trim_end_matches(".exe");
        let rest = &words[index + 1..];
        if binary == "git" && rest.iter().any(|word| matches!(*word, "push" | "tag")) { return true; }
        if matches!(binary, "gh" | "glab") && rest.iter().any(|word| matches!(*word, "pr" | "mr" | "release" | "workflow" | "api")) {
            // Unknown forge writes fail closed; query-only calls were excluded above.
            return true;
        }
    }
    [
        "npm publish", "pnpm publish", "cargo publish", "docker push", "podman push",
        "kubectl apply", "helm upgrade", "vercel --prod", "netlify deploy",
    ].iter().any(|needle| lower.contains(needle))
}

/// Directories whose text documents are planning artifacts rather than product
/// code. A WHITELIST on purpose: an unrecognized location fails closed, the same
/// way `is_review_safe_named_tool` fails closed on an unknown tool name.
const PLANNING_DOCUMENT_ROOTS: &[&str] = &[
    "docs/",
    "doc/",
    "design/",
    "designs/",
    "spec/",
    "specs/",
    "plan/",
    "plans/",
    "planning/",
    "rfc/",
    "rfcs/",
    "adr/",
    "adrs/",
    "notes/",
];

/// Prose extensions only. A `.rs`/`.json`/`.sh` under `docs/` is still product
/// material — build scripts and fixtures live in documentation trees too.
const PLANNING_DOCUMENT_EXTENSIONS: &[&str] = &[".md", ".markdown", ".txt"];

/// Files that steer an agent or front the repository. Editing these CHANGES
/// BEHAVIOUR — the one thing a review turn must not do — so they are excluded
/// even when they sit inside a documentation directory.
const BEHAVIOUR_BEARING_DOCUMENTS: &[&str] = &[
    "agents.md",
    "claude.md",
    "codex.md",
    "gemini.md",
    "readme.md",
    "contributing.md",
    ".cursorrules",
    "copilot-instructions.md",
];

/// Is this path a planning/design document — the legitimate output of a
/// review turn?
///
/// Tolerant about how the model spells the path (absolute or workspace-relative,
/// `/` or `\`, any case) and strict about what it may reach: a prose extension,
/// inside a documentation directory, that is not an agent-instruction file, with
/// no `..` traversal.
pub fn is_planning_document_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/").to_ascii_lowercase();
    if normalized.is_empty() || normalized.split('/').any(|segment| segment == "..") {
        return false;
    }
    if !PLANNING_DOCUMENT_EXTENSIONS
        .iter()
        .any(|extension| normalized.ends_with(extension))
    {
        return false;
    }
    let file_name = normalized.rsplit('/').next().unwrap_or_default();
    if BEHAVIOUR_BEARING_DOCUMENTS.contains(&file_name) {
        return false;
    }
    // Segment-anchored so `mydocs/a.md` and `src/docsystem/a.md` do not pass.
    PLANNING_DOCUMENT_ROOTS
        .iter()
        .any(|root| normalized.starts_with(root) || normalized.contains(&format!("/{root}")))
}

/// A write whose reach is fully pinned by one `path` argument, aimed at a
/// planning document. This is the ONLY mutation a review turn may perform.
///
/// Deliberately restricted to the two path-bounded write tools: a shell command
/// naming `docs/plan.md` can still touch anything else in the same line, so
/// `bash` mutations stay denied and the model is pushed onto `write_file`.
fn is_planning_document_write(tool_name: &str, args: &serde_json::Value) -> bool {
    if !matches!(tool_name, "write_file" | "edit_file") {
        return false;
    }
    args.get("path")
        .and_then(serde_json::Value::as_str)
        .is_some_and(is_planning_document_path)
}

/// A structural denial has to carry the allowed route, not just the refusal.
/// Without it the model retries the same write through a heredoc, then a patch,
/// then hands the blocker to the user (2026-07-30 field report).
fn review_only_denial(tool_name: &str) -> String {
    format!("当前是只读任务，已跳过 `{tool_name}`：该工具会写入或产生副作用；方案文档可用 write_file 写入 docs/。")
}

fn strict_read_only_denial(tool_name: &str) -> String {
    format!("当前是严格只读任务，已跳过 `{tool_name}`：不得创建、修改或删除工作区内的任何文件（包括 docs/ 等文档目录），请直接在回复中返回只读分析结论。")
}

/// Appended to the write tools' schema on a review turn, so the model learns the
/// bound from the tool description instead of from a denial after the fact.
const REVIEW_WRITE_SCOPE_NOTE: &str = " On this review-only turn the path MUST be a planning or design document inside a documentation directory (for example `docs/plans/<slug>.md`), with a `.md`, `.markdown`, or `.txt` extension. Writes to code, config, tests, or agent-instruction files such as AGENTS.md, CLAUDE.md and README.md are rejected until the user asks for implementation.";

/// Tools that cannot write or mutate workspace files on their own (`bash` is
/// additionally gated per-command by `review_command_mutation`).
fn is_strict_read_only_named_tool(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "read_file"
            | "glob"
            | "grep"
            | "kb_search"
            | "kb_get_chunk"
            | "read_pptx"
            | "read_xlsx"
            | "skill_list"
            | "skill_search"
            | "bash"
            // M131b: reading a public page is the most common read-only
            // request there is. Leaving the page reader out of this list left
            // `browser_session` as the only visible reader, and on a machine
            // without the extension that turn died on `browser_pairing_required`
            // without ever fetching the page (session 357f833f, 2026-10-21).
            | "web_fetch"
            | "browser_session"
    )
}

fn is_review_safe_named_tool(tool_name: &str) -> bool {
    is_strict_read_only_named_tool(tool_name)
        || matches!(
            tool_name,
            "memory_save"
                // Offered so a planning turn can persist its own document. The
                // per-call path check in `capability_denial` is what keeps them
                // narrow; without them here the tool is invisible and the model
                // resorts to a shell heredoc that the gate then blocks anyway.
                | "write_file"
                | "edit_file"
        )
}

pub fn tool_visible_for_capability(capability: TurnCapability, tool_name: &str) -> bool {
    match capability {
        TurnCapability::StrictReadOnly => is_strict_read_only_named_tool(tool_name),
        TurnCapability::ReviewOnly => is_review_safe_named_tool(tool_name),
        TurnCapability::Implement | TurnCapability::Deliver => true,
    }
}

/// Structural intent gate, evaluated before the permission gateway.
///
/// `args` is the raw tool payload: the review arm needs the target `path` to
/// tell a planning document apart from a product change (see
/// [`is_planning_document_path`]). Deriving it from `command` would be a string
/// round-trip through `completion_command_and_kind`, and would break for any
/// backend that formats its command line differently.
pub fn capability_denial(
    capability: TurnCapability,
    tool_name: &str,
    _command: &str,
    kind: &ToolKind,
    args: &serde_json::Value,
) -> Option<String> {
    match capability {
        TurnCapability::StrictReadOnly => {
            if tool_name == "bash" {
                return codefactory_agent_core::review_command_mutation(_command).map(|(segment, reason)| {
                    format!("当前是严格只读任务，已跳过片段 `{segment}`：{reason}。")
                });
            }
            let mutating = matches!(kind, ToolKind::Mutation | ToolKind::BackgroundServiceStart);
            if mutating || !is_strict_read_only_named_tool(tool_name) {
                Some(strict_read_only_denial(tool_name))
            } else {
                None
            }
        }
        TurnCapability::ReviewOnly => {
            // A planning document IS the deliverable of a review turn. Blocking
            // it forced the whole plan into the chat instead of onto disk.
            if is_planning_document_write(tool_name, args) {
                return None;
            }
            if tool_name == "bash" {
                return codefactory_agent_core::review_command_mutation(_command).map(|(segment, reason)| {
                    format!("当前是只读任务，已跳过片段 `{segment}`：{reason}。")
                });
            }
            let mutating = matches!(kind, ToolKind::Mutation | ToolKind::BackgroundServiceStart);
            if mutating || !is_review_safe_named_tool(tool_name) {
                Some(review_only_denial(tool_name))
            } else {
                None
            }
        }
        // M130: local writes follow write permission. Remote mutations use
        // the live session grant in PermissionGateway, which can ask once and
        // resume the exact call rather than returning a wording-level denial.
        TurnCapability::Implement | TurnCapability::Deliver => None,
    }
}

/// Convert a machine-classified, recoverable delivery stop into another
/// execution round. The ordinary blocked path intentionally finalizes, but a
/// delivery result with an explicit `next_action` is a state-machine edge, not
/// a terminal blocker. Two rounds are enough to repair metadata/BEHIND and to
/// return one real CI failure to implementation without creating an infinite
/// agent loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryRecoveryAction {
    pub prompt: String,
    pub retry_after: std::time::Duration,
    pub counts_as_repair_attempt: bool,
    /// What failed, and on which head. The caller hands the previous one back
    /// so repair is judged by CHANGE rather than by depth.
    pub signature: String,
}

/// `{code}|{stage}|{reached_state}|{commit_sha}` — the identity of a failure.
///
/// `commit_sha` is the load-bearing part: pushing a fix moves the head, so the
/// next verdict is genuinely unknown even when the message text repeats.
fn delivery_failure_signature(metadata: &serde_json::Value) -> String {
    let field = |key: &str| {
        metadata
            .get(key)
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
    };
    format!(
        "{}|{}|{}|{}",
        field("code"),
        field("stage"),
        field("reached_state"),
        field("commit_sha")
    )
}

/// Decide whether a blocked/waiting delivery should keep going.
///
/// **Progress, not depth, is the criterion.** A fixed `MAX_ATTEMPTS = 2` used to
/// end the turn here, so a CI failure that needed a third fix became a terminal
/// block — non-business blocking, which this product forbids. A count cannot
/// tell "actively repairing" from "spinning"; the failure signature can, and
/// pushing a fix moves `commit_sha` so even a repeated message on a new head
/// still reads as progress.
///
/// The only stop is an IDENTICAL failure on an UNCHANGED head. Waits never
/// stop: their signature repeats by design and GitHub is the actor that ends
/// them. The loop's own iteration and segment ceilings stay the backstop
/// against a pathological run.
pub fn recoverable_delivery_prompt(
    tool_name: &str,
    metadata: &serde_json::Value,
    previous_signature: Option<&str>,
) -> Option<DeliveryRecoveryAction> {
    const MAX_RETRY_AFTER_MS: u64 = 60_000;
    let recovery_class = metadata
        .get("recovery_class")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("agent_action_required");
    let is_retryable_wait = matches!(
        recovery_class,
        "wait_retryable" | "external_state_uncertain"
    );
    let signature = delivery_failure_signature(metadata);
    let spinning = !is_retryable_wait && previous_signature == Some(signature.as_str());
    if tool_name != "deliver_changes"
        || spinning
        || metadata
            .get("recoverable")
            .and_then(serde_json::Value::as_bool)
            != Some(true)
    {
        return None;
    }
    let next_action = metadata
        .get("next_action")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())?;
    let code = metadata
        .get("code")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("delivery_recoverable");
    let retry_after = if is_retryable_wait {
        std::time::Duration::from_millis(
            metadata
                .get("retry_after_ms")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(30_000)
                .clamp(1, MAX_RETRY_AFTER_MS),
        )
    } else {
        std::time::Duration::ZERO
    };
    let prompt = if is_retryable_wait {
        format!(
            "受控交付仍在等待可恢复的远端状态 `{code}`。这不是终态、权限问题或需要用户再次推动的阻断。\
等待退避已经完成；现在重新调用 deliver_changes 核对远端事实并续接同一 PR。\
不要创建新 PR，不要重复已经完成的外部动作，也不得使用 --admin、force push 或门禁绕过。\n恢复动作：{next_action}"
        )
    } else {
        format!(
            "受控交付返回可恢复状态 `{code}`。这不是终态，也不是权限问题。\
立即执行下面的恢复动作；若修改了代码或正文，完成验证后再次调用 deliver_changes 续接同一 PR。\
只要每次尝试都改变了失败签名或推进了 head，就继续修下去——没有次数上限，\
只有「同一个失败在同一个 head 上原地重复」才是真的走不下去。\
恢复过程必须保留 required checks，并继续使用受控交付；禁止 --admin、force push 和门禁绕过。\n恢复动作：{next_action}"
        )
    };
    Some(DeliveryRecoveryAction {
        prompt,
        retry_after,
        counts_as_repair_attempt: !is_retryable_wait,
        signature,
    })
}

/// A completion-policy denial, kept STRUCTURED so each surface can word it its
/// own way (keystone slice 4.8c b4) — the desktop's user-facing sentence and the
/// eval sidecar's `policy denied command ({rule}): {reason}` are different
/// contracts. Formatting happens in `PermissionGateway::format_budget_denial`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetDenial {
    pub rule: String,
    pub reason: String,
}

#[allow(clippy::too_many_arguments)]
pub fn autonomous_budget_denial(
    wall_budget_applies: bool,
    remaining_model_rounds: u32,
    // `(remaining, total)` seconds — `None` on surfaces without a wall clock,
    // which is exactly what the old call passed (slice 4.8c b3).
    wall_time: Option<(u64, u64)>,
    evidence: &CompletionEvidence,
    // Pre-classified by the ToolBackend (slice 4.8c b5) — see
    // `ToolBackend::classify`. Deriving it here would re-introduce the
    // `tool_name == "bash"` trap for surfaces whose shell tool has another name.
    command: &str,
    kind: &ToolKind,
    working_directory: &Path,
) -> Option<BudgetDenial> {
    // Interactive chat (wall budget off) is not constrained by the round budget,
    // but deterministic completion invariants still apply to model tools.
    let effective_remaining = if !wall_budget_applies {
        u32::MAX
    } else {
        remaining_model_rounds
    };
    match evaluate_budget_command_with_time_in_directory(
        effective_remaining,
        wall_time,
        evidence,
        command,
        kind,
        working_directory.to_str(),
    ) {
        PolicyDecision::Allow => None,
        PolicyDecision::Deny { rule, reason } => Some(BudgetDenial { rule, reason }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unverified_release_warning_never_invents_modifications_and_names_the_blockers() {
        // A read-only turn that exhausts recovery must not be told a story about
        // unverified modifications it never made: that fixed sentence is what sent
        // pure-analysis turns chasing verification evidence for work that does not
        // exist. The real blockers stop being log-only so the user can see why.
        let mut read_only = CompletionGate::new(true).evidence();
        read_only.last_mutation_sequence = None;
        read_only.blockers = vec!["at least one successful verification is required".to_owned()];
        let warning = unverified_release_warning(&read_only);
        assert!(!warning.contains("修改后"), "read-only turn claimed modifications: {warning}");
        assert!(warning.contains("未修改"), "read-only turn must say so: {warning}");
        assert!(
            warning.contains("successful verification"),
            "the real blocker must reach the user: {warning}"
        );

        // A turn that did mutate keeps the modification-shaped wording.
        let mut mutated = CompletionGate::new(true).evidence();
        mutated.last_mutation_sequence = Some(7);
        mutated.blockers = vec!["at least one successful verification is required".to_owned()];
        let warning = unverified_release_warning(&mutated);
        assert!(warning.contains("修改"), "mutation turn lost its wording: {warning}");
    }

    #[test]
    fn inspection_budget_denies_only_exhausted_read_only_calls() {
        // Fires only when the allowance is spent AND the call is ReadOnly.
        assert!(inspection_budget_denial(false, false, &ToolKind::ReadOnly).is_none());
        assert!(inspection_budget_denial(true, false, &ToolKind::Mutation).is_none());
        let d = inspection_budget_denial(true, false, &ToolKind::ReadOnly)
            .expect("exhausted + read-only denies");
        assert_eq!(d.rule, "inspection_budget");
        assert!(d.reason.contains("initial inspection is exhausted"));
        // The reason switches once a mutation has been seen.
        let d = inspection_budget_denial(true, true, &ToolKind::ReadOnly).unwrap();
        assert!(d.reason.contains("post-change inspection is exhausted"));
    }

    fn no_args() -> serde_json::Value {
        serde_json::json!({})
    }

    fn write_to(path: &str) -> serde_json::Value {
        serde_json::json!({"path": path, "content": "# plan\n"})
    }

    #[test]
    fn explicit_action_intent_is_enforced_before_tool_permission() {
        assert!(capability_denial(
            TurnCapability::ReviewOnly,
            "edit_file",
            "edit_file src/lib.rs",
            &ToolKind::Mutation,
            &write_to("src/lib.rs"),
        )
        .is_some());
        assert!(capability_denial(
            TurnCapability::ReviewOnly,
            "bash",
            "git status --short",
            &ToolKind::ReadOnly,
            &no_args(),
        )
        .is_none());
        assert!(capability_denial(
            TurnCapability::Implement,
            "deliver_changes",
            "deliver_changes",
            &ToolKind::Mutation,
            &no_args(),
        )
        .is_none());
        assert!(capability_denial(
            TurnCapability::Implement,
            "bash",
            "git push origin feat/x",
            &ToolKind::Mutation,
            &no_args(),
        )
        .is_none());
        assert!(capability_denial(
            TurnCapability::Deliver,
            "deliver_changes",
            "deliver_changes",
            &ToolKind::Mutation,
            &no_args(),
        )
        .is_none());
    }

    #[test]
    fn recoverable_delivery_blocker_returns_to_execution_with_a_bound() {
        let metadata = serde_json::json!({
            "status": "blocked",
            "code": "delivery_ci_failed",
            "recoverable": true,
            "next_action": "读取失败 check，修复后重新调用 deliver_changes",
            "pr_url": "https://example.test/pull/7"
        });

        let first = recoverable_delivery_prompt("deliver_changes", &metadata, None)
            .expect("the first recovery must continue the delivery loop");
        assert!(first.prompt.contains("读取失败 check"));
        assert!(first.prompt.contains("deliver_changes"));
        assert!(!first.prompt.contains("只生成阻断总结"));
        assert!(first.counts_as_repair_attempt);

        // The identical failure on an unchanged head is the one real dead end.
        assert!(
            recoverable_delivery_prompt("deliver_changes", &metadata, Some(&first.signature))
                .is_none()
        );
    }

    #[test]
    fn retryable_delivery_wait_is_not_turned_into_a_terminal_blocker_after_two_polls() {
        let metadata = serde_json::json!({
            "status": "waiting",
            "code": "delivery_merge_queued",
            "recovery_class": "wait_retryable",
            "recoverable": true,
            "retry_after_ms": 30_000,
            "next_action": "等待远端门禁产生新状态后续接同一 PR",
            "pr_url": "https://example.test/pull/7"
        });

        let third_poll = recoverable_delivery_prompt("deliver_changes", &metadata, None)
            .expect("a remote waiting state is active work, not an exhausted repair attempt");
        assert!(third_poll.prompt.contains("等待远端门禁"));
        assert!(third_poll.prompt.contains("同一 PR"));
        assert!(!third_poll.prompt.contains("第 3/2 次"));
        assert!(!third_poll.counts_as_repair_attempt);
        assert_eq!(third_poll.retry_after, std::time::Duration::from_secs(30));
    }

    #[test]
    fn delivery_wait_does_not_mutate_generic_completion_evidence() {
        let mut gate = CompletionGate::default();
        let before = gate.evidence();
        let mut progress = ProgressTracker::new(8);
        let mut sequence = 0;
        let result = crate::tool::ToolInvocationResult {
            content: "remote checks pending".into(),
            is_error: false,
            status: crate::tool::ToolExecutionStatus::Waiting,
            command: "deliver_changes".into(),
            kind: ToolKind::Mutation,
            return_code: None,
            stdout: String::new(),
            stderr: String::new(),
            error: None,
            metadata: None,
            next_working_directory: None,
            duration_ms: 30_000,
        };

        let record = record_completion_outcome(
            &mut gate,
            &mut progress,
            &mut sequence,
            Path::new("/tmp"),
            "delivery-wait",
            &result,
        );

        assert_eq!(sequence, 0);
        assert!(!record.succeeded);
        assert_eq!(gate.evidence(), before);
    }

    #[test]
    fn delivery_metadata_is_arbitrated_instead_of_trusting_tool_done() {
        let result = |delivery_state: &str, reached: &str, pr: Option<u64>, sha: Option<&str>| {
            crate::tool::ToolInvocationResult {
                content: "structured delivery result".into(),
                is_error: false,
                status: crate::tool::ToolExecutionStatus::Done,
                command: "deliver_changes".into(),
                kind: ToolKind::ReadOnly,
                return_code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
                error: None,
                metadata: Some(serde_json::json!({
                    "delivery_state": delivery_state,
                    "requested_ceiling": "through_release",
                    "reached_state": reached,
                    "pr_number": pr,
                    "commit_sha": sha,
                })),
                next_working_directory: None,
                duration_ms: 1,
            }
        };
        let mut gate = CompletionGate::default();
        let mut progress = ProgressTracker::new(8);
        let mut sequence = 0;
        record_completion_outcome(
            &mut gate,
            &mut progress,
            &mut sequence,
            Path::new("/tmp"),
            "noop",
            &result("noop", "local", None, None),
        );
        let incomplete = gate.evidence();
        assert!(incomplete.delivery_completion_required);
        assert!(!incomplete.delivery_completion_satisfied);
        assert!(!incomplete.completed);

        record_completion_outcome(
            &mut gate,
            &mut progress,
            &mut sequence,
            Path::new("/tmp"),
            "live",
            &result("delivered", "live_verified", Some(7), Some("abc")),
        );
        let complete = gate.evidence();
        assert!(complete.delivery_completion_satisfied);
        assert!(!complete
            .blockers
            .iter()
            .any(|blocker| blocker.contains("delivery completion arbitration")));
    }

    #[test]
    fn non_delivery_or_nonrecoverable_blockers_still_finalize() {
        let blocked = serde_json::json!({
            "recoverable": false,
            "next_action": "ask a human"
        });
        assert!(recoverable_delivery_prompt("deliver_changes", &blocked, None).is_none());

        let unrelated = serde_json::json!({
            "recoverable": true,
            "next_action": "retry"
        });
        assert!(recoverable_delivery_prompt("browser_session", &unrelated, None).is_none());
    }

    fn delivery_meta(code: &str, sha: &str) -> serde_json::Value {
        serde_json::json!({
            "recoverable": true,
            "recovery_class": "agent_action_required",
            "code": code,
            "stage": "ci",
            "reached_state": "pr_open",
            "commit_sha": sha,
            "next_action": "读取失败日志，修复后重新调用",
        })
    }

    // 2026-08-05 trajectory: 54 blocked deliveries in one week, not one of them
    // a business decision — 18 were real CI failures. `MAX_ATTEMPTS = 2` turned
    // "this needs a third fix" into a terminal block, which is exactly the
    // non-business blocking this product forbids. Depth cannot tell repairing
    // from spinning; the failure signature can.

    #[test]
    fn repair_continues_as_long_as_the_failure_signature_keeps_changing() {
        let first = recoverable_delivery_prompt(
            "deliver_changes",
            &delivery_meta("ci_blocked", "aaa"),
            None,
        )
        .expect("first failure is recoverable");
        // A different failure — the agent fixed the first one.
        let second = recoverable_delivery_prompt(
            "deliver_changes",
            &delivery_meta("lint_blocked", "bbb"),
            Some(&first.signature),
        )
        .expect("a different failure is progress");
        // Same message, NEW head: a fix was pushed, so the verdict is unknown.
        assert!(
            recoverable_delivery_prompt(
                "deliver_changes",
                &delivery_meta("lint_blocked", "ccc"),
                Some(&second.signature),
            )
            .is_some(),
            "a new commit means the next result is not yet known"
        );

        // Far past the old cap of 2 — depth is no longer the criterion.
        let mut previous = second.signature.clone();
        for round in 0..8 {
            let action = recoverable_delivery_prompt(
                "deliver_changes",
                &delivery_meta("ci_blocked", &format!("sha{round}")),
                Some(&previous),
            )
            .unwrap_or_else(|| panic!("round {round} still shows progress"));
            previous = action.signature;
        }
    }

    #[test]
    fn only_an_identical_failure_on_an_unchanged_head_is_terminal() {
        let meta = delivery_meta("ci_blocked", "aaa");
        let first = recoverable_delivery_prompt("deliver_changes", &meta, None).unwrap();
        assert!(
            recoverable_delivery_prompt("deliver_changes", &meta, Some(&first.signature)).is_none(),
            "same failure, same head, nothing moved — the one honest stop"
        );
        assert!(
            !first.prompt.contains("第 2/2"),
            "the prompt must not promise a fixed budget any more: {}",
            first.prompt
        );
    }

    #[test]
    fn a_wait_never_becomes_terminal_however_often_it_repeats() {
        // A wait reports the same signature every poll by design, and GitHub is
        // the actor that ends it. Counting those as failed repairs is what made
        // ordinary waiting look like blocking.
        let waiting = serde_json::json!({
            "recoverable": true,
            "recovery_class": "wait_retryable",
            "code": "ci_pending",
            "stage": "ci",
            "reached_state": "pr_open",
            "commit_sha": "aaa",
            "next_action": "等待 CI 结论",
        });
        let first = recoverable_delivery_prompt("deliver_changes", &waiting, None).unwrap();
        assert!(!first.counts_as_repair_attempt);
        assert!(
            recoverable_delivery_prompt("deliver_changes", &waiting, Some(&first.signature))
                .is_some(),
            "a repeated wait must keep waiting, not turn into a block"
        );
    }

    #[test]
    fn uncertain_external_side_effect_reconciles_without_counting_as_repair() {
        let waiting = serde_json::json!({
            "recoverable": true,
            "recovery_class": "external_state_uncertain",
            "code": "delivery_external_state_uncertain",
            "stage": "release",
            "reached_state": "merged",
            "commit_sha": "aaa",
            "retry_after_ms": 30_000,
            "next_action": "只读核对远端发布事实，禁止重复触发",
        });
        let first = recoverable_delivery_prompt("deliver_changes", &waiting, None).unwrap();
        assert!(!first.counts_as_repair_attempt);
        assert!(first.prompt.contains("禁止重复触发"));
        assert!(
            recoverable_delivery_prompt("deliver_changes", &waiting, Some(&first.signature))
                .is_some(),
            "an uncertain side effect remains a system-owned reconciliation wait"
        );
    }

    #[test]
    fn review_denial_does_not_ask_the_user_to_repeat_authorization() {
        let denial = capability_denial(
            TurnCapability::ReviewOnly,
            "bash",
            "touch sentinel",
            &ToolKind::Mutation,
            &no_args(),
        )
        .expect("mutation must be denied");
        assert!(!denial.contains("请由用户明确要求"));
        assert!(!denial.contains("不要要求用户重复确认"));
    }

    /// M131b-R2 field evidence (session `357f833f`, 2026-10-21): the user
    /// asked a read-only turn to read a Wikipedia URL. `web_fetch` existed in
    /// v1.91.0 but was filtered out of the ReviewOnly tool list, so the model
    /// only saw `browser_session`, tried `attach`, and stopped on
    /// `browser_pairing_required` without ever reading the page.
    #[test]
    fn m131b_review_turns_can_see_the_page_reader() {
        assert!(
            tool_visible_for_capability(TurnCapability::ReviewOnly, "web_fetch"),
            "a read-only turn that says \"read this URL\" must be offered web_fetch, \
             or the only visible reader is the browser and it needs pairing"
        );
        assert!(capability_denial(
            TurnCapability::ReviewOnly,
            "web_fetch",
            "web_fetch https://en.wikipedia.org/wiki/Unix_philosophy",
            &ToolKind::ReadOnly,
            &serde_json::json!({"url": "https://en.wikipedia.org/wiki/Unix_philosophy"}),
        )
        .is_none());
        // M131b-R1: the same field session lost a `git status` / `git branch
        // --show-current` probe to the review-only gate. The classifier now
        // reports it as a read, so the gate must let it through.
        let status_probe = "git status --short --branch; git branch --show-current";
        assert!(
            capability_denial(
                TurnCapability::ReviewOnly,
                "bash",
                status_probe,
                &codefactory_agent_core::classify_command(status_probe, 30_000),
                &serde_json::json!({ "command": status_probe }),
            )
            .is_none(),
            "a ref-listing probe is not a review-only violation"
        );

        let defs = vec![
            definition("web_fetch", "Read the text of a web page."),
            definition("browser_session", "Read live web pages."),
            definition("write_file", "Create or overwrite a file."),
        ];
        let review =
            active_tool_definitions_for_capability(&defs, false, TurnCapability::ReviewOnly);
        let names = review
            .iter()
            .map(|definition| definition.function.name.as_str())
            .collect::<Vec<_>>();
        assert!(
            names.contains(&"web_fetch"),
            "the schema the model receives must carry web_fetch: {names:?}"
        );
    }

    #[test]
    fn review_only_fails_closed_for_unknown_name_prefixed_tools() {
        for name in ["read_and_delete", "get_and_publish", "list_then_write"] {
            assert!(!tool_visible_for_capability(
                TurnCapability::ReviewOnly,
                name
            ));
            assert!(capability_denial(
                TurnCapability::ReviewOnly,
                name,
                name,
                &ToolKind::ReadOnly,
                &no_args(),
            )
            .is_some());
        }
    }

    // ── Planning documents are the deliverable of a review turn ─────────────
    //
    // The motivating field report (2026-07-30): the user asked for a design
    // ("不要改代码，先给方案"), the turn correctly became ReviewOnly, and then
    // every attempt to persist that design — `python3 - <<PY … write_text`,
    // `apply_patch` adding `docs/specs/feature-specs/*.md` — was structurally
    // denied. ReviewOnly conflated "do not change the product" with "do not
    // write anything at all", so a planning turn could not produce its own
    // artifact and dumped the whole plan into the chat instead.

    #[test]
    fn review_only_allows_the_planning_document_it_exists_to_produce() {
        for path in [
            "docs/specs/feature-specs/on-demand-embedded-browser-pane.md",
            "docs/design/session-execution-governance-ux-design.md",
            "docs/plans/intent-recognition-planning.md",
            "docs/long-tasks/keystone-headless-runner.md",
            "design/notes.txt",
            "specs/rfc-0001.markdown",
        ] {
            assert!(
                capability_denial(
                    TurnCapability::ReviewOnly,
                    "write_file",
                    &format!("write_file {path}"),
                    &ToolKind::Mutation,
                    &write_to(path),
                )
                .is_none(),
                "{path} is the planning artifact of a review turn, not a product change"
            );
        }
        // edit_file on an existing planning document is the same class.
        assert!(capability_denial(
            TurnCapability::ReviewOnly,
            "edit_file",
            "edit_file docs/specs/feature-specs/mvp-agent-client.md",
            &ToolKind::Mutation,
            &serde_json::json!({
                "path": "docs/specs/feature-specs/mvp-agent-client.md",
                "old_string": "a",
                "new_string": "b",
            }),
        )
        .is_none());
    }

    #[test]
    fn review_only_still_refuses_code_config_and_agent_instruction_writes() {
        for path in [
            // Product code and config are never a planning artifact …
            "src/main.rs",
            "src/agent/dispatch.rs",
            "package.json",
            "src-tauri/Cargo.toml",
            "docs/scripts/build.sh",
            "docs/config.json",
            "migrations/003_add_column.sql",
            // … nor is a test, even a Markdown-adjacent one …
            "tests/plan.spec.ts",
            // … nor are the files that steer the agent itself. Editing those
            // changes behaviour, which is exactly what a review turn must not do.
            "AGENTS.md",
            "CLAUDE.md",
            "README.md",
            "docs/AGENTS.md",
            ".cursorrules",
            // … and traversal out of the workspace fails closed.
            "docs/../../../etc/notes.md",
        ] {
            assert!(
                capability_denial(
                    TurnCapability::ReviewOnly,
                    "write_file",
                    &format!("write_file {path}"),
                    &ToolKind::Mutation,
                    &write_to(path),
                )
                .is_some(),
                "{path} must stay blocked until the user asks for implementation"
            );
        }
    }

    #[test]
    fn review_only_keeps_shell_writes_blocked_because_a_command_has_no_path_bound() {
        // The screenshot's exact escape hatches. A shell command can touch
        // anything, so it cannot be admitted by path — the model must be pushed
        // onto `write_file` instead.
        for command in [
            "python3 - <<'PY'\nPath('docs/plans/x.md').write_text('…')\nPY",
            "apply_patch <<'PATCH'\n*** Add File: docs/plans/x.md\nPATCH",
            "echo '# plan' > docs/plans/x.md",
            "cat > docs/plans/x.md",
        ] {
            assert!(
                capability_denial(
                    TurnCapability::ReviewOnly,
                    "bash",
                    command,
                    &ToolKind::Mutation,
                    &serde_json::json!({"command": command}),
                )
                .is_some(),
                "{command:?} is an unbounded mutation even though it names a docs path"
            );
        }
    }

    #[test]
    fn review_denial_names_the_route_instead_of_only_saying_no() {
        // A gate that only blocks makes the model retry the same write three
        // ways and then hand the blocker to the user. It must point at the
        // allowed route in the same breath.
        let denial = capability_denial(
            TurnCapability::ReviewOnly,
            "bash",
            "python3 - <<'PY'\nPath('docs/x.md').write_text('…')\nPY",
            &ToolKind::Mutation,
            &serde_json::json!({"command": "python3 -"}),
        )
        .expect("shell mutation must be denied");
        assert!(denial.contains("python3"), "names the denied segment");
        assert!(denial.contains("写入"), "explains the side effect");
        assert!(!denial.contains("不要要求用户重复确认"));
        assert!(!denial.contains("请由用户明确要求"));
        assert!(!denial.contains("本回合"));
        assert!(!denial.contains("账号权限"));
    }

    #[test]
    fn deliver_intent_routes_raw_delivery_commands_to_permission_gateway() {
        assert!(capability_denial(
            TurnCapability::Deliver,
            "bash",
            "gh pr merge 281 --squash --auto",
            &ToolKind::Mutation,
            &serde_json::json!({"command": "gh pr merge 281 --squash --auto"}),
        ).is_none());
    }

    #[test]
    fn planning_document_detection_is_a_whitelist_and_fails_closed() {
        assert!(is_planning_document_path("docs/plans/a.md"));
        assert!(is_planning_document_path("DOCS/PLANS/A.MD"));
        assert!(is_planning_document_path(r"docs\plans\a.md"));
        assert!(is_planning_document_path(
            "/Users/leo/Projects/CodeFactory/docs/specs/a.md"
        ));
        // Right extension, wrong place — a whitelist, not "any Markdown".
        assert!(!is_planning_document_path("notes.md"));
        assert!(!is_planning_document_path("src/plan.md"));
        // Right place, wrong extension.
        assert!(!is_planning_document_path("docs/plans/a.rs"));
        assert!(!is_planning_document_path("docs/plans/a"));
        // Substring near-misses must not open the gate.
        assert!(!is_planning_document_path("src/docsystem/a.md"));
        assert!(!is_planning_document_path("mydocs/a.md"));
        assert!(!is_planning_document_path(""));
    }

    #[test]
    fn review_turns_expose_the_write_tools_scoped_to_documents() {
        for name in ["write_file", "edit_file"] {
            assert!(
                tool_visible_for_capability(TurnCapability::ReviewOnly, name),
                "{name} must be offered, or the model falls back to a shell heredoc"
            );
        }
        assert!(!tool_visible_for_capability(
            TurnCapability::ReviewOnly,
            "deliver_changes"
        ));

        let defs = vec![
            definition("write_file", "Create or overwrite a file."),
            definition("read_file", "Read a file."),
        ];
        let review =
            active_tool_definitions_for_capability(&defs, false, TurnCapability::ReviewOnly);
        let write = review
            .iter()
            .find(|d| d.function.name == "write_file")
            .expect("write_file stays available on a review turn");
        assert!(
            write.function.description.contains("docs/"),
            "the document-only bound belongs in the schema the model reads, \
             not only in the denial it gets afterwards: {}",
            write.function.description
        );
        // Unrelated tools and other capabilities keep their exact description.
        assert_eq!(
            review
                .iter()
                .find(|d| d.function.name == "read_file")
                .unwrap()
                .function
                .description,
            "Read a file."
        );
        let implement =
            active_tool_definitions_for_capability(&defs, false, TurnCapability::Implement);
        assert_eq!(
            implement
                .iter()
                .find(|d| d.function.name == "write_file")
                .unwrap()
                .function
                .description,
            "Create or overwrite a file."
        );
    }

    #[test]
    fn strict_read_only_hides_write_tools_and_blocks_all_docs_and_code_mutations() {
        for forbidden in [
            "write_file",
            "edit_file",
            "memory_save",
            "apply_patch",
            "delete_file",
            "deliver_changes",
            "delegate_tasks",
        ] {
            assert!(
                !tool_visible_for_capability(TurnCapability::StrictReadOnly, forbidden),
                "strict read-only must hide {forbidden}"
            );
        }
        for allowed in ["read_file", "glob", "grep", "bash", "web_fetch"] {
            assert!(
                tool_visible_for_capability(TurnCapability::StrictReadOnly, allowed),
                "strict read-only must still allow {allowed}"
            );
        }

        let defs = vec![
            definition("write_file", "Create or overwrite a file."),
            definition("edit_file", "Edit an existing file."),
            definition("memory_save", "Save a memory note."),
            definition("read_file", "Read a file."),
            definition("bash", "Run a shell command."),
        ];
        let advertised = active_tool_definitions_for_capability(
            &defs,
            false,
            TurnCapability::StrictReadOnly,
        );
        let names: Vec<&str> = advertised.iter().map(|d| d.function.name.as_str()).collect();
        assert_eq!(names, vec!["read_file", "bash"]);

        // Even planning documents under docs/ are hard-denied in StrictReadOnly.
        for path in [
            "docs/plans/draft.md",
            "docs/specs/feature-specs/example.md",
            "docs/notes/scratch.txt",
            "src/lib.rs",
        ] {
            for tool in ["write_file", "edit_file"] {
                let denial = capability_denial(
                    TurnCapability::StrictReadOnly,
                    tool,
                    &format!("{tool} {path}"),
                    &ToolKind::Mutation,
                    &serde_json::json!({ "path": path, "content": "# draft\n" }),
                )
                .unwrap_or_else(|| panic!("strict read-only must deny {tool} on {path}"));
                assert!(
                    !denial.contains("可用 write_file"),
                    "strict read-only denial must never suggest writing docs/: {denial}"
                );
            }
        }

        // Indirect writes/deletes through bash are denied too.
        for cmd in [
            "echo '# draft' > docs/plans/draft.md",
            "rm docs/existing.md",
            "unlink docs/existing.md",
            "truncate -s 0 docs/existing.md",
            "rmdir docs/empty",
            "ln -s /tmp/a docs/link",
            "python3 -c \"open('docs/plans/draft.md','w').write('x')\"",
        ] {
            assert!(
                capability_denial(
                    TurnCapability::StrictReadOnly,
                    "bash",
                    cmd,
                    &ToolKind::ReadOnly,
                    &serde_json::json!({ "command": cmd }),
                )
                .is_some(),
                "strict read-only must deny mutating bash command: {cmd}"
            );
        }

        // Read-only probes and project tests remain permitted.
        for cmd in ["git status --short", "cargo test --lib dispatch", "rg TurnCapability src-tauri/"] {
            assert!(
                capability_denial(
                    TurnCapability::StrictReadOnly,
                    "bash",
                    cmd,
                    &ToolKind::ReadOnly,
                    &serde_json::json!({ "command": cmd }),
                )
                .is_none(),
                "strict read-only must allow read-only probe/test command: {cmd}"
            );
        }
    }

    fn definition(name: &str, description: &str) -> ToolDefinition {
        ToolDefinition {
            r#type: "function".into(),
            function: crate::types::FunctionDefinition {
                name: name.into(),
                description: description.into(),
                parameters: serde_json::json!({"type": "object"}),
            },
        }
    }

    #[test]
    fn steer_never_refills_the_turn_recovery_budget() {
        assert_eq!(completion_recovery_attempts_after_steer(0), 0);
        assert_eq!(completion_recovery_attempts_after_steer(1), 1);
    }

    /// CF-MSP-R3: a round that made real progress must not spend the technical
    /// recovery budget, and only a round that changed nothing may.
    #[test]
    fn msp_r3_progress_rounds_do_not_spend_the_recovery_budget() {
        // Continuously productive rounds never reach the limit: 200 reversals
        // of a "made progress" round stay at zero.
        let mut attempts = 0_u32;
        for _ in 0..200 {
            attempts = completion_recovery_attempts_after_rejection(attempts, true);
        }
        assert_eq!(
            attempts, 0,
            "a round with new valid work is progress, not a recovery"
        );

        // A productive round in the middle does not refund earlier stagnation.
        let charged = completion_recovery_attempts_after_rejection(2, false);
        assert_eq!(charged, 3, "a no-progress round still counts");
        assert_eq!(
            completion_recovery_attempts_after_rejection(charged, true),
            charged,
            "progress keeps the already-spent total without adding to it"
        );

        // Consecutive no-progress rounds still stop at the limit; progress is
        // never a way to loop forever.
        let limit = 3_u32;
        let mut attempts = 0_u32;
        let mut rounds = 0_u32;
        while completion_finalization(
            &evidence(false, &["x"]),
            attempts,
            FinalizationPolicy::BlockOnIncomplete,
            limit,
        ) != CompletionFinalization::Blocked(completion_blocked_message(&evidence(false, &["x"])))
        {
            attempts = completion_recovery_attempts_after_rejection(attempts, false);
            rounds += 1;
            assert!(rounds < 50, "no-progress rounds must still hit the limit");
        }
        assert_eq!(attempts, limit);
    }

    #[test]
    fn delivery_and_parallel_tools_are_never_classified_as_read_only() {
        for name in [
            "deliver_changes",
            "delegate_tasks",
            "dispatch_parallel_tasks",
        ] {
            let (_, kind) = completion_command_and_kind(name, &serde_json::json!({}));
            assert_eq!(kind, ToolKind::Mutation, "{name}");
        }
    }

    #[test]
    fn skill_fetch_is_a_mutation_and_is_not_visible_to_review_only_turns() {
        let (_, kind) = completion_command_and_kind("skill_fetch", &serde_json::json!({}));
        assert_eq!(kind, ToolKind::Mutation);
        assert!(!tool_visible_for_capability(
            TurnCapability::ReviewOnly,
            "skill_fetch"
        ));
        assert!(capability_denial(
            TurnCapability::ReviewOnly,
            "skill_fetch",
            "skill_fetch",
            &kind,
            &serde_json::json!({"source": "python-expert"}),
        )
        .is_some());
    }

    #[test]
    fn browser_screenshot_is_a_workspace_mutation_but_observation_stays_read_only() {
        let (_, screenshot) = completion_command_and_kind(
            "browser_session",
            &serde_json::json!({"action":"screenshot","path":"proof/page.png"}),
        );
        assert_eq!(screenshot, ToolKind::Mutation);
        assert!(capability_denial(
            TurnCapability::ReviewOnly,
            "browser_session",
            "browser_session screenshot",
            &screenshot,
            &serde_json::json!({"action": "screenshot", "path": "proof/page.png"}),
        )
        .is_some());

        for action in ["open", "attach", "snapshot", "tabs", "select_tab", "close"] {
            let (_, kind) = completion_command_and_kind(
                "browser_session",
                &serde_json::json!({"action":action}),
            );
            assert_eq!(kind, ToolKind::RuntimeProbe, "{action}");
        }
    }

    #[test]
    fn the_default_classifier_is_bash_only_which_is_why_backends_override_it() {
        // Pins the trap this seam exists for: the DEFAULT rule classifies a
        // shell tool named anything other than `bash` as ReadOnly. A surface
        // whose tool is `run_shell` MUST override `ToolBackend::classify`, or
        // every call reads ReadOnly and inspection_budget_denial fires on all
        // of them.
        let args = serde_json::json!({"command": "rm -rf build"});
        let (_, bash_kind) = completion_command_and_kind("bash", &args);
        let (_, other_kind) = completion_command_and_kind("run_shell", &args);
        assert!(
            !matches!(bash_kind, ToolKind::ReadOnly),
            "bash is classified"
        );
        assert!(
            matches!(other_kind, ToolKind::ReadOnly),
            "non-bash falls back to ReadOnly — the reason ToolBackend::classify is overridable"
        );
    }

    #[test]
    fn a_powershell_download_is_the_same_client_as_curl() {
        let kind_of = |command: &str| {
            completion_command_and_kind("bash", &serde_json::json!({ "command": command })).1
        };
        let curl = kind_of("curl -fsSL http://127.0.0.1:9/payload.txt -o fetched.txt");
        assert!(
            matches!(curl, ToolKind::FunctionalProbe { .. }),
            "a loopback download is a functional probe, got {curl:?}"
        );
        for command in [
            "Invoke-WebRequest -UseBasicParsing -Uri http://127.0.0.1:9/payload.txt -OutFile fetched.txt",
            "iwr -Uri http://127.0.0.1:9/payload.txt -OutFile fetched.txt",
        ] {
            assert_eq!(
                kind_of(command),
                curl,
                "a PowerShell fetch writing a local file must classify exactly like curl: {command}"
            );
        }
    }

    #[test]
    fn source_compatibility_log_uses_the_actual_tool_and_process_exit() {
        use crate::tool::{ToolExecutionStatus, ToolInvocationResult};
        use serde_json::json;

        let cwd = Path::new("/tmp");
        let mut gate = CompletionGate::new_for_instruction(true, "source compatibility");
        let mut progress = ProgressTracker::new(8);
        let mut seq = 0;
        let mut record = |gate: &mut CompletionGate, name, args, exit| {
            let (command, kind) = completion_command_and_kind(name, &args);
            let ok = exit == Some(0);
            let result = ToolInvocationResult {
                content: String::new(),
                is_error: !ok,
                status: if ok {
                    ToolExecutionStatus::Done
                } else {
                    ToolExecutionStatus::Error
                },
                command,
                kind,
                return_code: exit,
                stdout: String::new(),
                stderr: String::new(),
                error: None,
                metadata: Some(json!({"native_process_exit":{"code":101}})),
                next_working_directory: None,
                duration_ms: 1,
            };
            record_completion_outcome(gate, &mut progress, &mut seq, cwd, "fixture", &result);
        };
        let allowed = |gate: &CompletionGate, name, args| {
            let (command, kind) = completion_command_and_kind(name, &args);
            let evidence = evidence_for_call(gate, name, &args, false);
            autonomous_budget_denial(false, 30, None, &evidence, &command, &kind, cwd).is_none()
        };
        let check = json!({"command":"cargo test migration > /tmp/migration.log 2>&1"});
        let tail = json!({"command":"tail -n 80 /tmp/migration.log"});
        let read = json!({"path":"/tmp/migration.log", "limit":80});
        record(&mut gate, "edit_file", json!({"path":"src/input.rs"}), Some(0));
        record(&mut gate, "bash", check.clone(), None);
        assert!(!allowed(&gate, "bash", tail.clone()));
        record(&mut gate, "bash", check.clone(), Some(1));
        assert!(!allowed(&gate, "bash", tail.clone()));
        record(&mut gate, "bash", check, Some(101));
        assert!(allowed(&gate, "bash", tail.clone()));
        assert!(allowed(&gate, "read_file", read.clone()));

        // A status receipt is scoped to a successful native plan save. A
        // same-name command or a change of workspace cannot carry it over.
        for (tool, command, ok, moved, keep) in [
            ("update_plan", "update_plan", true, false, true),
            ("bash", "update_plan", true, false, false),
            ("update_plan", "mcp:update_plan", true, false, false),
            ("update_plan", "update_plan", false, false, false),
            ("update_plan", "update_plan", true, true, false),
        ] {
            let mut copy = gate.clone();
            let mut tracker = ProgressTracker::new(8);
            let mut call_seq = copy.evidence().outcome_count as u64;
            let result = ToolInvocationResult {
                content: String::new(),
                is_error: !ok,
                status: if ok { ToolExecutionStatus::Done } else { ToolExecutionStatus::Error },
                command: command.into(),
                kind: ToolKind::Mutation,
                return_code: None,
                stdout: String::new(),
                stderr: String::new(),
                error: None,
                metadata: Some(json!({"plan_change": "progress"})),
                next_working_directory: moved.then(|| "/other".into()),
                duration_ms: 1,
            };
            let saved = record_tool_completion(
                tool, &mut copy, &mut tracker, &mut call_seq, cwd, "plan", &result,
            );
            assert!(!saved.plan_annotation);
            assert_eq!(saved.succeeded, ok);
            assert_eq!(allowed(&copy, "read_file", read.clone()), keep);
            assert!(copy.has_failed_project_test());
            if keep {
                assert!(tracker.mutation_seen());
            }
        }
        assert!(!allowed(&gate, "read_file", json!({"path":"/tmp/migration.log"})));
        assert!(!allowed(&gate, "web_fetch", tail.clone()));
        assert!(!allowed(
            &gate,
            "read_file",
            json!({"command":tail["command"], "path":"other.log"})
        ));
        assert!(!allowed(
            &gate,
            "bash",
            json!({"command":"read_file /tmp/migration.log"})
        ));
        assert!(!allowed(
            &gate,
            "read_file",
            json!({"command":"read_file src/input.rs", "path":"other.log"})
        ));
        assert!(!allowed(
            &gate,
            "read_file",
            json!({"path":read["path"], "limit":100000})
        ));
        record(&mut gate, "read_file", read, Some(0));
        assert!(!allowed(&gate, "bash", tail));
        assert!(gate.has_failed_project_test());
    }

    #[test]
    fn only_deterministic_local_checks_receive_reuse_keys() {
        let cwd = Path::new("/workspace");
        let cargo = reusable_local_verification_key(
            "  cargo   test -p codefactory-agent-loop ",
            &ToolKind::Verification,
            cwd,
        )
        .expect("local cargo test is repeatable");
        assert_eq!(cargo, "/workspace\ncargo test -p codefactory-agent-loop");
        assert!(
            reusable_local_verification_key(
                "gh pr checks 123 --watch",
                &ToolKind::Verification,
                cwd,
            )
            .is_none(),
            "remote observations change without a workspace mutation",
        );
        assert!(
            reusable_local_verification_key(
                "curl --max-time 2 http://localhost:3000/health",
                &ToolKind::FunctionalProbe { bounded: true },
                cwd,
            )
            .is_none(),
            "runtime/functional probes must always execute",
        );
        assert_ne!(
            reusable_local_verification_key(
                "pnpm test",
                &ToolKind::Verification,
                Path::new("/workspace-a"),
            ),
            reusable_local_verification_key(
                "pnpm test",
                &ToolKind::Verification,
                Path::new("/workspace-b"),
            ),
        );
    }

    fn evidence(completed: bool, blockers: &[&str]) -> CompletionEvidence {
        let mut e = CompletionEvidence::default();
        e.completed = completed;
        e.blockers = blockers.iter().map(|s| s.to_string()).collect();
        e
    }

    #[test]
    fn finalization_completes_when_evidence_is_done() {
        assert_eq!(
            completion_finalization(
                &evidence(true, &[]),
                0,
                FinalizationPolicy::ReleaseWithWarning,
                3
            ),
            CompletionFinalization::Complete
        );
    }

    #[test]
    fn finalization_recovers_under_the_limit_then_diverges_by_policy() {
        // Under the recovery limit → Recover regardless of policy.
        assert!(matches!(
            completion_finalization(
                &evidence(false, &["x"]),
                0,
                FinalizationPolicy::BlockOnIncomplete,
                1
            ),
            CompletionFinalization::Recover(_)
        ));
        // At the limit: BlockOnIncomplete → Blocked, ReleaseWithWarning → warning.
        assert!(matches!(
            completion_finalization(
                &evidence(false, &["x"]),
                1,
                FinalizationPolicy::BlockOnIncomplete,
                1
            ),
            CompletionFinalization::Blocked(_)
        ));
        assert!(matches!(
            completion_finalization(
                &evidence(false, &["x"]),
                3,
                FinalizationPolicy::ReleaseWithWarning,
                3
            ),
            CompletionFinalization::ReleaseWithWarning(_)
        ));
    }

    #[test]
    fn ceiling_errors_only_when_blocking_on_incomplete() {
        assert!(matches!(
            iteration_ceiling_terminal_event(
                &evidence(false, &["x"]),
                FinalizationPolicy::BlockOnIncomplete
            ),
            StreamEvent::Error { .. }
        ));
        assert!(matches!(
            iteration_ceiling_terminal_event(
                &evidence(false, &["x"]),
                FinalizationPolicy::ReleaseWithWarning
            ),
            StreamEvent::Done { .. }
        ));
    }

    #[test]
    fn chat_checkpoint_is_an_automatic_continuation_not_a_terminal_done() {
        let decision = segment_checkpoint_decision(
            &evidence(false, &["verification still pending"]),
            FinalizationPolicy::ReleaseWithWarning,
            true,
            0,
        );
        assert_eq!(decision, SegmentCheckpointDecision::Continue);

        let summary_prompt =
            segment_checkpoint_summary_prompt(&evidence(false, &["verification still pending"]));
        assert!(summary_prompt.contains("自动继续"));
        assert!(summary_prompt.contains("不得宣称任务完成"));
    }

    #[test]
    fn chat_checkpoint_only_pauses_after_repeated_no_progress() {
        let decision = segment_checkpoint_decision(
            &evidence(false, &["same blocker"]),
            FinalizationPolicy::ReleaseWithWarning,
            false,
            MAX_STALLED_CHAT_SEGMENTS - 1,
        );
        let SegmentCheckpointDecision::Pause(notice) = decision else {
            panic!("repeated stalled chat segments must persist a resumable pause");
        };
        assert!(notice.contains("连续"));
        assert!(notice.contains("进度和失败证据已保存"));
        assert!(notice.contains("系统内部修复"));
        assert!(!notice.contains("回复「继续"));
    }

    #[test]
    fn ready_nudge_is_reserved_for_unattended_execution() {
        assert!(!completion_ready_applies(
            FinalizationPolicy::ReleaseWithWarning
        ));
        assert!(completion_ready_applies(
            FinalizationPolicy::BlockOnIncomplete
        ));
        // The eval sidecar is the most unattended surface there is; leaving it
        // out is what broke the headless finalization round after #260.
        assert!(completion_ready_applies(FinalizationPolicy::Benchmark));
    }

    /// R5: a segment checkpoint must not cut off a task that is still making
    /// material progress — the 2026-09-29 16:18/16:20 sessions were ruled
    /// failures twice within six minutes of starting, mid-work.
    #[test]
    fn checkpoint_keeps_a_progressing_task_alive() {
        for policy in [
            FinalizationPolicy::ReleaseWithWarning,
            FinalizationPolicy::BlockOnIncomplete,
        ] {
            assert_eq!(
                segment_checkpoint_decision(
                    &evidence(false, &["check X has not been rerun"]),
                    policy,
                    true,
                    0,
                ),
                SegmentCheckpointDecision::Continue,
                "{policy:?} must continue while the evidence ledger advances"
            );
        }
        // The safety cap is unchanged: no progress still stops.
        assert_eq!(
            segment_checkpoint_decision(
                &evidence(false, &["same blocker"]),
                FinalizationPolicy::BlockOnIncomplete,
                false,
                MAX_STALLED_CHAT_SEGMENTS,
            ),
            SegmentCheckpointDecision::Terminal
        );
        // The eval sidecar keeps its terminal semantics.
        assert_eq!(
            segment_checkpoint_decision(
                &evidence(false, &["same blocker"]),
                FinalizationPolicy::Benchmark,
                true,
                0,
            ),
            SegmentCheckpointDecision::Terminal
        );
    }

    /// R4: a delivered turn must report the PR and the specific unmet check,
    /// never the blanket "the goal was not achieved" wording.
    #[test]
    fn a_delivered_turn_reports_the_pr_and_the_specific_check() {
        let mut delivered = evidence(
            false,
            &["check `cargo:test -p codefactory` failed at #4"],
        );
        delivered.delivery_artifact = Some(DeliveryArtifact {
            kind: "pull_request".into(),
            reference: "PR #562".into(),
            sequence: 9,
        });
        delivered.blockers_structured = vec![CompletionBlocker {
            kind: "failed_verification".into(),
            message: "check `cargo:test -p codefactory` failed at #4 and has not been rerun at the same or broader scope since; rerun `cargo test -p codefactory` after the repair".into(),
            check: Some("`cargo:test -p codefactory` in .".into()),
            command: Some("cargo test -p codefactory".into()),
            failed_at_sequence: Some(4),
            missing_evidence: "a passing rerun at the same or broader scope".into(),
        }];

        let summary = unverified_release_warning(&delivered);
        assert!(summary.contains("PR #562"), "{summary}");
        assert!(summary.contains("codefactory"), "{summary}");
        assert!(!summary.contains("本轮任务未完成"), "{summary}");
        assert!(!summary.contains("未达成"), "{summary}");

        // Without a delivery artifact the honest failure notice is unchanged.
        let mut undelivered = evidence(false, &["check X still missing"]);
        undelivered.blockers_structured = delivered.blockers_structured.clone();
        let plain = unverified_release_warning(&undelivered);
        assert!(plain.contains("本轮任务未完成"), "{plain}");
    }

    #[test]
    fn strict_read_only_blocks_wrapped_and_flag_shell_mutations() {
        for cmd in [
            r#"bash -c "git status && rm docs/existing.md""#,
            r#"(git status && rm docs/existing.md)"#,
            r#"/bin/sh -c "echo hi > docs/plans/draft.md""#,
            r#"bash -e -c "rm docs/existing.md""#,
            r#"bash -c "git status" > docs/out.txt"#,
            r#"RM docs/existing.md"#,
            r#"sed --in-place 's/a/b/' docs/existing.md"#,
        ] {
            let kind = codefactory_agent_core::classify_command(cmd, 30_000);
            let denial = capability_denial(
                TurnCapability::StrictReadOnly,
                "bash",
                cmd,
                &kind,
                &serde_json::json!({ "command": cmd }),
            );
            assert!(
                denial.is_some(),
                "StrictReadOnly must deny indirect shell mutation: {cmd}"
            );
        }
    }
}

/// The inspection-budget rule (keystone slice 4.8c b5): once a surface's
/// read-only allowance is spent, further READ-ONLY calls are denied so the model
/// stops inspecting and starts acting. Pure — the loop supplies the tracker
/// state, since `ProgressTracker` lives inside `run_agent_loop`.
///
/// `kind` MUST come from `ToolBackend::classify` — with the default
/// bash-only rule a `run_shell`-style tool classifies `ReadOnly` every time and
/// this would deny every call.
pub fn inspection_budget_denial(
    read_only_exhausted: bool,
    mutation_seen: bool,
    kind: &ToolKind,
) -> Option<BudgetDenial> {
    if !read_only_exhausted || !matches!(kind, ToolKind::ReadOnly) {
        return None;
    }
    Some(BudgetDenial {
        rule: "inspection_budget".to_owned(),
        reason: if mutation_seen {
            "post-change inspection is exhausted; stay within the original scope and address only outstanding requirements using existing evidence"
                .to_owned()
        } else {
            "initial inspection is exhausted; stop repeated reads and advance only the requested task within the original scope"
                .to_owned()
        },
    })
}
