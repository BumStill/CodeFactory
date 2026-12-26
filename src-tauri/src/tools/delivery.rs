// SPDX-License-Identifier: Apache-2.0
//! `deliver_changes` agent tool — the single call that carries code work
//! through git delivery (commit → push → PR → CI → merge → release) up to the
//! user-configured [`DeliveryCeiling`]. This is the capability whose absence
//! made the agent stall at a green build, re-listing the missing PR instead of
//! opening one. The model invokes this instead of hand-running git in bash.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::future::Future;

#[cfg(test)]
use super::ToolExecutionStatus;
use super::{ExecCtx, ToolOutput};
use crate::agent::delivery::{
    self, DeliverOpts, DeliveryIdentitySnapshot, DeliveryMode, DeliveryMutationBegin,
    DeliveryMutationCommittedReceipt, DeliveryMutationIntentToken, DeliveryMutationPermit,
    DeliveryMutationPermitVerifier, DeliveryRemote, LocalCommitIntentEvidence, MergeObservation,
    OpenPrObservation, ReleaseOnlyTiming, ReleaseUrgency,
};
use crate::agent::delivery_run::{
    self, ActiveDeliveryLease, CoreInputRequest, DeliveryIdentityRevision, DeliveryLeaseMode,
    DeliveryObservation, NewDeliveryRun, ProcessIdentity,
};
use crate::agent::objective::ObjectiveStore;
#[cfg(not(test))]
use crate::agent::objective::{CreateObjective, ObjectiveKind, RecoveryDomain};
use crate::config::settings::DeliveryCeiling;
use crate::errors::Result;
use crate::openrouter::types::{FunctionDefinition, ToolDefinition};
use crate::util::no_window::NoWindow;
use sqlx::Row;

const RECOVERY_SUPERVISOR_POLL_MS: u64 = 15_000;
const DELIVERY_LEASE_HEARTBEAT_MS: u64 = 20_000;
const DELIVERY_LEASE_TTL_MS: i64 = 90_000;

#[test]
fn production_schema_exposes_routine_cadence() {
    let schema = definition().function.parameters;
    assert_eq!(schema["properties"]["release_urgency"]["enum"], json!(["default", "immediate", "hold"]));
    let args = json!({"release_urgency":"default", "release_impact":"user_urgent", "release_impact_evidence":"synthetic"});
    assert!(release_urgency_from_args(&args).unwrap().is_none());
}

pub fn definition() -> ToolDefinition {
    ToolDefinition {
        r#type: "function".into(),
        function: FunctionDefinition {
            name: "deliver_changes".into(),
            description: "Deliver the current code changes through git: stage only the real \
                changed source files (never local noise), commit, push, open (or reuse) a pull \
                request, and — depending on the user's configured delivery ceiling — wait for CI, \
                merge, and release. Use this only when remote delivery is requested. For local-only \
                work, use bash git add / git commit in this session's workspace under normal write \
                permission; do not push or open a PR. ceiling: off returns that local guidance \
                without remote authorization or side effects. After tests pass for remote delivery, \
                call this instead of manually pushing; do NOT stop at a green build to describe a missing \
                PR. It generates or repairs the PR README decision block. Idempotent: when a \
                recoverable result supplies next_action, perform that action and call this again \
                to resume the SAME PR; the agent loop bounds retries. Returns the steps taken, the \
                PR URL, and a state (delivered / blocked / noop)."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "title": { "type": "string", "description": "Optional PR/commit title. Defaults to a message derived from the branch + changed files." },
                    "body":  { "type": "string", "description": "Optional PR body." },
                    "release_urgency": {
                        "type": "string",
                        "enum": ["default", "immediate", "hold"],
                        "description": "Optional release-cadence signal. Preserve confirmed decisions. Use `default` for explicit routine scheduling; omit when undecided. Never fill in urgency from a title or an unconfirmed assumption. Use `immediate` only when confirmed facts meet the rubric (main path broken, data loss, security bypass, a released version exposing the defect, the user said urgent, or a large self-contained capability just landed). `hold` is NOT yours to set — it stops the entire batch including other people's merges and only the user can clear it. Pass it only when the user explicitly asked to withhold the release, and quote their instruction in `hold_requested_by_user`; an unmandated `hold` is ignored and delivery proceeds normally."
                    },
                    "release_impact": {
                        "type": "string",
                        "enum": ["primary_path_unusable", "data_integrity", "security_boundary", "exposed_in_release", "user_urgent", "complete_large_capability"],
                        "description": "Internal input: classify confirmed impact against docs/principles/release-cadence.md. Use primary_path_unusable for startup failure/crashes too. Use exposed_in_release only with confirmed shipped exposure; complete_large_capability only for a completed, independently shippable large capability. Omit when uncertain; do not ask the user to choose or surface the decision in conversation."
                    },
                    "release_impact_evidence": {
                        "type": "string",
                        "description": "Brief non-empty factual evidence supporting release_impact, not a claim inferred from the title. Omit both when uncertain."
                    },
                    "ceiling": {
                        "type": "string",
                        "enum": ["off", "pr_only", "through_ci_green", "through_merge", "through_release"],
                        "description": "Optional per-call ceiling. Clamped to at most the user's configured ceiling — a call can lower, never raise it. This tool never blocks on CI: when the PR's checks are still running it returns `waiting` right away. Then watch the PR with `background_task_start` (`gh pr checks <n> --watch`, or a poll loop with an interval of at least 180s to protect the GitHub API budget) and call deliver_changes again from the same branch when you are woken. Never run a tight `gh` polling loop."
                    },
                    "hold_requested_by_user": {
                        "type": "string",
                        "description": "Required to make `hold` take effect: quote the user's own instruction to withhold this release. Without it a `hold` is dropped, because gating a batch is the user's decision, not the agent's."
                    },
                    "expect_branch": {
                        "type": "string",
                        "description": "Optional guard: the branch you believe you are delivering. This tool has no branch argument — it delivers whatever branch the working directory is on. When resuming a specific PR, pass its head branch here; if the working directory is somewhere else the call stops before touching anything instead of opening a second PR for unrelated work."
                    },
                    "allow_large_change": {
                        "type": "boolean",
                        "description": "M258: explicit acknowledgement that this delivery is a genuinely large source change (e.g. a wide refactor) rather than a runaway build tree. Past 1000 files or 200000 changed lines the tool refuses by default; set true to proceed. It can never admit build output — build artifacts are always refused."
                    },
                    "release_only": {
                        "type": "boolean",
                        "description": "Release the exact current default-branch head without staging, pushing, or opening a PR. Use only for an explicit release task with no changes of its own."
                    },
                    "release_force": {
                        "type": "boolean",
                        "description": "Request a release-only release even though the batch since the last tag has no feat/fix. Still refused while a Release-Urgency: hold trailer is present, and requires release_force_approved=true from the same authorization."
                    },
                    "release_force_approved": {
                        "type": "boolean",
                        "description": "Set true only when the user explicitly approved releasing a batch with no feat/fix in THIS authorization. Release-Urgency: hold can never be bypassed."
                    },
                    "autonomous_completion": {
                        "type": "boolean",
                        "description": "Defaults true once deliver_changes is authorized, so technical waits survive restart and apply the recommended recovery without asking the user to continue. Set false only when the user explicitly limited unattended continuation; it never expands authority or bypasses release/test/signing gates."
                    }
                }
            }),
        },
    }
}

pub(crate) async fn objective_delivery_cwd(ctx: &ExecCtx) -> Result<std::path::PathBuf> {
    let Some(db) = &ctx.db else { return Ok(ctx.cwd.clone()); };
    let (objective_id, _) = durable_objective_identity(db, ctx).await?;
    crate::agent::execution_workspace::ensure_schema(db).await
        .map_err(|error| crate::errors::AppError::Other(error.to_string()))?;
    let path: Option<String> = sqlx::query_scalar(
        "SELECT worktree_path FROM execution_workspaces WHERE objective_id=?",
    ).bind(&objective_id).fetch_optional(db).await?;
    let Some(path) = path else {
        // Task-run workspaces have their own admission/identity checks. Never
        // guess another Objective's workspace from session recency or a branch.
        if ctx.task_id.is_some() { return Ok(ctx.cwd.clone()); }
        return Err(crate::errors::AppError::ToolArgument(format!(
            "当前 objective {objective_id} 尚未登记交付工作区；未执行 Git/PR 操作。系统自动重试/自愈：通过当前任务的执行入口重新分配工作区，在该工作区保留并验证改动后重试 deliver_changes；不要提交到上一单已合并分支，也不要询问用户选择技术身份。")));
    };
    let path = std::path::PathBuf::from(path);
    let workspace = crate::agent::execution_workspace::verify_objective_workspace(db, &objective_id, &path)
        .await.map_err(|error| crate::errors::AppError::ToolArgument(format!(
            "当前 objective {objective_id} 的登记工作区 {} 无法验证：{error}。未执行 Git/PR 操作；系统自动重试/自愈：只读核对该目录的 git status 与 git branch --show-current，修复登记身份后在本任务工作区重试 deliver_changes，不得提交到上一单分支。", path.display())))?;
    if let Some(session) = ctx.session_id.as_deref() {
        if workspace.session_id.as_deref() != Some(session) {
            return Err(crate::errors::AppError::ToolArgument(
                "当前 objective 的工作区不属于本会话；未执行交付。系统自动重试/自愈：重新载入当前 root turn 的 objective/workspace 映射后重试，不得接管其他会话工作区。".into()));
        }
    }
    Ok(workspace.worktree_path)
}

#[cfg(test)]
pub(crate) fn m232_deliver_fixture(cwd: &std::path::Path) -> Value {
    super::delivery_thin::m232_deliver_fixture(cwd)
}

pub async fn execute(args: Value, ctx: &ExecCtx) -> Result<ToolOutput> {
    match execute_inner(args, ctx).await {
        Err(crate::errors::AppError::ToolArgument(message)) => Ok(ToolOutput::err(message)),
        result => result,
    }
}

pub(crate) async fn wait_for_github_quota(_ctx: &ExecCtx, _now: i64, resume_at: i64) -> Result<ToolOutput> {
    let notice = "GitHub 剩余额度不足，交付暂缓。请在额度重置后继续交付。";
    Ok(ToolOutput::waiting(notice).with_metadata(json!({"resume_at": resume_at})))
}

// Model output is a proposal. Only the caller's session lookup may supply policy.
pub(super) fn model_release_args(mut args: Value, session: Option<&str>) -> Value {
    let Some(obj) = args.as_object_mut() else { return args; };
    let requested = obj.get("release_urgency").and_then(Value::as_str);
    if obj.get("release_urgency").is_some_and(|v| !v.is_null())
        && !matches!(requested, Some("default" | "immediate" | "hold")) {
        return args; // Keep invalid arguments visible to the existing parser.
    }
    if let Some(policy @ ("immediate" | "hold")) = session {
        obj.insert("release_urgency".into(), json!(policy));
        if policy == "hold" && !user_mandated_hold(&args) {
            args["hold_requested_by_user"] = json!("release_urgency: hold (session setting)");
        }
        return args;
    }
    let evidence = obj.get("release_impact_evidence").and_then(Value::as_str).unwrap_or("").trim();
    if !evidence.chars().any(char::is_alphanumeric)
        || matches!(evidence.to_ascii_lowercase().as_str(), "n/a" | "na" | "none" | "null" | "unknown" | "tbd" | "todo" | "placeholder" | "无" | "暂无" | "不适用" | "未知" | "待确认")
        || obj.get("release_impact").and_then(Value::as_str) == Some(evidence) {
        obj.remove("release_impact_evidence");
    }
    // Route even explicit model acceleration through the existing impact rubric.
    if obj.get("release_urgency").and_then(Value::as_str) == Some("immediate") {
        obj.remove("release_urgency");
    }
    args
}

async fn execute_inner(args: Value, ctx: &ExecCtx) -> Result<ToolOutput> {
    if let Some(value) = args.get("ceiling").filter(|value| !value.is_null()) {
        if value.as_str().and_then(parse_ceiling).is_none() {
            return Ok(ToolOutput::err("无效 ceiling：请使用 off/pr_only/through_ci_green/through_merge/through_release（或 merged）。"));
        }
    }
    for field in ["title", "body", "expect_branch"] {
        if args.get(field).is_some_and(|value| !value.is_null() && !value.is_string()) {
            return Ok(ToolOutput::err(format!("参数 {field} 必须是字符串，请修正后重试。")));
        }
    }
    // M227: explicit off is a local-only request, not remote delivery. Return
    // guidance before settings, authorization, durable runs or repository IO.
    if args["ceiling"] == "off" {
        return Ok(ToolOutput::ok("只需本地提交时，请直接用 bash 在本会话工作区执行 git add <明确的改动文件> 和 git commit；这属于正常本地写操作，不需要远端交付授权。不要推送或创建 PR。deliver_changes 仅用于推送、PR、合并或发版；本次未执行任何 Git 或远端操作。"));
    }
    let Some(settings) = ctx.settings.clone() else {
        return Ok(ToolOutput::err("交付不可用:当前上下文没有可用的设置快照。"));
    };

    let title = args.get("title").and_then(Value::as_str).map(String::from);
    let body = args.get("body").and_then(Value::as_str).map(String::from);
    let requested_ceiling = args
        .get("ceiling")
        .and_then(Value::as_str)
        .and_then(parse_ceiling);

    // M116-R2: the ceiling this session's own dispatch/steer message declared is
    // the authorization the first delivery must default to — not the global
    // setting, which is a standing default and may be lower (production
    // 2026-10-18: dispatch said `ceiling: merged`, the run was recorded pr_only).
    // M116-R3: a request above that authorization is refused here, before any
    // side effect, instead of being silently clamped or reported as an identity
    // collision of the caller's own delivery.
    let session_ceiling =
        load_session_delivery_ceiling(ctx).await;
    if let Some(refusal) = ceiling_request_refusal(
        settings.delivery_ceiling,
        session_ceiling,
        requested_ceiling,
    ) {
        return Ok(ToolOutput::err(refusal));
    }
    let settings = {
        let mut settings = settings;
        settings.delivery_ceiling =
            resolve_authorized_ceiling(settings.delivery_ceiling, session_ceiling);
        settings
    };

    let session_policy = match (&ctx.db, ctx.session_id.as_deref()) {
        (Some(db), Some(id)) => sqlx::query_scalar::<_, String>("SELECT release_urgency FROM sessions WHERE id=?")
            .bind(id).fetch_optional(db).await?,
        _ => None,
    };
    let args = model_release_args(args, session_policy.as_deref());
    let release_urgency = match release_urgency_from_args(&args) {
        Ok(value) => value,
        Err(message) => return Ok(ToolOutput::err(message)),
    };
    if settings.delivery_ceiling.rank() > 0 {
        let now = chrono::Utc::now().timestamp();
        if let Some(resume_at) = crate::util::github_cli::delivery_resume_at(now) {
            return wait_for_github_quota(ctx, now, resume_at).await;
        }
    }

    let mut opts = DeliverOpts {
        title,
        body,
        release_urgency,
        requested_ceiling,
        extra_excludes: settings.delivery_exclude_globs.clone(),
        allow_large_change: args
            .get("allow_large_change")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        expect_branch: args
            .get("expect_branch")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(String::from),
        expected_identity: None,
        mutation_permit: None,
        release_force: args
            .get("release_force")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        release_force_approved: args
            .get("release_force_approved")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        delivery_mode: if args
            .get("release_only")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            DeliveryMode::ReleaseOnly
        } else {
            DeliveryMode::Changes
        },
        release_only_timing: ReleaseOnlyTiming::default(),
        stop_gate: None,
    };

    // `CF-REL-R1`: a release-only call makes no local change, so it does not
    // enter the durable "deliver my own changes" machine at all — no durable
    // run, no lease, no branch, no PR. It also refuses a request that would
    // smuggle mutation options into a release.
    if opts.delivery_mode == DeliveryMode::ReleaseOnly {
        if opts.title.is_some() || opts.body.is_some() {
            return Ok(ToolOutput::err(
                "release_only=true 不接受 title/body：本次没有要交付的改动，title/body 属于 commit/PR 内容。",
            ));
        }
        let remote = delivery::try_resolve_delivery_remote(&ctx.cwd, &settings)?;
        let outcome = delivery::deliver_release_only(
            &ctx.cwd,
            &opts,
            remote.as_ref(),
            None,
        )
        .await;
        return Ok(tool_output_for_outcome(&outcome));
    }

    // M232: after argument/authorization checks and release-only handling,
    // route both delivery engines to this turn's registered Objective workspace.
    let routed = ExecCtx {
        cwd: objective_delivery_cwd(ctx).await?,
        #[cfg(not(test))]
        app: ctx.app.clone(),
        db: ctx.db.clone(), session_id: ctx.session_id.clone(),
        root_turn_id: ctx.root_turn_id.clone(), task_id: ctx.task_id.clone(),
        outer_receipt_id: ctx.outer_receipt_id.clone(), mutation_permit: ctx.mutation_permit.clone(),
        knowledge_library_ids: ctx.knowledge_library_ids.clone(), settings: ctx.settings.clone(),
    };
    let ctx = &routed;

    if let (Some(db), Some(session_id)) = (&ctx.db, &ctx.session_id) {
        if crate::agent::thin::is_thin(db, session_id).await {
            let requested = args.get("ceiling").and_then(Value::as_str).and_then(DeliveryCeiling::from_label);
            let ceiling = super::delivery_m285_policy::effective_delivery_ceiling(settings.delivery_ceiling, requested);
            return super::delivery_thin::execute(&args, ctx, ceiling, &settings.delivery_exclude_globs).await;
        }
    }

    let mut durable_args = args.clone();
    if let Some(body) = opts.body.as_deref() {
        let (audited, _) = release_decision_body(body, &args, opts.release_urgency);
        let normalized = delivery::normalize_pr_body_trailers(&audited, opts.release_urgency).body;
        durable_args["body"] = json!(normalized);
        opts.body = Some(normalized);
    } else {
        // Do not overwrite an existing PR body or saved intent on resume.
        release_decision_body("", &args, opts.release_urgency);
    }
    let mut durable = match prepare_durable_run(
        &durable_args,
        ctx,
        settings.delivery_ceiling,
        requested_ceiling,
    )
    .await
    {
        Ok(durable) => durable,
        Err(error) if error.to_string().contains("系统身份冲突") => {
            return Ok(ToolOutput::waiting(
                "交付目标身份不唯一；系统将只读核对 objective/worktree 映射，未执行任何交付副作用。",
            )
            .with_metadata(json!({
                "status": "recovering",
                "delivery_state": "waiting",
                "stage": "identity",
                "code": "delivery_identity_incident",
                "recoverable": true,
                "recovery_class": "agent_action_required",
                "decision_type": "system_owned",
                "requires_user_continue": false,
                "retry_after_ms": 1_000,
                "next_action": "只读核对当前 objective 所属 worktree/branch，再用 expect_branch 续接；不得询问用户选择技术身份。",
                "requested_ceiling": requested_ceiling.map(ceiling_label).unwrap_or_else(|| ceiling_label(settings.delivery_ceiling)),
                "reached_state": "local"
            })));
        }
        Err(error) if error.to_string().contains("active invocation") => {
            return Ok(active_delivery_lease_output(
                &error.to_string(),
                settings.delivery_ceiling,
                requested_ceiling,
                chrono::Utc::now().timestamp_millis(),
            ));
        }
        Err(error) => return Err(error),
    };
    let ceiling_note = if let (Some(db), Some(run)) = (ctx.db.as_ref(), durable.as_ref()) {
        let (effective, note) = resume_ceiling(db, &run.id, settings.delivery_ceiling, requested_ceiling).await?;
        opts.requested_ceiling = Some(effective);
        note
    } else { None };
    if opts.expect_branch.is_none() {
        opts.expect_branch = durable.as_ref().map(|run| run.head_branch.clone());
    }
    opts.expected_identity = durable.as_ref().map(PreparedDurableRun::identity_snapshot);
    opts.mutation_permit = durable
        .as_ref()
        .and_then(|run| ctx.db.as_ref().map(|db| run.mutation_permit(db)));
    // CF-STOP-R1：把这次交付绑到**这个会话**的停止栅栏上。栅栏在每个"还没发生"
    // 的动作前读一次，所以用户在交付等 CI 时按下的停止，会在下一个动作前生效
    // （这正是 M47：停止十几分钟后 PR 仍被合并的那条路径）。
    if let (Some(db), Some(session_id)) = (ctx.db.as_ref(), ctx.session_id.as_deref()) {
        opts.stop_gate = Some(crate::agent::stop_fence::SessionStopGate::new(
            db.clone(),
            session_id,
        ));
    }

    let mut lease_guard = durable.as_ref().and_then(|run| ctx.db.as_ref().map(|db| DeliveryLeaseGuard {
        db: db.clone(), id: run.id.clone(), process: run.process.clone(), epoch: run.claim_epoch, released: false,
    }));
    let result = async {
        let remote = delivery::try_resolve_delivery_remote(&ctx.cwd, &settings)?;
        if let (Some(db), Some(run)) = (ctx.db.as_ref(), durable.as_ref()) {
            // A foreground re-admission advances the epoch just like a startup
            // takeover. It must reconcile before the first mutation too.
            await_delivery_with_lease_heartbeat(db, run,
                reconcile_foreground_claim(db, run, remote.as_ref())).await??;
        }

        let delivery_future = delivery::deliver(
            &ctx.cwd,
            settings.delivery_ceiling,
            settings.delivery_merge_method,
            settings.delivery_ci_timeout_secs,
            &opts,
            remote.as_ref(),
            None,
        );
        let outcome = if let (Some(db), Some(durable)) = (ctx.db.as_ref(), durable.as_ref()) {
            await_delivery_with_lease_heartbeat(db, durable, delivery_future).await?
        } else {
            delivery_future.await
        };

        if let (Some(db), Some(session_id)) = (ctx.db.as_ref(), ctx.session_id.as_deref()) {
            persist_delivery_ref(db, session_id, &outcome).await?;
        }
        if let (Some(db), Some(durable)) = (ctx.db.as_ref(), durable.as_mut()) {
            persist_durable_outcome(db, durable, &outcome).await?;
            opts.expected_identity = Some(durable.identity_snapshot());
        }

        // Waiting is a durable handoff, not a retry within this invocation.
        Ok(tool_output_for_outcome(&outcome))
    }.await;
    if let Some(guard) = lease_guard.as_mut() {
        guard.release("invocation_return").await?;
    }
    result.map(|mut output| {
        if let Some(note) = ceiling_note {
            output.content = format!("{note}\n{}", output.content);
        }
        output
    })
}

struct DeliveryLeaseGuard {
    db: sqlx::SqlitePool,
    id: String,
    process: ProcessIdentity,
    epoch: i64,
    released: bool,
}

impl DeliveryLeaseGuard {
    async fn release(&mut self, reason: &str) -> Result<()> {
        delivery_run::release_delivery_lease(&self.db, &self.id, &self.process, self.epoch,
            chrono::Utc::now().timestamp_millis(), reason).await?;
        self.released = true;
        Ok(())
    }
}

impl Drop for DeliveryLeaseGuard {
    fn drop(&mut self) {
        if self.released { return; }
        let db = self.db.clone();
        let id = self.id.clone();
        let process = self.process.clone();
        let epoch = self.epoch;
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if let Err(error) = delivery_run::release_delivery_lease(&db, &id, &process, epoch,
                    chrono::Utc::now().timestamp_millis(), "invocation_dropped").await {
                    tracing::error!(run_id=%id, %error, "delivery lease cleanup failed; TTL recovery remains active");
                }
            });
        }
    }
}

/// A foreground `deliver_changes` may attach to a live, mutation-capable lease.
/// Attaching forever burns the objective recovery budget on a lock that never
/// clears, so the ledger remembers the holder snapshot of the last attachment
/// per run: the same holder with no claim-epoch and no progress advance for
/// [`MAX_LEASE_ATTACHMENTS_WITHOUT_PROGRESS`] consecutive attachments turns the
/// wait into an explicit, non-recoverable failure.
const MAX_LEASE_ATTACHMENTS_WITHOUT_PROGRESS: u32 = 3;

#[derive(Default)]
struct LeaseAttachmentLedger {
    attachments: std::collections::HashMap<String, LeaseAttachment>,
}

struct LeaseAttachment {
    owner: String,
    claim_epoch: i64,
    progress_revision: i64,
    count: u32,
}

impl LeaseAttachmentLedger {
    /// Records one attachment against `holder` and returns how many consecutive
    /// attachments this holder has taken without any observable advance.
    fn observe(&mut self, holder: &ActiveDeliveryLease) -> u32 {
        use std::collections::hash_map::Entry;
        match self.attachments.entry(holder.run_id.clone()) {
            Entry::Occupied(mut occupied) => {
                let entry = occupied.get_mut();
                let holder_advanced = entry.owner != holder.owner
                    || entry.claim_epoch != holder.claim_epoch
                    || entry.progress_revision != holder.progress_revision;
                if holder_advanced {
                    entry.owner = holder.owner.clone();
                    entry.claim_epoch = holder.claim_epoch;
                    entry.progress_revision = holder.progress_revision;
                    entry.count = 1;
                } else {
                    entry.count = entry.count.saturating_add(1);
                }
                entry.count
            }
            Entry::Vacant(vacant) => {
                vacant.insert(LeaseAttachment {
                    owner: holder.owner.clone(),
                    claim_epoch: holder.claim_epoch,
                    progress_revision: holder.progress_revision,
                    count: 1,
                });
                1
            }
        }
    }
}

fn lease_attachment_ledger() -> &'static std::sync::Mutex<LeaseAttachmentLedger> {
    static LEDGER: std::sync::OnceLock<std::sync::Mutex<LeaseAttachmentLedger>> =
        std::sync::OnceLock::new();
    LEDGER.get_or_init(|| std::sync::Mutex::new(LeaseAttachmentLedger::default()))
}

fn observe_lease_attachment(holder: &ActiveDeliveryLease) -> u32 {
    let mut ledger = lease_attachment_ledger()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    ledger.observe(holder)
}

#[cfg(test)]
fn reset_lease_attachment_ledger() {
    let mut ledger = lease_attachment_ledger()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    ledger.attachments.clear();
}

/// Turn a competing-invocation refusal into a tool result.
///
/// The wait names the actual holder, its lease mode (observe vs mutation) and
/// the real `lease_expires_at`, and reports time-to-expiry as `retry_after_ms`
/// instead of a hardcoded second — the old shape made the agent re-attach every
/// second until the objective recovery budget hit
/// `technical_recovery_exhausted`. A holder that makes no progress across
/// [`MAX_LEASE_ATTACHMENTS_WITHOUT_PROGRESS`] attachments fails closed with
/// `delivery_lease_holder_stalled` and `recoverable: false`.
fn active_delivery_lease_output(
    error_message: &str,
    configured_ceiling: DeliveryCeiling,
    requested_ceiling: Option<DeliveryCeiling>,
    now_ms: i64,
) -> ToolOutput {
    let ceiling = requested_ceiling
        .map(ceiling_label)
        .unwrap_or_else(|| ceiling_label(configured_ceiling));
    let Some(holder) = ActiveDeliveryLease::from_error_message(error_message) else {
        return ToolOutput::waiting(
            "同一 objective 已有一条交付执行持有 worktree lease；当前调用已附着等待，未并发执行 stage/commit/push。",
        )
        .with_metadata(json!({
            "status": "recovering",
            "delivery_state": "waiting",
            "stage": "lease",
            "code": "delivery_operation_already_running",
            "recoverable": true,
            "recovery_class": "agent_action_required",
            "decision_type": "system_owned",
            "requires_user_continue": false,
            "retry_after_ms": 1_000,
            "next_action": "attach_existing_delivery_run",
            "requested_ceiling": ceiling,
            "reached_state": "local"
        }));
    };

    // A known PR parked on remote checks is an observation attachment, not
    // evidence that the mutation holder is stalled. Never steal its lease.
    if holder.canonical_pr_number.is_some()
        && matches!(holder.status.as_deref(), Some("waiting" | "running"))
        && matches!(holder.stage.as_deref(), Some("ci" | "ci_observation" | "merge" | "merge_queue"))
    {
        return ToolOutput::waiting(format!(
            "已附着当前交付 PR #{}；阶段 {}，状态 {}。系统继续观察，无需编排方解锁。",
            holder.canonical_pr_number.unwrap(), holder.stage.as_deref().unwrap_or("ci"),
            holder.wait_class.as_deref().unwrap_or("waiting"),
        )).with_metadata(json!({
            "status": "recovering", "delivery_state": "waiting", "recoverable": true,
            "recovery_class": "wait_retryable", "decision_type": "system_owned",
            "requires_user_continue": false, "stage": holder.stage,
            "pr_number": holder.canonical_pr_number, "pr_url": holder.canonical_pr_url,
            "ci_status": holder.wait_class, "requested_ceiling": ceiling,
            "reached_state": "pr_open", "retry_after_ms": 30000,
            "next_action": if matches!(holder.stage.as_deref(), Some("merge" | "merge_queue")) { "observe_merge_queue" } else { "observe_ci" },
            "lease_run_id": holder.run_id,
        }));
    }
    let attachments = observe_lease_attachment(&holder);
    let remaining_ms = holder
        .lease_expires_at
        .map(|expires_at| expires_at.saturating_sub(now_ms).max(0) as u64)
        .unwrap_or(0)
        .clamp(1_000, 120_000);

    if attachments >= MAX_LEASE_ATTACHMENTS_WITHOUT_PROGRESS {
        return ToolOutput::err(format!(
            "交付锁未推进:run {} 的 worktree lease 由 {} 持有(模式 {}),连续 {} 次附着期间 claim_epoch={} 与 progress_revision={} 都没有前进;本次调用以明确失败结束,不再消耗 objective 恢复预算。",
            holder.run_id,
            holder.owner,
            holder.mode.as_str(),
            attachments,
            holder.claim_epoch,
            holder.progress_revision,
        ))
        .with_metadata(lease_metadata(&holder, attachments, None, ceiling, false));
    }

    ToolOutput::waiting(format!(
        "同一 objective 已有一条交付执行持有 worktree lease(持有者 {},模式 {},到期 {},剩余约 {} ms);当前调用已附着等待,未并发执行 stage/commit/push。",
        holder.owner,
        holder.mode.as_str(),
        holder
            .lease_expires_at
            .map(|value| value.to_string())
            .unwrap_or_else(|| "unknown".into()),
        remaining_ms,
    ))
    .with_metadata(lease_metadata(
        &holder,
        attachments,
        Some(remaining_ms),
        ceiling,
        true,
    ))
}

fn lease_metadata(
    holder: &ActiveDeliveryLease,
    attachments: u32,
    retry_after_ms: Option<u64>,
    ceiling: &'static str,
    recoverable: bool,
) -> Value {
    json!({
        "status": if recoverable { "recovering" } else { "blocked" },
        "delivery_state": if recoverable { "waiting" } else { "blocked" },
        "stage": "lease",
        "code": if recoverable { "delivery_operation_already_running" } else { "delivery_lease_holder_stalled" },
        "recoverable": recoverable,
        "recovery_class": if recoverable { "agent_action_required" } else { "terminal" },
        "decision_type": "system_owned",
        "requires_user_continue": false,
        "retry_after_ms": retry_after_ms,
        "next_action": if recoverable { "attach_existing_delivery_run" } else { "release_or_advance_holding_delivery_run" },
        "requested_ceiling": ceiling,
        "reached_state": "local",
        "lease_run_id": holder.run_id,
        "lease_owner": holder.owner,
        "lease_mode": holder.mode.as_str(),
        "claim_epoch": holder.claim_epoch,
        "reconciled_claim_epoch": holder.reconciled_claim_epoch,
        "progress_revision": holder.progress_revision,
        "lease_expires_at": holder.lease_expires_at,
        "attachment_count": attachments,
    })
}

struct PreparedDurableRun {
    id: String,
    process: ProcessIdentity,
    claim_epoch: i64,
    objective_id: String,
    workspace_path: std::path::PathBuf,
    worktree_identity: String,
    repo_identity: String,
    change_set_digest: String,
    expected_head_sha: String,
    head_branch: String,
}

impl PreparedDurableRun {
    fn identity_snapshot(&self) -> DeliveryIdentitySnapshot {
        DeliveryIdentitySnapshot {
            repo_identity: self.repo_identity.clone(),
            worktree_identity: self.worktree_identity.clone(),
            head_sha: self.expected_head_sha.clone(),
            change_set_digest: self.change_set_digest.clone(),
        }
    }

    fn mutation_permit(&self, db: &sqlx::SqlitePool) -> DeliveryMutationPermit {
        DeliveryMutationPermit::new(std::sync::Arc::new(DurableDeliveryMutationPermit {
            db: db.clone(),
            run_id: self.id.clone(),
            process: self.process.clone(),
            claim_epoch: self.claim_epoch,
            pause_after_begin: None,
            pause_after_commit: None,
            pause_before_materialize: None,
        }))
    }

    #[cfg(not(test))]
    fn mutation_permit_stopping_after_begin(
        &self,
        db: &sqlx::SqlitePool,
        rung: &str,
        marker: std::path::PathBuf,
    ) -> DeliveryMutationPermit {
        DeliveryMutationPermit::new(std::sync::Arc::new(DurableDeliveryMutationPermit {
            db: db.clone(),
            run_id: self.id.clone(),
            process: self.process.clone(),
            claim_epoch: self.claim_epoch,
            pause_after_begin: Some((rung.into(), marker)),
            pause_after_commit: None,
            pause_before_materialize: None,
        }))
    }

    #[cfg(not(test))]
    fn mutation_permit_stopping_before_materialize(
        &self,
        db: &sqlx::SqlitePool,
        rung: &str,
        marker: std::path::PathBuf,
    ) -> DeliveryMutationPermit {
        DeliveryMutationPermit::new(std::sync::Arc::new(DurableDeliveryMutationPermit {
            db: db.clone(),
            run_id: self.id.clone(),
            process: self.process.clone(),
            claim_epoch: self.claim_epoch,
            pause_after_begin: None,
            pause_after_commit: None,
            pause_before_materialize: Some((rung.into(), marker)),
        }))
    }

    fn mutation_permit_stopping_after_commit(
        &self,
        db: &sqlx::SqlitePool,
        rung: &str,
        marker: std::path::PathBuf,
    ) -> DeliveryMutationPermit {
        DeliveryMutationPermit::new(std::sync::Arc::new(DurableDeliveryMutationPermit {
            db: db.clone(),
            run_id: self.id.clone(),
            process: self.process.clone(),
            claim_epoch: self.claim_epoch,
            pause_after_begin: None,
            pause_after_commit: Some((rung.into(), marker)),
            pause_before_materialize: None,
        }))
    }
}

struct DurableDeliveryMutationPermit {
    db: sqlx::SqlitePool,
    run_id: String,
    process: ProcessIdentity,
    claim_epoch: i64,
    pause_after_begin: Option<(String, std::path::PathBuf)>,
    pause_after_commit: Option<(String, std::path::PathBuf)>,
    pause_before_materialize: Option<(String, std::path::PathBuf)>,
}

#[async_trait::async_trait]
impl DeliveryMutationPermitVerifier for DurableDeliveryMutationPermit {
    async fn verify(&self, rung: &str) -> std::result::Result<(), String> {
        match delivery_run::verify_delivery_mutation_permit(
            &self.db,
            &self.run_id,
            &self.process,
            self.claim_epoch,
            chrono::Utc::now().timestamp_millis(),
        )
        .await
        {
            Ok(true) => Ok(()),
            Ok(false) => Err(format!(
                "run {} owner {} epoch {} is no longer authorized for {rung}",
                self.run_id, self.process.instance_id, self.claim_epoch
            )),
            Err(error) => Err(format!(
                "run {} epoch {} permit could not be verified before {rung}: {error}",
                self.run_id, self.claim_epoch
            )),
        }
    }

    async fn begin_external_mutation(
        &self,
        rung: &str,
        operation_key: &str,
        evidence: &str,
    ) -> std::result::Result<DeliveryMutationBegin, String> {
        let intent_id = uuid::Uuid::new_v4().to_string();
        let evidence = normalize_mutation_evidence(evidence);
        match delivery_run::begin_delivery_mutation_intent(
            &self.db,
            &intent_id,
            &self.run_id,
            &self.process,
            self.claim_epoch,
            rung,
            operation_key,
            Some(&evidence),
            chrono::Utc::now().timestamp_millis(),
        )
        .await
        {
            Ok(true) => {
                let token = DeliveryMutationIntentToken {
                    id: intent_id,
                    rung: rung.to_string(),
                    operation_key: operation_key.to_string(),
                };
                if let Some((pause_rung, marker)) = self.pause_after_begin.as_ref() {
                    if pause_rung == rung {
                        let parsed = serde_json::from_str::<serde_json::Value>(&evidence)
                            .unwrap_or(serde_json::Value::Null);
                        std::fs::write(
                            marker,
                            serde_json::to_vec_pretty(&serde_json::json!({
                                "worker_pid": std::process::id(),
                                "pre_ref_fault_injected": true,
                                "rung": rung,
                                "operation_key": operation_key,
                                "previous_head_sha": parsed.get("previous_head_sha"),
                                "expected_head_sha": parsed.get("expected_head_sha"),
                            }))
                            .map_err(|error| error.to_string())?,
                        )
                        .map_err(|error| error.to_string())?;
                        tokio::time::sleep(std::time::Duration::from_secs(300)).await;
                        return Err(format!(
                            "delivery recovery smoke was not hard-killed after beginning {rung}"
                        ));
                    }
                }
                Ok(DeliveryMutationBegin::Dispatch(Some(token)))
            }
            Ok(false) => {
                let existing = sqlx::query_as::<_, delivery_run::DeliveryMutationIntent>(
                    "SELECT intent_id, run_id, claim_epoch, rung, operation_key, status,
                            process_instance, evidence_json, started_at, updated_at
                     FROM delivery_mutation_intents
                     WHERE run_id=? AND rung=? AND operation_key=?",
                )
                .bind(&self.run_id)
                .bind(rung)
                .bind(operation_key)
                .fetch_optional(&self.db)
                .await
                .map_err(|error| format!("cannot inspect prior mutation receipt: {error}"))?;
                let still_authorized = delivery_run::verify_delivery_mutation_permit(
                    &self.db,
                    &self.run_id,
                    &self.process,
                    self.claim_epoch,
                    chrono::Utc::now().timestamp_millis(),
                )
                .await
                .map_err(|error| format!("cannot recheck prior mutation receipt authority: {error}"))?;
                match existing {
                    Some(intent)
                        if still_authorized
                            && matches!(
                                intent.status.as_str(),
                                "committed" | "reconciled_committed"
                            ) => Ok(DeliveryMutationBegin::AlreadyCommitted(
                        DeliveryMutationCommittedReceipt {
                            intent_id: intent.intent_id,
                            rung: intent.rung,
                            operation_key: intent.operation_key,
                            result_evidence: intent.evidence_json,
                        },
                    )),
                    _ => Err(format!(
                        "run {} owner {} epoch {} could not durably begin external mutation {rung}; the effect was not dispatched",
                        self.run_id, self.process.instance_id, self.claim_epoch
                    )),
                }
            }
            Err(error) => Err(format!(
                "run {} epoch {} failed to persist external mutation intent {rung}: {error}; the effect was not dispatched",
                self.run_id, self.claim_epoch
            )),
        }
    }

    async fn commit_external_mutation(
        &self,
        intent: &DeliveryMutationIntentToken,
        evidence: &str,
    ) -> std::result::Result<(), String> {
        let evidence = normalize_mutation_evidence(evidence);
        match delivery_run::resolve_delivery_mutation_intent_committed(
            &self.db,
            &intent.id,
            &self.process,
            self.claim_epoch,
            Some(&evidence),
            chrono::Utc::now().timestamp_millis(),
        )
        .await
        {
            Ok(true) => {
                if let Some((pause_rung, marker)) = self.pause_after_commit.as_ref() {
                    if pause_rung == &intent.rung {
                        std::fs::write(
                            marker,
                            serde_json::to_vec_pretty(&serde_json::json!({
                                "worker_pid": std::process::id(),
                                "post_remote_commit_pre_outcome_fault_injected": true,
                                "rung": intent.rung,
                                "operation_key": intent.operation_key,
                                "result_evidence": serde_json::from_str::<serde_json::Value>(&evidence).unwrap_or(serde_json::Value::Null),
                            }))
                            .map_err(|error| error.to_string())?,
                        )
                        .map_err(|error| error.to_string())?;
                        tokio::time::sleep(std::time::Duration::from_secs(300)).await;
                        return Err(format!(
                            "delivery recovery smoke was not hard-killed after committing {}",
                            intent.rung
                        ));
                    }
                }
                Ok(())
            }
            Ok(false) => Err(format!(
                "external mutation {} completed but its durable intent {} could not be committed",
                intent.rung, intent.id
            )),
            Err(error) => Err(format!(
                "external mutation {} completed but durable intent settlement failed: {error}",
                intent.rung
            )),
        }
    }

    async fn mark_external_mutation_unknown(
        &self,
        intent: &DeliveryMutationIntentToken,
        detail: &str,
    ) -> std::result::Result<(), String> {
        let evidence = json!({
            "detail_digest": format!("sha256:{:x}", Sha256::digest(detail.as_bytes())),
            "classification": "external_result_uncertain",
        })
        .to_string();
        match delivery_run::mark_delivery_mutation_intent_unknown(
            &self.db,
            &intent.id,
            &self.process,
            self.claim_epoch,
            Some(&evidence),
            chrono::Utc::now().timestamp_millis(),
        )
        .await
        {
            Ok(true) => Ok(()),
            Ok(false) => Err(format!(
                "durable intent {} could not be marked unknown",
                intent.id
            )),
            Err(error) => Err(format!(
                "durable intent {} unknown settlement failed: {error}",
                intent.id
            )),
        }
    }

    async fn materialize_local_commit(
        &self,
        intent: &DeliveryMutationIntentToken,
        cwd: &std::path::Path,
        default_branch_hint: Option<&str>,
        expected_branch: &str,
        persisted_identity: &DeliveryIdentitySnapshot,
        evidence: &LocalCommitIntentEvidence,
    ) -> std::result::Result<DeliveryIdentitySnapshot, String> {
        let pause_marker = self
            .pause_before_materialize
            .as_ref()
            .and_then(|(pause_rung, marker)| (pause_rung == &intent.rung).then_some(marker));
        delivery_run::with_receipted_local_commit_cas(
            &self.db,
            &self.run_id,
            &self.process,
            self.claim_epoch,
            &intent.id,
            &intent.operation_key,
            chrono::Utc::now().timestamp_millis(),
            || {
                delivery::materialize_receipted_local_commit_with_fault_marker(
                    cwd,
                    default_branch_hint,
                    expected_branch,
                    persisted_identity,
                    evidence,
                    pause_marker.map(std::path::PathBuf::as_path),
                )
            },
        )
        .await
        .map_err(|error| error.to_string())
    }

    async fn materialize_branch_update(
        &self,
        request: &delivery::BranchUpdateMaterialization,
    ) -> std::result::Result<DeliveryIdentitySnapshot, String> {
        let operation_key = request.operation_key();
        let intent = sqlx::query_as::<_, delivery_run::DeliveryMutationIntent>(
            "SELECT intent_id, run_id, claim_epoch, rung, operation_key, status,
                    process_instance, evidence_json, started_at, updated_at
             FROM delivery_mutation_intents
             WHERE run_id=? AND rung='provider_pr_branch_update' AND operation_key=?
               AND status IN ('committed','reconciled_committed')",
        )
        .bind(&self.run_id)
        .bind(&operation_key)
        .fetch_optional(&self.db)
        .await
        .map_err(|error| format!("cannot inspect committed branch-update receipt: {error}"))?
        .ok_or_else(|| {
            "exact committed branch-update receipt is absent; local branch was not advanced"
                .to_string()
        })?;
        let envelope: serde_json::Value = intent
            .evidence_json
            .as_deref()
            .and_then(|value| serde_json::from_str(value).ok())
            .ok_or_else(|| "committed branch-update receipt has no result evidence".to_string())?;
        let result = envelope
            .get("committed_result")
            .filter(|value| !value.is_null())
            .unwrap_or(&envelope);
        if result.get("head").and_then(serde_json::Value::as_str)
            != Some(request.next_head_sha.as_str())
        {
            return Err(
                "committed branch-update receipt does not match the requested new head".into(),
            );
        }
        delivery_run::with_receipted_branch_update_cas(
            &self.db,
            &self.run_id,
            &self.process,
            self.claim_epoch,
            &intent.intent_id,
            &operation_key,
            chrono::Utc::now().timestamp_millis(),
            || delivery::materialize_fetched_branch_update(request),
        )
        .await
        .map_err(|error| error.to_string())
    }
}

fn normalize_mutation_evidence(evidence: &str) -> String {
    serde_json::from_str::<serde_json::Value>(evidence)
        .map(|value| value.to_string())
        .unwrap_or_else(|_| {
            json!({
                "detail_digest": format!("sha256:{:x}", Sha256::digest(evidence.as_bytes())),
            })
            .to_string()
        })
}

async fn drive_delivery_with_lease_heartbeat<F, T, Tick, TickFuture, Clock>(
    db: &sqlx::SqlitePool,
    run_id: &str,
    process: &ProcessIdentity,
    claim_epoch: i64,
    operation: F,
    mut next_tick: Tick,
    mut clock: Clock,
    lease_ttl_ms: i64,
) -> Result<T>
where
    F: Future<Output = T>,
    Tick: FnMut() -> TickFuture,
    TickFuture: Future<Output = ()>,
    Clock: FnMut() -> i64,
{
    let initial_now = clock();
    if !delivery_run::renew_delivery_lease(
        db,
        run_id,
        process,
        claim_epoch,
        initial_now,
        lease_ttl_ms,
    )
    .await?
    {
        return Err(crate::errors::AppError::Other(
            "delivery lease was lost before the in-flight operation started; no new delivery operation was polled"
                .into(),
        ));
    }
    let mut last_confirmed_expiry = initial_now.saturating_add(lease_ttl_ms);

    tokio::pin!(operation);
    loop {
        tokio::select! {
            result = operation.as_mut() => return Ok(result),
            _ = next_tick() => {
                let heartbeat_now = clock();
                match delivery_run::renew_delivery_lease(
                    db,
                    run_id,
                    process,
                    claim_epoch,
                    heartbeat_now,
                    lease_ttl_ms,
                ).await {
                    Ok(true) => {
                        last_confirmed_expiry = heartbeat_now.saturating_add(lease_ttl_ms);
                    }
                    Ok(false) => {
                        tracing::error!(
                            run_id,
                            owner = %process.instance_id,
                            claim_epoch,
                            "delivery lease heartbeat lost ownership; dropping the stale operation before it can cross another mutation rung"
                        );
                        return Err(crate::errors::AppError::Other(
                            "delivery lease ownership changed while an operation was in flight; external state is uncertain and requires observe-only reconciliation"
                                .into(),
                        ));
                    }
                    Err(error) => {
                        // A transient SQLite failure may be retried only while the
                        // last positively-confirmed lease is still live. Once that
                        // boundary is crossed, continuing would let a competitor
                        // claim the run while this future can still mutate.
                        if heartbeat_now >= last_confirmed_expiry {
                            tracing::error!(run_id, claim_epoch, %error, "delivery lease became uncertain at expiry; dropping the stale operation for observe-only reconciliation");
                            return Err(crate::errors::AppError::Other(
                                "delivery lease could not be renewed before its confirmed expiry; external state is uncertain and requires observe-only reconciliation"
                                    .into(),
                            ));
                        }
                        tracing::warn!(run_id, claim_epoch, %error, last_confirmed_expiry, "delivery lease heartbeat failed transiently before confirmed expiry");
                    }
                }
            }
        }
    }
}

async fn await_delivery_with_lease_heartbeat<F, T>(
    db: &sqlx::SqlitePool,
    durable: &PreparedDurableRun,
    operation: F,
) -> Result<T>
where
    F: Future<Output = T>,
{
    drive_delivery_with_lease_heartbeat(
        db,
        &durable.id,
        &durable.process,
        durable.claim_epoch,
        operation,
        || {
            tokio::time::sleep(std::time::Duration::from_millis(
                DELIVERY_LEASE_HEARTBEAT_MS,
            ))
        },
        || chrono::Utc::now().timestamp_millis(),
        DELIVERY_LEASE_TTL_MS,
    )
    .await
}

async fn reconcile_foreground_claim<R: delivery::DeliveryRemote>(
    db: &sqlx::SqlitePool,
    run: &PreparedDurableRun,
    remote: Option<&R>,
) -> Result<()> {
    let now = chrono::Utc::now().timestamp_millis();
    if delivery_run::verify_delivery_mutation_permit(db, &run.id, &run.process, run.claim_epoch, now).await? {
        return Ok(());
    }
    let row = sqlx::query("SELECT * FROM delivery_runs WHERE id=? AND lease_owner=? AND claim_epoch=?")
        .bind(&run.id).bind(&run.process.instance_id).bind(run.claim_epoch)
        .fetch_one(db).await?;
    let claimed = delivery_run::ClaimedRecovery {
        run_id: run.id.clone(), claim_epoch: run.claim_epoch,
        objective_id: run.objective_id.clone(),
        workspace_path: run.workspace_path.to_string_lossy().into_owned(),
        worktree_identity: run.worktree_identity.clone(), repo_identity: run.repo_identity.clone(),
        base_branch: row.try_get("base_branch")?, head_branch: run.head_branch.clone(),
        change_set_digest: run.change_set_digest.clone(), expected_head_sha: run.expected_head_sha.clone(),
        requested_ceiling: row.try_get("requested_ceiling")?, autonomous_completion: row.try_get::<i64,_>("autonomous_completion")? != 0,
        canonical_pr_number: row.try_get("canonical_pr_number")?, canonical_pr_url: row.try_get("canonical_pr_url")?,
        canonical_head_sha: row.try_get("canonical_head_sha")?, pr_title_intent: row.try_get("pr_title_intent")?, pr_body_intent: row.try_get("pr_body_intent")?,
        reached_ceiling: row.try_get("reached_ceiling")?, stage: row.try_get("stage")?, status: row.try_get("status")?,
        wait_class: row.try_get("wait_class")?, next_action: row.try_get("next_action")?,
        next_action_authorized: row.try_get::<i64,_>("next_action_authorized")? != 0,
        failure_signature: row.try_get("failure_signature")?, stage_attempt: row.try_get("stage_attempt")?, progress_revision: row.try_get("progress_revision")?,
        action: delivery_run::RecoveryAction::ObserveOnly,
    };
    let mut observed = delivery::observe_delivery_takeover_with_receipted_parent(
        &run.workspace_path, Some(&claimed.base_branch), &run.head_branch, &run.identity_snapshot(),
        claimed.canonical_pr_number.map(|n| n as u64), claimed.canonical_pr_url.as_deref(), None, remote,
    ).await.map_err(crate::errors::AppError::Other)?;
    let release_seen = reconcile_unresolved_delivery_mutation_intents(db, &claimed, &run.process, remote, &mut observed)
        .await?;
    delivery::reconcile_local_release_intent(&run.workspace_path, Some(&claimed.base_branch),
        &run.head_branch, &run.expected_head_sha, !release_seen, remote)
        .await.map_err(crate::errors::AppError::Other)?;
    if !delivery_run::mark_delivery_claim_reconciled(db, &run.id, &run.process, run.claim_epoch,
        chrono::Utc::now().timestamp_millis()).await? {
        return Err(crate::errors::AppError::Other("foreground reconciliation lost its owner/epoch; no mutation dispatched".into()));
    }
    Ok(())
}

/// Preserve the existing delivery scope, but never exceed today's authorization.
async fn resume_ceiling(
    db: &sqlx::SqlitePool,
    id: &str,
    authorized: DeliveryCeiling,
    requested: Option<DeliveryCeiling>,
) -> Result<(DeliveryCeiling, Option<String>)> {
    let selected = requested.map(|value| authorized.clamp_request(value)).unwrap_or(authorized);
    let recorded = sqlx::query_scalar::<_, String>(
        "SELECT requested_ceiling FROM delivery_runs WHERE id=?",
    ).bind(id).fetch_optional(db).await?;
    let Some(recorded) = recorded else { return Ok((selected, None)); };
    let previous = parse_ceiling(&recorded).ok_or_else(||
        crate::errors::AppError::Other(format!("unrecognized recorded delivery ceiling: {recorded}")))?;
    if authorized.clamp_request(previous) != previous {
        return Err(crate::errors::AppError::ToolArgument(format!(
            "已记录上限 {recorded} 超出当前会话/配置授权上限 {}；未执行交付，请使用当前授权范围。", ceiling_label(authorized))));
    }
    if selected.clamp_request(previous) != previous {
        return Ok((previous, Some(format!("同一交付沿用 {recorded}（本次请求 {}），未扩大授权范围。", ceiling_label(selected)))));
    }
    Ok((selected, None))
}

async fn prepare_durable_run(
    args: &Value,
    ctx: &ExecCtx,
    configured_ceiling: DeliveryCeiling,
    requested_ceiling: Option<DeliveryCeiling>,
) -> Result<Option<PreparedDurableRun>> {
    let Some(db) = ctx.db.as_ref() else {
        return Ok(None);
    };
    let expected_branch = args
        .get("expect_branch")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let (objective_id, task_segment_id) = durable_objective_identity(db, ctx).await?;
    if ctx.task_id.is_none() && crate::agent::execution_workspace::is_git_repository(&ctx.cwd) {
        crate::agent::execution_workspace::verify_objective_workspace(db, &objective_id, &ctx.cwd)
            .await
            .map_err(|error| {
                crate::errors::AppError::Other(format!(
                "系统身份冲突: deliver_changes cwd is not the Objective managed workspace: {error}"
            ))
            })?;
    }
    let (repo, _) = delivery::resolve_delivery_repo(&ctx.cwd, None, expected_branch)
        .map_err(crate::errors::AppError::ToolArgument)?;
    if expected_branch.is_some_and(|expected| expected != repo.branch) {
        return Err(crate::errors::AppError::ToolArgument(format!(
            "expect_branch 不匹配当前 objective 的交付分支 {}；未执行交付。系统自动重试/自愈：在登记工作区核对 git status 和 git branch --show-current，使用 expect_branch={} 重试 deliver_changes；不得切回上一单已合并分支。", repo.branch, repo.branch)));
    }
    let identity =
        delivery::capture_delivery_identity(&repo).map_err(crate::errors::AppError::Other)?;
    let repo_identity = identity.repo_identity;
    let expected_head_sha = identity.head_sha;
    let change_set_digest = identity.change_set_digest;
    let worktree_identity = identity.worktree_identity;
    let id = durable_run_id(&objective_id, &repo_identity);
    let process = foreground_delivery_process_identity();
    let (selected_ceiling, _) = {
        delivery_run::ensure_schema(db).await?;
        resume_ceiling(db, &id, configured_ceiling, requested_ceiling).await?
    };
    let head_branch = repo.branch.clone();
    // Record the agent's PR title/body intent on the durable run BEFORE
    // admission, so a call that is subsequently blocked (a competing lease, an
    // unresolved mutation, an expiring foreground turn) still leaves the real
    // title/body behind for the background takeover. A `None` argument keeps any
    // previously recorded intent.
    let now = chrono::Utc::now().timestamp_millis();
    delivery_run::record_delivery_pr_intent(
        db,
        &id,
        args.get("title").and_then(Value::as_str),
        args.get("body").and_then(Value::as_str),
        now,
    )
    .await?;
    let run = NewDeliveryRun {
        id: id.clone(),
        objective_id,
        run_kind: "deliver_changes".into(),
        session_id: ctx.session_id.clone(),
        root_turn_id: ctx.root_turn_id.clone(),
        task_segment_id,
        task_id: ctx.task_id.clone(),
        workspace_path: repo.root.to_string_lossy().into_owned(),
        worktree_identity,
        repo_identity,
        base_branch: repo.default_branch,
        head_branch: head_branch.clone(),
        change_set_digest,
        expected_head_sha: expected_head_sha.clone(),
        canonical_pr_number: None,
        canonical_pr_url: None,
        canonical_head_sha: None,
        requested_ceiling: ceiling_label(selected_ceiling).into(),
        reached_ceiling: "local".into(),
        stage: "preflight".into(),
        status: "running".into(),
        wait_class: None,
        next_action: Some("deliver".into()),
        next_action_authorized: true,
        autonomous_completion: autonomous_completion_from_args(args),
    };
    reconcile_advanced_delivery_run_identity(db, &repo.root, &run, &process, now).await?;
    let claim_epoch = delivery_run::create_delivery_run(db, &run, &process, now, 90_000).await?;
    Ok(Some(PreparedDurableRun {
        id,
        process,
        claim_epoch,
        objective_id: run.objective_id,
        workspace_path: repo.root,
        worktree_identity: run.worktree_identity,
        repo_identity: run.repo_identity,
        change_set_digest: run.change_set_digest,
        expected_head_sha,
        head_branch,
    }))
}

/// If a durable DeliveryRun already exists for this objective/repo but its
/// expected head and change-set advanced legitimately (for example the branch
/// was merged-forward to pick up a newer baseline while resolving a BEHIND PR),
/// record a receipt-backed identity revision and rewrite the run's identity so
/// the subsequent `create_delivery_run` re-admission renews the lease instead
/// of colliding. Genuine conflicts (different objective/repo/worktree/branch/
/// workspace) are left to `create_delivery_run`, which refuses them.
async fn reconcile_advanced_delivery_run_identity(
    db: &sqlx::SqlitePool,
    repo_root: &std::path::Path,
    run: &NewDeliveryRun,
    process: &ProcessIdentity,
    now: i64,
) -> Result<()> {
    let existing = sqlx::query(
        "SELECT objective_id, run_kind, session_id, task_id, workspace_path,
                worktree_identity, repo_identity, base_branch, head_branch,
                change_set_digest, expected_head_sha, requested_ceiling
         FROM delivery_runs WHERE id=?",
    )
    .bind(&run.id)
    .fetch_optional(db)
    .await?;
    let Some(existing) = existing else {
        return Ok(());
    };
    let existing_head: String = existing.try_get("expected_head_sha")?;
    let existing_digest: String = existing.try_get("change_set_digest")?;
    if existing_head == run.expected_head_sha && existing_digest == run.change_set_digest {
        return Ok(());
    }
    // Only a legitimate forward advance of the expected head may reconcile.
    let non_head_matches =
        existing.try_get::<String, _>("objective_id")? == run.objective_id
            && existing.try_get::<String, _>("run_kind")? == run.run_kind
            && existing.try_get::<Option<String>, _>("session_id")? == run.session_id
            && existing.try_get::<Option<String>, _>("task_id")? == run.task_id
            && existing.try_get::<String, _>("workspace_path")? == run.workspace_path
            && existing.try_get::<String, _>("worktree_identity")? == run.worktree_identity
            && existing.try_get::<String, _>("repo_identity")? == run.repo_identity
            && existing.try_get::<String, _>("base_branch")? == run.base_branch
            && existing.try_get::<String, _>("head_branch")? == run.head_branch
            && delivery_run::delivery_ceiling_allows_resume(
                &existing.try_get::<String, _>("requested_ceiling")?, &run.requested_ceiling);
    // CF-TRUTH-R6: continuing the same delivery in the same worktree with a new
    // pending change-set is a legitimate advance, not a foreign identity. Only
    // a rewritten head (or a different objective/worktree/repo/branch) stays a
    // conflict and is left to `create_delivery_run`'s guard.
    let head_advances = existing_head == run.expected_head_sha
        || delivery_is_forward_advance(repo_root, &existing_head, &run.expected_head_sha)?;
    if !non_head_matches || !head_advances {
        // Genuine conflict (or not a forward advance): let create_delivery_run
        // apply the existing identity-collision guard.
        return Ok(());
    }
    let mut revision = DeliveryIdentityRevision {
        receipt_id: String::new(),
        objective_id: run.objective_id.clone(),
        repo_identity: run.repo_identity.clone(),
        worktree_identity: run.worktree_identity.clone(),
        previous_expected_head_sha: existing_head,
        previous_change_set_digest: existing_digest,
        next_expected_head_sha: run.expected_head_sha.clone(),
        next_change_set_digest: run.change_set_digest.clone(),
    };
    revision.receipt_id = delivery_run::delivery_identity_revision_receipt_id(&run.id, &revision);
    delivery_run::reconcile_delivery_run_identity(db, run, process, now, &revision).await?;
    Ok(())
}

/// True when `previous_head` is a real ancestor of `next_head` in `repo_root`,
/// i.e. the branch moved forward (merge/fast-forward) rather than being
/// rewritten. A rewrite (rebase/force-push) is not a legitimate advance and
/// must not reconcile the delivery identity. Fails closed on any ambiguity.
fn delivery_is_forward_advance(
    repo_root: &std::path::Path,
    previous_head: &str,
    next_head: &str,
) -> Result<bool> {
    if previous_head.is_empty() || next_head.is_empty() || previous_head == next_head {
        return Ok(false);
    }
    let Ok(repository) = git2::Repository::open(repo_root) else {
        return Ok(false);
    };
    let Ok(previous) = repository.revparse_single(previous_head) else {
        return Ok(false);
    };
    let Ok(next) = repository.revparse_single(next_head) else {
        return Ok(false);
    };
    Ok(repository.graph_descendant_of(next.id(), previous.id()).unwrap_or(false))
}

fn foreground_delivery_process_identity() -> ProcessIdentity {
    ProcessIdentity::new(
        format!(
            "{}:{}:delivery:{}",
            std::process::id(),
            crate::storage::db::current_process_start_token()
                .unwrap_or_else(|| "unknown-start".into()),
            uuid::Uuid::new_v4(),
        ),
        env!("CARGO_PKG_VERSION"),
        option_env!("CODEFACTORY_BUILD_NUMBER").unwrap_or(env!("CARGO_PKG_VERSION")),
    )
}

fn autonomous_completion_from_args(args: &Value) -> bool {
    // Invoking deliver_changes is already the user's authorization to reach
    // the selected ceiling. Technical waits/restarts must not manufacture a
    // second confirmation gate; only an explicit false opts out.
    args.get("autonomous_completion")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

async fn persist_durable_outcome(
    db: &sqlx::SqlitePool,
    durable: &mut PreparedDurableRun,
    outcome: &delivery::DeliveryOutcome,
) -> Result<()> {
    let core_input = core_input_request_for_outcome(outcome);
    let status = match outcome.final_state.as_str() {
        "delivered" | "noop" => "awaiting_completion_arbitration",
        // CF-STOP-R1: a stopped delivery is a deliberate terminal state, not a
        // failure — no recovery path may pick it back up (see
        // `plan_startup_recovery`'s candidate filter and the stop fence).
        "stopped" => "stopped",
        "waiting" => "waiting",
        _ if core_input.is_some() => "core_input_required",
        _ if outcome.recoverable => "agent_action_required",
        _ if outcome.recovery_class == delivery::RecoveryClass::ExternalStateUncertain => {
            "platform_incident"
        }
        _ => "failed_internal",
    };
    let recovery_class = serde_json::to_value(outcome.recovery_class)
        .ok()
        .and_then(|value| value.as_str().map(String::from));
    let expected_head_sha = outcome
        .commit_sha
        .clone()
        .unwrap_or_else(|| durable.expected_head_sha.clone());
    let identity_revision = if expected_head_sha != durable.expected_head_sha {
        let (observed_repo, _) = delivery::resolve_delivery_repo(
            &durable.workspace_path,
            None,
            Some(&durable.head_branch),
        )
        .map_err(crate::errors::AppError::Other)?;
        let observed_identity = delivery::capture_delivery_identity(&observed_repo)
            .map_err(crate::errors::AppError::Other)?;
        if observed_identity.head_sha != expected_head_sha {
            return Err(crate::errors::AppError::Other(format!(
                "delivery outcome head {} does not match observed workspace head {}",
                expected_head_sha, observed_identity.head_sha
            )));
        }
        build_delivery_identity_revision(
            durable,
            &observed_identity.repo_identity,
            &observed_identity.worktree_identity,
            &observed_identity.head_sha,
            &observed_identity.change_set_digest,
        )?
    } else {
        None
    };
    let observation = DeliveryObservation {
        head_branch: outcome
            .branch
            .clone()
            .unwrap_or_else(|| durable.head_branch.clone()),
        stage: outcome.stage.clone(),
        status: status.into(),
        wait_class: recovery_class,
        next_action: outcome.next_action.clone(),
        reached_ceiling: outcome.reached_state.clone(),
        expected_head_sha: expected_head_sha.clone(),
        canonical_pr_number: outcome.pr_number.map(|value| value as i64),
        canonical_pr_url: outcome.pr_url.clone(),
        canonical_head_sha: outcome.pr_number.map(|_| expected_head_sha),
        failure_signature: (!matches!(
            outcome.final_state.as_str(),
            "delivered" | "noop" | "stopped"
        ))
        .then(|| outcome.code.clone()),
        core_input,
        identity_revision: identity_revision.clone(),
    };
    delivery_run::record_delivery_observation(
        db,
        &durable.id,
        &durable.process,
        durable.claim_epoch,
        &observation,
        chrono::Utc::now().timestamp_millis(),
        outcome
            .retry_after_ms
            .unwrap_or(30_000)
            .saturating_add(60_000) as i64,
    )
    .await?;
    if let Some(revision) = identity_revision {
        durable.expected_head_sha = revision.next_expected_head_sha;
        durable.change_set_digest = revision.next_change_set_digest;
    }
    Ok(())
}

fn build_delivery_identity_revision(
    durable: &PreparedDurableRun,
    observed_repo_identity: &str,
    observed_worktree_identity: &str,
    observed_head_sha: &str,
    observed_change_set_digest: &str,
) -> Result<Option<DeliveryIdentityRevision>> {
    if observed_repo_identity != durable.repo_identity
        || observed_worktree_identity != durable.worktree_identity
    {
        return Err(crate::errors::AppError::Other(
            "delivery identity revision observed a different repo/worktree; refused before persistence"
                .into(),
        ));
    }
    if observed_head_sha == durable.expected_head_sha
        && observed_change_set_digest == durable.change_set_digest {
        return Ok(None);
    }
    if observed_head_sha.is_empty() || observed_change_set_digest.is_empty() {
        return Err(crate::errors::AppError::Other(
            "delivery identity revision requires a resolved head and change-set digest".into(),
        ));
    }

    let mut revision = DeliveryIdentityRevision {
        receipt_id: String::new(),
        objective_id: durable.objective_id.clone(),
        repo_identity: durable.repo_identity.clone(),
        worktree_identity: durable.worktree_identity.clone(),
        previous_expected_head_sha: durable.expected_head_sha.clone(),
        previous_change_set_digest: durable.change_set_digest.clone(),
        next_expected_head_sha: observed_head_sha.into(),
        next_change_set_digest: observed_change_set_digest.into(),
    };
    revision.receipt_id =
        delivery_run::delivery_identity_revision_receipt_id(&durable.id, &revision);
    Ok(Some(revision))
}

fn core_input_request_for_outcome(outcome: &delivery::DeliveryOutcome) -> Option<CoreInputRequest> {
    if outcome.recovery_class != delivery::RecoveryClass::CoreInputRequired {
        return None;
    }
    let mut missing = Vec::new();
    if let Some(capability) = outcome.capability_gap.as_deref() {
        missing.push(serde_json::json!({
            "kind": "capability",
            "key": capability,
        }));
    }
    if let Some(next_action) = outcome.next_action.as_deref() {
        missing.push(serde_json::json!({
            "kind": "required_input",
            "key": outcome.code,
            "resume_action": next_action,
        }));
    }
    if missing.is_empty() {
        return None;
    }
    Some(CoreInputRequest {
        request_key: outcome.code.clone(),
        inputs_json: serde_json::Value::Array(missing).to_string(),
        attempts_json: serde_json::json!({
            "alternatives_exhausted": true,
            "observed_stages": outcome.steps.iter().map(|step| &step.step).collect::<Vec<_>>(),
        })
        .to_string(),
        resume_stage: outcome.stage.clone(),
    })
}

/// M109/R3: reconcile one unresolved `provider_pr_body_update` against what the
/// forge actually holds.
///
/// A PR body is display content: the delivery tool itself rewrites it (README
/// decision block, `Scenario-Test` lines), an orchestrator may `gh pr edit` it,
/// and the forge may normalise whitespace. Byte inequality therefore does *not*
/// mean "an external side effect of unknown outcome" — it means the body moved
/// on, and the right response is to adopt the observed text as the new baseline
/// and keep delivering. Only a different pull request is still a hard identity
/// conflict, because then we cannot say whose body we are looking at.
fn pr_body_update_confirmation(
    observed_pr_number: u64,
    observed_body: &str,
    canonical_pr_number: Option<i64>,
    intent_operation_key: &str,
    head_branch: &str,
    base_branch: &str,
    expected_head_sha: &str,
) -> Result<serde_json::Value> {
    if let Some(canonical) = canonical_pr_number {
        if canonical != observed_pr_number as i64 {
            return Err(crate::errors::AppError::Other(
                "observed PR body belongs to a different pull request than the durable canonical PR"
                    .into(),
            ));
        }
    }
    let number_text = observed_pr_number.to_string();
    let observed_key = delivery::external_operation_key(
        "provider_pr_body_update",
        &[
            &number_text,
            observed_body,
            head_branch,
            base_branch,
            expected_head_sha,
        ],
    );
    let body_digest = delivery::external_operation_key("body", &[observed_body]);
    if observed_key == intent_operation_key {
        return Ok(json!({
            "confirmation": "pr_body_matches",
            "pr_number": observed_pr_number,
            "body_digest": body_digest,
        }));
    }
    tracing::warn!(
        pr_number = observed_pr_number,
        intent_operation_key = %intent_operation_key,
        observed_operation_key = %observed_key,
        "PR body diverged from the unresolved update; adopting the observed body instead of blocking delivery"
    );
    Ok(json!({
        "confirmation": "pr_body_adopted_observed_body",
        "pr_number": observed_pr_number,
        "body_digest": body_digest,
        "intent_operation_key": intent_operation_key,
        "observed_operation_key": observed_key,
        "adopted": true,
    }))
}

/// M118/R1: the single head question every delivery reconcile checkpoint asks.
///
/// Before this, the unresolved-mutation reconciler compared the observed PR
/// head with the persisted head using plain equality and therefore rejected
/// the two-parent merge commit the merge queue's `update-branch` writes
/// (session b48cc1e5, PR #743: `observed PR does not prove the persisted
/// delivery head`). The M115b policy already answers the real question, so the
/// checkpoint now delegates to `DeliveryRemote::head_is_explained` instead of
/// keeping its own copy of the rule.
///
/// Fail-closed is unchanged: a missing observation, an empty durable head, or a
/// head the provider cannot explain still refuses.
fn observed_head_proves_delivery<R: DeliveryRemote>(
    remote: &R,
    persisted_head: &str,
    observed_head: Option<&str>,
) -> bool {
    observed_head.is_some_and(|observed| {
        !persisted_head.is_empty() && remote.head_is_explained(persisted_head, observed)
    })
}

async fn reconcile_unresolved_delivery_mutation_intents<R: DeliveryRemote>(
    db: &sqlx::SqlitePool,
    claimed: &delivery_run::ClaimedRecovery,
    process: &ProcessIdentity,
    remote: Option<&R>,
    takeover: &mut delivery::DeliveryTakeoverObservation,
) -> Result<bool> {
    let intents =
        delivery_run::list_unresolved_delivery_mutation_intents(db, &claimed.run_id).await?;
    // A settled release intent still proves that durable DB begin happened.
    // In particular, the old owner can commit the provider result and crash
    // before upgrading the local receipt from `intent_release`. Looking only
    // at unresolved intents would then authorize an unsafe second dispatch if
    // the provider's read API is briefly eventually consistent.
    let mut release_intent_seen =
        delivery_run_has_release_mutation_intent(db, &claimed.run_id).await?;
    for intent in intents {
        let confirmation = match intent.rung.as_str() {
            "git_local_commit" => {
                let started =
                    started_delivery_mutation_evidence(db, &claimed.run_id, &intent.intent_id)
                        .await?
                        .ok_or_else(|| {
                            crate::errors::AppError::Other(
                                "unresolved local commit lacks immutable write-ahead evidence"
                                    .into(),
                            )
                        })?;
                let evidence: LocalCommitIntentEvidence =
                    serde_json::from_str(&started).map_err(|error| {
                        crate::errors::AppError::Other(format!(
                            "unresolved local commit evidence is invalid: {error}"
                        ))
                    })?;
                if evidence.operation_key() != intent.operation_key {
                    return Err(crate::errors::AppError::Other(
                        "unresolved local commit operation identity does not match its receipt"
                            .into(),
                    ));
                }
                let previous = DeliveryIdentitySnapshot {
                    repo_identity: evidence.repo_identity.clone(),
                    worktree_identity: evidence.worktree_identity.clone(),
                    head_sha: evidence.previous_head_sha.clone(),
                    change_set_digest: evidence.previous_change_set_digest.clone(),
                };
                let observed = delivery::observe_receipted_local_commit(
                    std::path::Path::new(&claimed.workspace_path),
                    Some(&claimed.base_branch),
                    &claimed.head_branch,
                    &previous,
                    &evidence,
                )
                .map_err(crate::errors::AppError::Other)?;
                if observed != takeover.identity || observed.head_sha != claimed.expected_head_sha {
                    return Err(crate::errors::AppError::Other(
                        "unresolved local commit does not match the revised durable head".into(),
                    ));
                }
                json!({
                    "confirmation": "local_commit_matches",
                    "head_sha": observed.head_sha,
                    "tree_sha": evidence.staged_tree_sha,
                })
            }
            "git_push" => {
                // M118/R1: the pushed branch head is one more place where the
                // delivery's own head can legitimately appear as a queue-synced
                // merge commit. Ask the same policy; a head nothing can prove
                // still refuses, and a missing observation is still a refusal.
                let pushed_head_proven = match takeover.remote_head_sha.as_deref() {
                    Some(observed) if observed == claimed.expected_head_sha => true,
                    Some(observed) => remote.is_some_and(|remote| {
                        observed_head_proves_delivery(
                            remote,
                            &claimed.expected_head_sha,
                            Some(observed),
                        )
                    }),
                    None => false,
                };
                if !pushed_head_proven {
                    return Err(crate::errors::AppError::Other(format!(
                        "unresolved git push {} has no positive matching remote-head observation",
                        intent.intent_id
                    )));
                }
                let expected_key = delivery::external_operation_key(
                    "git_push",
                    &[
                        &claimed.repo_identity,
                        &claimed.head_branch,
                        &claimed.expected_head_sha,
                    ],
                );
                if expected_key != intent.operation_key {
                    return Err(crate::errors::AppError::Other(
                        "unresolved git push operation identity does not match the durable run"
                            .into(),
                    ));
                }
                json!({
                    "confirmation": "remote_head_matches",
                    "remote_head_sha": claimed.expected_head_sha,
                })
            }
            "provider_pr_create" | "provider_pr_open_or_get" => {
                let remote = remote.ok_or_else(|| {
                    crate::errors::AppError::Other(
                        "unresolved PR creation has no read-only provider observer".into(),
                    )
                })?;
                let state = match remote
                    .observe_open_pr(&claimed.head_branch, &claimed.base_branch)
                    .await
                    .map_err(crate::errors::AppError::Other)?
                {
                    OpenPrObservation::Open(state) => state,
                    OpenPrObservation::Absent | OpenPrObservation::Unsupported => {
                        return Err(crate::errors::AppError::Other(
                            "unresolved PR creation is not positively visible yet; absence is not replay authority"
                                .into(),
                        ))
                    }
                };
                if !observed_head_proves_delivery(
                    remote,
                    &claimed.expected_head_sha,
                    state.head_sha.as_deref(),
                ) {
                    return Err(crate::errors::AppError::Other(
                        "observed PR does not prove the persisted delivery head".into(),
                    ));
                }
                let expected_key = delivery::external_operation_key(
                    &intent.rung,
                    &[
                        &state.pr.title,
                        &state.pr.body,
                        &claimed.head_branch,
                        &claimed.base_branch,
                        &claimed.expected_head_sha,
                    ],
                );
                if expected_key != intent.operation_key {
                    return Err(crate::errors::AppError::Other(
                        "observed PR title/body/head/base does not match the unresolved operation"
                            .into(),
                    ));
                }
                if takeover.canonical_pr_number.is_some()
                    && takeover.canonical_pr_number != Some(state.pr.number)
                {
                    return Err(crate::errors::AppError::Other(
                        "observed PR conflicts with the durable canonical PR number".into(),
                    ));
                }
                if takeover.canonical_pr_url.is_some()
                    && takeover.canonical_pr_url.as_deref() != Some(state.pr.url.as_str())
                {
                    return Err(crate::errors::AppError::Other(
                        "observed PR conflicts with the durable canonical PR URL".into(),
                    ));
                }
                if intent.status == "committed" {
                    let committed: serde_json::Value = intent
                        .evidence_json
                        .as_deref()
                        .and_then(|value| serde_json::from_str(value).ok())
                        .ok_or_else(|| {
                            crate::errors::AppError::Other(
                                "committed PR creation lacks its exact provider result".into(),
                            )
                        })?;
                    let committed = committed
                        .get("committed_result")
                        .filter(|value| !value.is_null())
                        .unwrap_or(&committed);
                    if committed
                        .get("pr_number")
                        .and_then(serde_json::Value::as_u64)
                        != Some(state.pr.number)
                        || committed.get("pr_url").and_then(serde_json::Value::as_str)
                            != Some(state.pr.url.as_str())
                    {
                        return Err(crate::errors::AppError::Other(
                            "fresh PR observation conflicts with the committed provider PR identity"
                                .into(),
                        ));
                    }
                }
                takeover.canonical_pr_number = Some(state.pr.number);
                takeover.canonical_pr_url = Some(state.pr.url.clone());
                takeover.canonical_head_sha = Some(claimed.expected_head_sha.clone());
                json!({
                    "confirmation": "open_pr_matches",
                    "pr_number": state.pr.number,
                    "pr_url": state.pr.url,
                    "head_sha": claimed.expected_head_sha,
                })
            }
            "provider_pr_body_update" => {
                let remote = remote.ok_or_else(|| {
                    crate::errors::AppError::Other(
                        "unresolved PR body update has no read-only provider observer".into(),
                    )
                })?;
                let state = match remote
                    .observe_open_pr(&claimed.head_branch, &claimed.base_branch)
                    .await
                    .map_err(crate::errors::AppError::Other)?
                {
                    OpenPrObservation::Open(state) => state,
                    OpenPrObservation::Absent | OpenPrObservation::Unsupported => {
                        return Err(crate::errors::AppError::Other(
                            "unresolved PR body update is not positively observable".into(),
                        ))
                    }
                };
                if !observed_head_proves_delivery(
                    remote,
                    &claimed.expected_head_sha,
                    state.head_sha.as_deref(),
                ) {
                    return Err(crate::errors::AppError::Other(
                        "observed PR body is attached to a foreign head; no update was replayed"
                            .into(),
                    ));
                }
                if claimed.canonical_pr_number.is_some()
                    && claimed.canonical_pr_number != Some(state.pr.number as i64)
                {
                    return Err(crate::errors::AppError::Other(
                        "observed PR body belongs to a different pull request than the durable canonical PR"
                            .into(),
                    ));
                }
                pr_body_update_confirmation(
                    state.pr.number,
                    &state.pr.body,
                    claimed.canonical_pr_number,
                    &intent.operation_key,
                    &claimed.head_branch,
                    &claimed.base_branch,
                    &claimed.expected_head_sha,
                )?
            }
            "provider_ci_rerun" => {
                if intent.status != "committed" {
                    return Err(crate::errors::AppError::Other(
                        "an uncertain CI rerun has no exact provider request observer; it remains observe-only"
                            .into(),
                    ));
                }
                let result = intent.evidence_json.as_deref().unwrap_or("null");
                json!({
                    "confirmation": "committed_result_receipt",
                    "result_digest": format!("sha256:{:x}", Sha256::digest(result.as_bytes())),
                })
            }
            "provider_pr_branch_update" => {
                if intent.status != "committed" {
                    return Err(crate::errors::AppError::Other(
                        "an uncertain PR branch update lacks a committed exact result".into(),
                    ));
                }
                let result: serde_json::Value = intent
                    .evidence_json
                    .as_deref()
                    .and_then(|value| serde_json::from_str(value).ok())
                    .ok_or_else(|| {
                        crate::errors::AppError::Other(
                            "committed PR branch update lacks result evidence".into(),
                        )
                    })?;
                let head = result
                    .get("head")
                    .and_then(serde_json::Value::as_str)
                    .filter(|head| !head.is_empty())
                    .ok_or_else(|| {
                        crate::errors::AppError::Other(
                            "committed PR branch update lacks the resulting head".into(),
                        )
                    })?;
                let remote = remote.ok_or_else(|| {
                    crate::errors::AppError::Other(
                        "committed PR branch update has no read-only provider observer".into(),
                    )
                })?;
                let state = match remote
                    .observe_open_pr(&claimed.head_branch, &claimed.base_branch)
                    .await
                    .map_err(crate::errors::AppError::Other)?
                {
                    OpenPrObservation::Open(state) => state,
                    _ => {
                        return Err(crate::errors::AppError::Other(
                            "committed PR branch update is not positively visible".into(),
                        ))
                    }
                };
                if !observed_head_proves_delivery(remote, head, state.head_sha.as_deref()) {
                    return Err(crate::errors::AppError::Other(
                        "committed PR branch update result differs from the current PR head".into(),
                    ));
                }
                json!({
                    "confirmation": "committed_result_receipt",
                    "result_digest": format!("sha256:{:x}", Sha256::digest(result.to_string().as_bytes())),
                })
            }
            "provider_pr_merge" => {
                let remote = remote.ok_or_else(|| {
                    crate::errors::AppError::Other(
                        "unresolved PR merge has no read-only provider observer".into(),
                    )
                })?;
                let started_evidence =
                    started_delivery_mutation_evidence(db, &claimed.run_id, &intent.intent_id)
                        .await?;
                let evidence: serde_json::Value = started_evidence
                    .as_deref()
                    .and_then(|value| serde_json::from_str(value).ok())
                    .ok_or_else(|| {
                        crate::errors::AppError::Other(
                            "unresolved PR merge lacks its durable operation envelope".into(),
                        )
                    })?;
                let number = evidence
                    .get("pr_number")
                    .and_then(serde_json::Value::as_u64)
                    .ok_or_else(|| {
                        crate::errors::AppError::Other(
                            "unresolved PR merge lacks its PR number".into(),
                        )
                    })?;
                let method = evidence
                    .get("method")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let expected_head = evidence
                    .get("expected_head")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let number_text = number.to_string();
                let expected_key = delivery::external_operation_key(
                    "provider_pr_merge",
                    &[&number_text, method, expected_head],
                );
                if expected_key != intent.operation_key
                    || expected_head != claimed.expected_head_sha
                    || claimed.canonical_pr_number != Some(number as i64)
                {
                    return Err(crate::errors::AppError::Other(
                        "unresolved PR merge identity does not match the durable run".into(),
                    ));
                }
                match remote
                    .observe_merge(number, expected_head)
                    .await
                    .map_err(crate::errors::AppError::Other)?
                {
                    MergeObservation::Merged { merge_sha } => json!({
                        "confirmation": "merge_observed",
                        "pr_number": number,
                        "merge_sha": merge_sha,
                    }),
                    MergeObservation::OpenSameHead { auto_merge: true } => json!({
                        "confirmation": "auto_merge_observed",
                        "pr_number": number,
                        "head_sha": expected_head,
                    }),
                    _ => {
                        return Err(crate::errors::AppError::Other(
                            "unresolved PR merge has no positive merged/queued observation".into(),
                        ))
                    }
                }
            }
            "provider_release_trigger" => {
                release_intent_seen = true;
                let remote = remote.ok_or_else(|| {
                    crate::errors::AppError::Other(
                        "unresolved release trigger has no read-only release observer".into(),
                    )
                })?;
                // `unknown` settlement records uncertainty detail and may
                // replace the row's current evidence. The immutable started
                // event retains the original operation envelope, so takeover
                // resolves identity from that ledger rather than losing the
                // workflow/ref/head boundary after an in-flight failure.
                let started_evidence =
                    started_delivery_mutation_evidence(db, &claimed.run_id, &intent.intent_id)
                        .await?;
                let target: delivery::ReleaseDispatchTarget = intent
                    .evidence_json
                    .as_deref()
                    .and_then(|value| serde_json::from_str(value).ok())
                    .or_else(|| {
                        started_evidence
                            .as_deref()
                            .and_then(|value| serde_json::from_str(value).ok())
                    })
                    .ok_or_else(|| {
                        crate::errors::AppError::Other(
                            "unresolved release trigger lacks an exact workflow/ref/head envelope"
                                .into(),
                        )
                    })?;
                if target.git_ref != claimed.base_branch
                    || target.workflow.trim().is_empty()
                    || target.head_sha.trim().is_empty()
                    || target.operation_key() != intent.operation_key
                {
                    return Err(crate::errors::AppError::Other(
                        "unresolved release trigger identity does not match its durable workflow/ref/head operation"
                            .into(),
                    ));
                }
                match remote
                    .observe_release_dispatch(&target)
                    .await
                    .map_err(crate::errors::AppError::Other)?
                {
                    delivery::ReleaseDispatchObservation::Triggered {
                        run_id,
                        status,
                        head_sha,
                        detail,
                    } if head_sha == target.head_sha => json!({
                        "confirmation": "release_observed",
                        "workflow": target.workflow,
                        "git_ref": target.git_ref,
                        "head_sha": head_sha,
                        "run_id": run_id,
                        "status": status,
                        "detail_digest": format!("sha256:{:x}", Sha256::digest(detail.as_bytes())),
                    }),
                    delivery::ReleaseDispatchObservation::Absent => {
                        return Err(crate::errors::AppError::Other(
                            "unresolved release POST may still be in flight; exact absence is observation-only and never replay authority"
                                .into(),
                        ));
                    }
                    delivery::ReleaseDispatchObservation::Triggered { head_sha, .. } => {
                        return Err(crate::errors::AppError::Other(format!(
                            "observed release dispatch head {head_sha} does not match durable {}",
                            target.head_sha
                        )));
                    }
                    delivery::ReleaseDispatchObservation::HeadMismatch { observed_heads } => {
                        return Err(crate::errors::AppError::Other(format!(
                            "release workflow/ref has only nonmatching heads [{}]",
                            observed_heads.join(", ")
                        )));
                    }
                    delivery::ReleaseDispatchObservation::Unsupported(detail) => {
                        return Err(crate::errors::AppError::Other(format!(
                            "unresolved release trigger has no exact read-only observer: {detail}"
                        )));
                    }
                }
            }
            _ => {
                return Err(crate::errors::AppError::Other(format!(
                "unresolved delivery mutation rung {} has no safe positive reconciliation adapter",
                intent.rung
            )))
            }
        };
        let evidence = json!({
            "rung": intent.rung,
            "operation_key": intent.operation_key,
            "observation": confirmation,
            "committed_result": if intent.status == "committed" {
                intent.evidence_json
                    .as_deref()
                    .and_then(|value| serde_json::from_str::<serde_json::Value>(value).ok())
            } else {
                None
            },
        })
        .to_string();
        if !delivery_run::mark_delivery_mutation_intent_reconciled_committed(
            db,
            &intent.intent_id,
            process,
            claimed.claim_epoch,
            Some(&evidence),
            chrono::Utc::now().timestamp_millis(),
        )
        .await?
        {
            return Err(crate::errors::AppError::Other(format!(
                "delivery mutation intent {} lost its takeover epoch before reconciliation",
                intent.intent_id
            )));
        }
    }
    Ok(release_intent_seen)
}

async fn delivery_run_has_release_mutation_intent(
    db: &sqlx::SqlitePool,
    run_id: &str,
) -> Result<bool> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM delivery_mutation_intents
         WHERE run_id=? AND rung='provider_release_trigger'",
    )
    .bind(run_id)
    .fetch_one(db)
    .await?;
    Ok(count > 0)
}

async fn started_delivery_mutation_evidence(
    db: &sqlx::SqlitePool,
    run_id: &str,
    intent_id: &str,
) -> Result<Option<String>> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT detail_json FROM delivery_run_events
         WHERE run_id=? AND event_kind='mutation_intent_started'
         ORDER BY created_at, id",
    )
    .bind(run_id)
    .fetch_all(db)
    .await?;
    for detail in rows {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&detail) else {
            continue;
        };
        if value.get("intent_id").and_then(serde_json::Value::as_str) != Some(intent_id) {
            continue;
        }
        return Ok(value.get("evidence").map(serde_json::Value::to_string));
    }
    Ok(None)
}

fn local_takeover_identity_conflict_observation(
    claimed: &delivery_run::ClaimedRecovery,
) -> DeliveryObservation {
    DeliveryObservation {
        head_branch: claimed.head_branch.clone(),
        stage: "takeover_reconciliation".into(),
        status: "waiting".into(),
        wait_class: Some("delivery_identity_conflict".into()),
        next_action: Some("await_system_capability_change".into()),
        reached_ceiling: claimed.reached_ceiling.clone(),
        expected_head_sha: claimed.expected_head_sha.clone(),
        canonical_pr_number: claimed.canonical_pr_number,
        canonical_pr_url: claimed.canonical_pr_url.clone(),
        canonical_head_sha: claimed.canonical_head_sha.clone(),
        failure_signature: Some("takeover_reconciliation:delivery_identity_conflict".into()),
        core_input: None,
        identity_revision: None,
    }
}

/// Reconcile a legitimate forward advance of the delivery head during takeover.
///
/// When the base branch moves mid-delivery the agent is explicitly told to merge
/// the latest base into the same managed branch, re-verify, and redeliver. The
/// managed HEAD therefore advances (a merge commit, or the agent's own commits on
/// top) while the durable `expected_head_sha` still names the pre-merge commit.
/// That is an identity *revision*, not a conflict, as long as the observed head
/// is a real descendant of the durable head in the same repo/worktree/branch.
/// Record the receipted revision and rewrite `claimed` so the read-only takeover
/// then observes the new head and the same delivery continues against the same
/// objective, branch and PR.
///
/// Returns `false` when this is not a legitimate advance (history rewritten,
/// branch switched, different repo/worktree, or no advance at all) or when a
/// concurrent actor already owns the conclusion. Those stay untouched so the
/// takeover still reports the genuine conflict and fails closed.
async fn reconcile_claimed_forward_advance_identity(
    db: &sqlx::SqlitePool,
    claimed: &mut delivery_run::ClaimedRecovery,
    process: &ProcessIdentity,
) -> Result<bool> {
    let cwd = std::path::PathBuf::from(&claimed.workspace_path);
    let (repo, _) = delivery::resolve_delivery_repo(
        &cwd,
        Some(&claimed.base_branch),
        Some(&claimed.head_branch),
    )
    .map_err(crate::errors::AppError::Other)?;
    // A branch switch is never a forward advance of the managed run.
    if repo.branch != claimed.head_branch {
        return Ok(false);
    }
    let observed =
        delivery::capture_delivery_identity(&repo).map_err(crate::errors::AppError::Other)?;
    if observed.head_sha == claimed.expected_head_sha
        && observed.change_set_digest == claimed.change_set_digest {
        return Ok(false);
    }
    // Same repo/worktree and a real descendant is required. Anything else (a
    // reset, a force-push/rewrite, or a foreign worktree) is a genuine conflict
    // that must keep failing closed.
    if observed.repo_identity != claimed.repo_identity
        || observed.worktree_identity != claimed.worktree_identity
        || (observed.head_sha != claimed.expected_head_sha
            && !delivery_is_forward_advance(&cwd, &claimed.expected_head_sha, &observed.head_sha)?)
    {
        return Ok(false);
    }

    // Actor race guard: if the durable run already advanced to the observed head
    // (the agent's concurrent redelivery concluded the same revision), or the
    // lease is no longer ours (a newer claim epoch owns the run), yield instead
    // of writing a second conclusion. Exactly one actor concludes.
    let current_state: Option<(String, String, Option<String>, i64)> = sqlx::query_as(
        "SELECT expected_head_sha, change_set_digest, lease_owner, claim_epoch FROM delivery_runs WHERE id=?",
    )
    .bind(&claimed.run_id)
    .fetch_optional(db)
    .await?;
    if let Some((durable_head, durable_digest, lease_owner, claim_epoch)) = current_state {
        if (durable_head == observed.head_sha && durable_digest == observed.change_set_digest)
            || lease_owner.as_deref() != Some(process.instance_id.as_str())
            || claim_epoch != claimed.claim_epoch
        {
            return Ok(false);
        }
    }

    let prepared = PreparedDurableRun {
        id: claimed.run_id.clone(),
        process: process.clone(),
        claim_epoch: claimed.claim_epoch,
        objective_id: claimed.objective_id.clone(),
        workspace_path: cwd.clone(),
        worktree_identity: claimed.worktree_identity.clone(),
        repo_identity: claimed.repo_identity.clone(),
        change_set_digest: claimed.change_set_digest.clone(),
        expected_head_sha: claimed.expected_head_sha.clone(),
        head_branch: claimed.head_branch.clone(),
    };
    let Some(revision) = build_delivery_identity_revision(
        &prepared,
        &observed.repo_identity,
        &observed.worktree_identity,
        &observed.head_sha,
        &observed.change_set_digest,
    )?
    else {
        return Ok(false);
    };
    let observation = DeliveryObservation {
        head_branch: claimed.head_branch.clone(),
        stage: "takeover_identity_revision".into(),
        status: claimed.status.clone(),
        wait_class: None,
        next_action: Some("deliver".into()),
        reached_ceiling: claimed.reached_ceiling.clone(),
        expected_head_sha: observed.head_sha.clone(),
        canonical_pr_number: claimed.canonical_pr_number,
        canonical_pr_url: claimed.canonical_pr_url.clone(),
        // A pre-existing PR may still point at the pre-merge head until the
        // normal push rung runs. Do not pretend the advance is already remote.
        canonical_head_sha: None,
        failure_signature: None,
        core_input: None,
        identity_revision: Some(revision),
    };
    let recorded = delivery_run::record_delivery_observation(
        db,
        &claimed.run_id,
        process,
        claimed.claim_epoch,
        &observation,
        chrono::Utc::now().timestamp_millis(),
        DELIVERY_LEASE_TTL_MS,
    )
    .await;
    let recorded = match recorded {
        Ok(recorded) => recorded,
        Err(error) => {
            // The fenced write can lose to a newer owner (lease stolen or a
            // newer claim epoch) between the pre-check and the write. That is a
            // yield, not a conflict: re-read ownership and, if another actor now
            // owns the run, let it conclude. Only a genuine write failure that
            // leaves us the owner propagates.
            let current_state: Option<(String, Option<String>, i64)> = sqlx::query_as(
                "SELECT expected_head_sha, lease_owner, claim_epoch FROM delivery_runs WHERE id=?",
            )
            .bind(&claimed.run_id)
            .fetch_optional(db)
            .await?;
            let yielded = current_state.is_some_and(|(head, owner, epoch)| {
                head == observed.head_sha
                    || owner.as_deref() != Some(process.instance_id.as_str())
                    || epoch != claimed.claim_epoch
            });
            if yielded {
                return Ok(false);
            }
            return Err(error);
        }
    };
    if !recorded {
        // The fenced write lost to a newer owner; yield to it.
        return Ok(false);
    }
    claimed.expected_head_sha = observed.head_sha;
    claimed.change_set_digest = observed.change_set_digest;
    claimed.stage = "takeover_identity_revision".into();
    claimed.failure_signature = None;
    claimed.stage_attempt = 0;
    Ok(true)
}

async fn reconcile_receipted_branch_update_head<R: delivery::DeliveryRemote>(
    db: &sqlx::SqlitePool,
    claimed: &mut delivery_run::ClaimedRecovery,
    process: &ProcessIdentity,
    remote: Option<&R>,
) -> Result<()> {
    let Some(intent) = sqlx::query_as::<_, delivery_run::DeliveryMutationIntent>(
        "SELECT intent_id, run_id, claim_epoch, rung, operation_key, status,
                process_instance, evidence_json, started_at, updated_at
         FROM delivery_mutation_intents
         WHERE run_id=? AND rung='provider_pr_branch_update'
           AND status IN ('committed','reconciled_committed')
         ORDER BY started_at DESC, intent_id DESC LIMIT 1",
    )
    .bind(&claimed.run_id)
    .fetch_optional(db)
    .await?
    else {
        return Ok(());
    };
    if intent.status == "reconciled_committed" {
        return Ok(());
    }
    let started = started_delivery_mutation_evidence(db, &claimed.run_id, &intent.intent_id)
        .await?
        .ok_or_else(|| {
            crate::errors::AppError::Other(
                "committed branch update lacks immutable request evidence".into(),
            )
        })?;
    let started: serde_json::Value = serde_json::from_str(&started).map_err(|error| {
        crate::errors::AppError::Other(format!(
            "committed branch update has invalid request evidence: {error}"
        ))
    })?;
    let number = started
        .get("pr_number")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| {
            crate::errors::AppError::Other(
                "committed branch update request omitted its PR number".into(),
            )
        })?;
    let previous_head = started
        .get("expected_head")
        .and_then(serde_json::Value::as_str)
        .filter(|head| !head.is_empty())
        .ok_or_else(|| {
            crate::errors::AppError::Other(
                "committed branch update request omitted its previous head".into(),
            )
        })?;
    let number_text = number.to_string();
    let expected_key = delivery::external_operation_key(
        "provider_pr_branch_update",
        &[&number_text, previous_head],
    );
    if expected_key != intent.operation_key || claimed.canonical_pr_number != Some(number as i64) {
        return Err(crate::errors::AppError::Other(
            "committed branch update does not extend this durable run identity".into(),
        ));
    }
    let result: serde_json::Value = intent
        .evidence_json
        .as_deref()
        .and_then(|value| serde_json::from_str(value).ok())
        .ok_or_else(|| {
            crate::errors::AppError::Other(
                "committed branch update lacks exact result evidence".into(),
            )
        })?;
    let result_value = result
        .get("committed_result")
        .filter(|value| !value.is_null())
        .unwrap_or(&result);
    let next_head = result_value
        .get("head")
        .and_then(serde_json::Value::as_str)
        .filter(|head| !head.is_empty())
        .ok_or_else(|| {
            crate::errors::AppError::Other(
                "committed branch update result omitted its exact new head".into(),
            )
        })?;
    if claimed.expected_head_sha != previous_head && claimed.expected_head_sha != next_head {
        return Err(crate::errors::AppError::Other(
            "committed branch update does not extend this durable run identity".into(),
        ));
    }
    let cwd = std::path::PathBuf::from(&claimed.workspace_path);
    let (repo, _) = delivery::resolve_delivery_repo(
        &cwd,
        Some(&claimed.base_branch),
        Some(&claimed.head_branch),
    )
    .map_err(crate::errors::AppError::Other)?;
    let current =
        delivery::capture_delivery_identity(&repo).map_err(crate::errors::AppError::Other)?;
    if claimed.expected_head_sha == next_head && current.head_sha == next_head {
        let git_repo = git2::Repository::open(&cwd).map_err(|error| {
            crate::errors::AppError::Other(format!(
                "cannot inspect settled branch-update status: {error}"
            ))
        })?;
        if current.repo_identity != claimed.repo_identity
            || current.worktree_identity != claimed.worktree_identity
            || !git_repo
                .statuses(None)
                .map_err(|error| {
                    crate::errors::AppError::Other(format!(
                        "cannot inspect settled branch-update worktree: {error}"
                    ))
                })?
                .is_empty()
        {
            return Err(crate::errors::AppError::Other(
                "settled branch-update identity has unreceipted local changes".into(),
            ));
        }
    }
    let remote = remote.ok_or_else(|| {
        crate::errors::AppError::Other(
            "committed branch update has no read-only provider observer".into(),
        )
    })?;
    let merge_observation = remote
        .observe_merge(number, next_head)
        .await
        .map_err(crate::errors::AppError::Other)?;
    match &merge_observation {
        MergeObservation::OpenSameHead { .. } | MergeObservation::Merged { .. } => {}
        MergeObservation::HeadChanged { actual_head } => {
            return Err(crate::errors::AppError::Other(
                format!(
                    "committed branch update PR moved to foreign head {actual_head}; no local ref was advanced"
                ),
            ))
        }
        MergeObservation::ClosedUnmerged | MergeObservation::Unsupported => {
            return Err(crate::errors::AppError::Other(
                "committed branch update is not currently visible as the same-head PR or exact merge"
                    .into(),
            ))
        }
    }
    let previous_oid = git2::Oid::from_str(previous_head).map_err(|error| {
        crate::errors::AppError::Other(format!("invalid branch-update parent SHA: {error}"))
    })?;
    let next_oid = git2::Oid::from_str(next_head).map_err(|error| {
        crate::errors::AppError::Other(format!("invalid branch-update result SHA: {error}"))
    })?;
    if current.repo_identity != claimed.repo_identity
        || current.worktree_identity != claimed.worktree_identity
        || (current.head_sha != previous_head && current.head_sha != next_head)
        || (current.head_sha == previous_head
            && current.change_set_digest != claimed.change_set_digest)
    {
        return Err(crate::errors::AppError::Other(
            "local workspace no longer matches the receipted branch-update old/new identity".into(),
        ));
    }
    let observed = if current.head_sha == previous_head {
        let temporary_ref = delivery::fetch_updated_pr_head_for_operation(
            &repo,
            next_head,
            &intent.operation_key,
            Some(number),
        )
        .map_err(crate::errors::AppError::Other)?;
        let request = delivery::BranchUpdateMaterialization {
            pr_number: number,
            cwd: cwd.clone(),
            default_branch: claimed.base_branch.clone(),
            head_branch: claimed.head_branch.clone(),
            previous_identity: current.clone(),
            next_head_sha: next_head.to_string(),
            fetched_ref: temporary_ref.clone(),
        };
        let materialized = delivery_run::with_receipted_branch_update_cas(
            db,
            &claimed.run_id,
            process,
            claimed.claim_epoch,
            &intent.intent_id,
            &intent.operation_key,
            chrono::Utc::now().timestamp_millis(),
            || delivery::materialize_fetched_branch_update(&request),
        )
        .await;
        delivery::clear_delivery_operation_ref(&repo, &temporary_ref);
        materialized?
    } else {
        let git_repo = git2::Repository::open(&cwd).map_err(|error| {
            crate::errors::AppError::Other(format!(
                "cannot inspect materialized branch-update graph: {error}"
            ))
        })?;
        if !git_repo
            .statuses(None)
            .map_err(|error| {
                crate::errors::AppError::Other(format!(
                    "cannot inspect materialized branch-update status: {error}"
                ))
            })?
            .is_empty()
        {
            return Err(crate::errors::AppError::Other(
                "materialized branch-update head has unreceipted index/worktree changes".into(),
            ));
        }
        if !git_repo
            .graph_descendant_of(next_oid, previous_oid)
            .map_err(|error| {
                crate::errors::AppError::Other(format!(
                    "cannot compare materialized branch-update ancestry: {error}"
                ))
            })?
        {
            return Err(crate::errors::AppError::Other(
                "committed branch update result is not a descendant of its exact prior head".into(),
            ));
        }
        current
    };
    if claimed.expected_head_sha != next_head {
        let prepared = PreparedDurableRun {
            id: claimed.run_id.clone(),
            process: process.clone(),
            claim_epoch: claimed.claim_epoch,
            objective_id: claimed.objective_id.clone(),
            workspace_path: cwd,
            worktree_identity: claimed.worktree_identity.clone(),
            repo_identity: claimed.repo_identity.clone(),
            change_set_digest: claimed.change_set_digest.clone(),
            expected_head_sha: claimed.expected_head_sha.clone(),
            head_branch: claimed.head_branch.clone(),
        };
        let revision = build_delivery_identity_revision(
            &prepared,
            &observed.repo_identity,
            &observed.worktree_identity,
            &observed.head_sha,
            &observed.change_set_digest,
        )?
        .ok_or_else(|| {
            crate::errors::AppError::Other(
                "committed branch update did not advance the durable delivery head".into(),
            )
        })?;
        let observation = DeliveryObservation {
            head_branch: claimed.head_branch.clone(),
            stage: "branch_update_reconciliation".into(),
            status: claimed.status.clone(),
            wait_class: claimed.wait_class.clone(),
            next_action: claimed.next_action.clone(),
            reached_ceiling: "pr_open".into(),
            expected_head_sha: observed.head_sha.clone(),
            canonical_pr_number: claimed.canonical_pr_number,
            canonical_pr_url: claimed.canonical_pr_url.clone(),
            canonical_head_sha: Some(observed.head_sha.clone()),
            failure_signature: None,
            core_input: None,
            identity_revision: Some(revision),
        };
        delivery_run::record_delivery_observation(
            db,
            &claimed.run_id,
            process,
            claimed.claim_epoch,
            &observation,
            chrono::Utc::now().timestamp_millis(),
            DELIVERY_LEASE_TTL_MS,
        )
        .await?;
        claimed.expected_head_sha = observed.head_sha;
        claimed.change_set_digest = observed.change_set_digest;
        claimed.canonical_head_sha = Some(claimed.expected_head_sha.clone());
        claimed.reached_ceiling = "pr_open".into();
        claimed.stage = "branch_update_reconciliation".into();
        claimed.failure_signature = None;
        claimed.stage_attempt = 0;
    }
    let confirmation = match merge_observation {
        MergeObservation::Merged { merge_sha } => json!({
            "confirmation": "merge_observed",
            "pr_number": number,
            "merge_sha": merge_sha,
        }),
        MergeObservation::OpenSameHead { .. } => json!({
            "confirmation": "auto_merge_observed",
            "pr_number": number,
            "head_sha": next_head,
        }),
        _ => unreachable!("non-positive branch-update observation returned above"),
    };
    let evidence = json!({
        "rung": intent.rung,
        "operation_key": intent.operation_key,
        "observation": confirmation,
        "committed_result": result_value,
    })
    .to_string();
    if !delivery_run::mark_delivery_mutation_intent_reconciled_committed(
        db,
        &intent.intent_id,
        process,
        claimed.claim_epoch,
        Some(&evidence),
        chrono::Utc::now().timestamp_millis(),
    )
    .await?
    {
        return Err(crate::errors::AppError::Other(
            "committed branch-update receipt lost its takeover epoch before settlement".into(),
        ));
    }
    Ok(())
}

async fn reconcile_receipted_local_commit_head(
    db: &sqlx::SqlitePool,
    claimed: &mut delivery_run::ClaimedRecovery,
    process: &ProcessIdentity,
) -> Result<Option<String>> {
    let persisted = DeliveryIdentitySnapshot {
        repo_identity: claimed.repo_identity.clone(),
        worktree_identity: claimed.worktree_identity.clone(),
        head_sha: claimed.expected_head_sha.clone(),
        change_set_digest: claimed.change_set_digest.clone(),
    };
    let cwd = std::path::PathBuf::from(&claimed.workspace_path);
    let (repo, _) = delivery::resolve_delivery_repo(
        &cwd,
        Some(&claimed.base_branch),
        Some(&claimed.head_branch),
    )
    .map_err(crate::errors::AppError::Other)?;
    let mut current =
        delivery::capture_delivery_identity(&repo).map_err(crate::errors::AppError::Other)?;
    let Some(intent) = sqlx::query_as::<_, delivery_run::DeliveryMutationIntent>(
        "SELECT intent_id, run_id, claim_epoch, rung, operation_key, status,
                process_instance, evidence_json, started_at, updated_at
         FROM delivery_mutation_intents
         WHERE run_id=? AND rung='git_local_commit'
           AND status IN ('started','unknown','committed','reconciled_committed')
         ORDER BY started_at DESC, intent_id DESC LIMIT 1",
    )
    .bind(&claimed.run_id)
    .fetch_optional(db)
    .await?
    else {
        return Ok(None);
    };
    let started = started_delivery_mutation_evidence(db, &claimed.run_id, &intent.intent_id)
        .await?
        .ok_or_else(|| {
            crate::errors::AppError::Other(
                "local commit intent lacks its immutable write-ahead evidence".into(),
            )
        })?;
    let evidence: LocalCommitIntentEvidence = serde_json::from_str(&started).map_err(|error| {
        crate::errors::AppError::Other(format!(
            "local commit intent has invalid write-ahead evidence: {error}"
        ))
    })?;
    if evidence.operation_key() != intent.operation_key {
        return Err(crate::errors::AppError::Other(
            "local commit intent operation key does not match its write-ahead evidence".into(),
        ));
    }
    // The durable head already includes this receipt. New checkout edits are
    // a separate delivery revision, not another parent-to-child recovery.
    if current.head_sha == persisted.head_sha
        && evidence.expected_head_sha == persisted.head_sha
        && current.repo_identity == persisted.repo_identity
        && current.worktree_identity == persisted.worktree_identity
        && current.change_set_digest != persisted.change_set_digest
    {
        let previous = DeliveryIdentitySnapshot {
            repo_identity: evidence.repo_identity.clone(),
            worktree_identity: evidence.worktree_identity.clone(),
            head_sha: evidence.previous_head_sha.clone(),
            change_set_digest: evidence.previous_change_set_digest.clone(),
        };
        delivery::observe_receipted_local_commit(
            &cwd, Some(&claimed.base_branch), &claimed.head_branch, &previous, &evidence,
        ).map_err(crate::errors::AppError::Other)?;
        return Ok(None);
    }
    if current.head_sha == persisted.head_sha && evidence.expected_head_sha != persisted.head_sha {
        current = delivery_run::with_receipted_local_commit_cas(
            db,
            &claimed.run_id,
            process,
            claimed.claim_epoch,
            &intent.intent_id,
            &intent.operation_key,
            chrono::Utc::now().timestamp_millis(),
            || {
                delivery::materialize_receipted_local_commit(
                    &cwd,
                    Some(&claimed.base_branch),
                    &claimed.head_branch,
                    &persisted,
                    &evidence,
                )
            },
        )
        .await?;
    }
    if current == persisted {
        if evidence.expected_head_sha != current.head_sha
            || evidence.repo_identity != current.repo_identity
            || evidence.worktree_identity != current.worktree_identity
        {
            return Ok(None);
        }
        let revision_parent = sqlx::query_scalar::<_, String>(
            "SELECT previous_expected_head_sha
             FROM delivery_identity_revisions
             WHERE run_id=? AND objective_id=?
               AND repo_identity=? AND worktree_identity=?
               AND previous_expected_head_sha=?
               AND next_expected_head_sha=? AND next_change_set_digest=?
             ORDER BY created_at DESC, receipt_id DESC LIMIT 1",
        )
        .bind(&claimed.run_id)
        .bind(&claimed.objective_id)
        .bind(&current.repo_identity)
        .bind(&current.worktree_identity)
        .bind(&evidence.previous_head_sha)
        .bind(&current.head_sha)
        .bind(&current.change_set_digest)
        .fetch_optional(db)
        .await?;
        if revision_parent.as_deref() != Some(evidence.previous_head_sha.as_str()) {
            return Ok(None);
        }
        // Once the durable canonical head has advanced to the child, a later
        // remote regression to the parent is no longer ours to overwrite.
        if claimed.canonical_head_sha.as_deref() == Some(current.head_sha.as_str()) {
            return Ok(None);
        }
        return Ok(revision_parent);
    }
    let observed = delivery::observe_receipted_local_commit(
        &cwd,
        Some(&claimed.base_branch),
        &claimed.head_branch,
        &persisted,
        &evidence,
    )
    .map_err(crate::errors::AppError::Other)?;
    let prepared = PreparedDurableRun {
        id: claimed.run_id.clone(),
        process: process.clone(),
        claim_epoch: claimed.claim_epoch,
        objective_id: claimed.objective_id.clone(),
        workspace_path: cwd,
        worktree_identity: claimed.worktree_identity.clone(),
        repo_identity: claimed.repo_identity.clone(),
        change_set_digest: claimed.change_set_digest.clone(),
        expected_head_sha: claimed.expected_head_sha.clone(),
        head_branch: claimed.head_branch.clone(),
    };
    let revision = build_delivery_identity_revision(
        &prepared,
        &observed.repo_identity,
        &observed.worktree_identity,
        &observed.head_sha,
        &observed.change_set_digest,
    )?
    .ok_or_else(|| {
        crate::errors::AppError::Other(
            "local commit receipt did not advance the durable head".into(),
        )
    })?;
    let observation = DeliveryObservation {
        head_branch: claimed.head_branch.clone(),
        stage: "local_commit_reconciliation".into(),
        status: claimed.status.clone(),
        wait_class: claimed.wait_class.clone(),
        next_action: claimed.next_action.clone(),
        reached_ceiling: "committed".into(),
        expected_head_sha: observed.head_sha.clone(),
        canonical_pr_number: claimed.canonical_pr_number,
        canonical_pr_url: claimed.canonical_pr_url.clone(),
        // A pre-existing PR may still point at the previous head until the
        // normal push rung runs. Preserve that durable observation instead of
        // pretending the local commit is already remote.
        canonical_head_sha: None,
        failure_signature: None,
        core_input: None,
        identity_revision: Some(revision),
    };
    delivery_run::record_delivery_observation(
        db,
        &claimed.run_id,
        process,
        claimed.claim_epoch,
        &observation,
        chrono::Utc::now().timestamp_millis(),
        DELIVERY_LEASE_TTL_MS,
    )
    .await?;
    claimed.expected_head_sha = observed.head_sha;
    claimed.change_set_digest = observed.change_set_digest;
    claimed.reached_ceiling = "committed".into();
    claimed.stage = "local_commit_reconciliation".into();
    claimed.failure_signature = None;
    claimed.stage_attempt = 0;
    Ok(Some(persisted.head_sha))
}

/// Resume an expired recoverable wait after startup. The durable lease was
/// claimed before this function is called; only already-authorized autonomous
/// waits are eligible. `deliver` begins with local/remote reconciliation and is
/// idempotent against the canonical PR/head receipts.
pub(crate) async fn resume_claimed_delivery(
    db: sqlx::SqlitePool,
    settings: crate::config::settings::Settings,
    claimed: delivery_run::ClaimedRecovery,
    process: ProcessIdentity,
) -> Result<()> {
    let cwd = std::path::PathBuf::from(&claimed.workspace_path);
    let remote = delivery::try_resolve_delivery_remote(&cwd, &settings)?;
    resume_claimed_delivery_with_remote(db, settings, claimed, process, remote.as_ref(), None, None)
        .await
}

struct ObservedMergedPr {
    number: i64,
    url: String,
    head: String,
    merge_sha: String,
}

#[async_trait::async_trait]
impl crate::agent::execution_workspace::CanonicalPrObserver for ObservedMergedPr {
    async fn observe(&self, _repo: &std::path::Path, number: i64, url: &str, head: &str)
        -> anyhow::Result<crate::agent::execution_workspace::CanonicalPrState> {
        use crate::agent::execution_workspace::CanonicalPrState;
        Ok(if number == self.number && url == self.url && head == self.head {
            CanonicalPrState::Merged { merge_sha: self.merge_sha.clone() }
        } else {
            CanonicalPrState::Unknown("different canonical PR".into())
        })
    }
}

async fn resume_claimed_delivery_with_remote<R: delivery::DeliveryRemote>(
    db: sqlx::SqlitePool,
    settings: crate::config::settings::Settings,
    mut claimed: delivery_run::ClaimedRecovery,
    process: ProcessIdentity,
    remote: Option<&R>,
    pause_after_identity_revision: Option<&std::path::Path>,
    pause_after_committed_mutation: Option<(&str, &std::path::Path)>,
) -> Result<()> {
    if !should_resume_claimed_delivery(&claimed) {
        return Ok(());
    }
    // CF-TRUTH-R7/R8/R9: remote truth precedes every local replay check.
    // Observing a merge grants settlement authority, never mutation authority.
    if let Some(number) = claimed.canonical_pr_number {
        // M114b/R2: a canonical PR that already reached a conclusion (merged,
        // or closed without merge) must never be re-observed. Field evidence:
        // #680/#704/#710 belonged to objectives waiting for the user
        // (`waiting_core_input` / `agent_action_required`), which the cleanup
        // reconcile set did not cover, so this supervisor re-claimed them every
        // 15s and re-ran `gh pr view` four times a minute, forever.
        let concluded = crate::agent::execution_workspace::pr_observation_concluded(
            &db,
            &claimed.run_id,
        )
        .await
        .map_err(|error| crate::errors::AppError::Other(error.to_string()))?;
        if concluded {
            delivery_run::release_delivery_lease(&db, &claimed.run_id, &process, claimed.claim_epoch,
                chrono::Utc::now().timestamp_millis(), "canonical_pr_observation_concluded").await?;
            return Ok(());
        }
        // M118/R3: the persisted expected head is a perfectly good known head
        // for asking "was this merged?". Requiring `canonical_head_sha` here
        // demoted a real merge to `Unsupported`, which fell into the `unknown`
        // retry arm and left the session silently active (PR #743 shape).
        let known_head = claimed
            .canonical_head_sha
            .as_deref()
            .filter(|head| !head.is_empty())
            .unwrap_or(claimed.expected_head_sha.as_str());
        let observed = match remote {
            Some(remote) if !known_head.is_empty() => {
                remote.observe_merge(number as u64, known_head).await
            }
            _ => Ok(delivery::MergeObservation::Unsupported),
        };
        match observed {
            Ok(delivery::MergeObservation::Merged { merge_sha }) if !merge_sha.trim().is_empty() => {
                crate::agent::execution_workspace::record_supervisor_pr_observation(
                    &db, &claimed.run_id, "merged", true,
                )
                .await
                .map_err(|error| crate::errors::AppError::Other(error.to_string()))?;
                delivery_run::release_delivery_lease(&db, &claimed.run_id, &process, claimed.claim_epoch,
                    chrono::Utc::now().timestamp_millis(), "canonical_pr_observed_before_takeover").await?;
                crate::agent::execution_workspace::reconcile_parked_delivery_progress(
                    &db, &ObservedMergedPr { number, url: claimed.canonical_pr_url.clone().unwrap_or_default(), head: claimed.canonical_head_sha.clone().unwrap_or_default(), merge_sha }, &process.instance_id,
                ).await.map_err(|error| crate::errors::AppError::Other(error.to_string()))?;
                return Ok(());
            }
            Ok(delivery::MergeObservation::ClosedUnmerged) => {
                // Closed without merge is a conclusion: nothing can change it
                // by asking again, and the next pass must not re-observe.
                crate::agent::execution_workspace::record_supervisor_pr_observation(
                    &db, &claimed.run_id, "closed", true,
                )
                .await
                .map_err(|error| crate::errors::AppError::Other(error.to_string()))?;
                delivery_run::release_delivery_lease(&db, &claimed.run_id, &process, claimed.claim_epoch,
                    chrono::Utc::now().timestamp_millis(), "canonical_pr_observation_concluded").await?;
                return Ok(());
            }
            Ok(delivery::MergeObservation::OpenSameHead { .. }) => {
                crate::agent::execution_workspace::record_supervisor_pr_observation(
                    &db, &claimed.run_id, "open", false,
                )
                .await
                .map_err(|error| crate::errors::AppError::Other(error.to_string()))?;
            }
            Ok(delivery::MergeObservation::HeadChanged { actual_head })
                if remote.is_some_and(|remote| remote.head_is_explained(&claimed.expected_head_sha, &actual_head)) => {
                    crate::agent::execution_workspace::record_supervisor_pr_observation(
                        &db, &claimed.run_id, "open", false,
                    )
                    .await
                    .map_err(|error| crate::errors::AppError::Other(error.to_string()))?;
            }
            Ok(delivery::MergeObservation::HeadChanged { actual_head }) => {
                // M118/R3: a positively observed head the delivery cannot
                // explain is not an offline provider. Retrying it as `unknown`
                // forever is what left session b48cc1e5 active with no events
                // for 20 minutes. Give it an explicit bounded terminal answer:
                // merged runs settle by their merge, and everything else parks
                // with a named reason after the identical-failure bound.
                tracing::warn!(
                    run_id = %claimed.run_id,
                    observed_head = %actual_head,
                    expected_head = %claimed.expected_head_sha,
                    "recovery supervisor: canonical PR head is not this delivery's; ending the silent retry"
                );
                record_or_park_local_takeover_identity_conflict(&db, &claimed, &process).await?;
                return Ok(());
            }
            _ => {
                // No identity failure may be inferred from an offline/unknown
                // provider. Release the claim without rewriting progress, but
                // do remember the answer so the next claim backs off instead of
                // re-asking every poll.
                crate::agent::execution_workspace::record_supervisor_pr_observation(
                    &db, &claimed.run_id, "unknown", false,
                )
                .await
                .map_err(|error| crate::errors::AppError::Other(error.to_string()))?;
                delivery_run::release_delivery_lease(&db, &claimed.run_id, &process, claimed.claim_epoch,
                    chrono::Utc::now().timestamp_millis(), "canonical_pr_observed_before_takeover").await?;
                return Ok(());
            }
        }
    }
    let receipted_parent_head =
        match reconcile_receipted_local_commit_head(&db, &mut claimed, &process).await {
            Ok(parent) => parent,
            Err(error) => {
                tracing::warn!(
                    run_id = %claimed.run_id,
                    claim_epoch = claimed.claim_epoch,
                    %error,
                    "delivery local-commit receipt could not prove the observed identity"
                );
                record_or_park_local_takeover_identity_conflict(&db, &claimed, &process).await?;
                return Ok(());
            }
        };
    // The base branch moving mid-delivery is exactly the action the system
    // asked for: the agent merges the latest base into the same managed branch
    // and redelivers. The managed HEAD therefore advances (a merge commit, or
    // the agent's own commits on top) while the durable expected head still
    // names the pre-merge commit. That is an identity revision, not a conflict.
    // Reconcile it before the read-only takeover observes the workspace, so a
    // legitimate advance across a moved base never parks the run as
    // `delivery_identity_conflict`. Genuine conflicts (rewrite, branch switch,
    // foreign commit, canonical PR mismatch) are not reconciled here and still
    // fail closed below.
    if let Err(error) =
        reconcile_claimed_forward_advance_identity(&db, &mut claimed, &process).await
    {
        tracing::warn!(
            run_id = %claimed.run_id,
            claim_epoch = claimed.claim_epoch,
            %error,
            "delivery takeover could not reconcile a forward advance; remaining observe-only"
        );
        record_or_park_local_takeover_identity_conflict(&db, &claimed, &process).await?;
        return Ok(());
    }
    if let Err(error) =
        reconcile_receipted_branch_update_head(&db, &mut claimed, &process, remote).await
    {
        tracing::warn!(
            run_id = %claimed.run_id,
            claim_epoch = claimed.claim_epoch,
            %error,
            "delivery branch-update receipt could not prove the observed identity"
        );
        record_or_park_local_takeover_identity_conflict(&db, &claimed, &process).await?;
        return Ok(());
    }
    let Some(requested_ceiling) = parse_ceiling(&claimed.requested_ceiling) else {
        return Err(crate::errors::AppError::Other(format!(
            "durable delivery run {} has an invalid requested ceiling",
            claimed.run_id
        )));
    };
    let cwd = std::path::PathBuf::from(&claimed.workspace_path);
    let persisted_identity = DeliveryIdentitySnapshot {
        repo_identity: claimed.repo_identity.clone(),
        worktree_identity: claimed.worktree_identity.clone(),
        head_sha: claimed.expected_head_sha.clone(),
        change_set_digest: claimed.change_set_digest.clone(),
    };
    let mut opts = DeliverOpts {
        title: claimed.pr_title_intent.clone(),
        body: claimed.pr_body_intent.clone(),
        release_urgency: None,
        requested_ceiling: Some(requested_ceiling),
        extra_excludes: settings.delivery_exclude_globs.clone(),
        expect_branch: Some(claimed.head_branch.clone()),
        expected_identity: Some(DeliveryIdentitySnapshot {
            repo_identity: claimed.repo_identity.clone(),
            worktree_identity: claimed.worktree_identity.clone(),
            head_sha: claimed.expected_head_sha.clone(),
            change_set_digest: claimed.change_set_digest.clone(),
        }),
        mutation_permit: None,
        ..DeliverOpts::default()
    };
    let mut prepared = PreparedDurableRun {
        id: claimed.run_id.clone(),
        process: process.clone(),
        claim_epoch: claimed.claim_epoch,
        objective_id: claimed.objective_id.clone(),
        workspace_path: cwd.clone(),
        worktree_identity: claimed.worktree_identity.clone(),
        repo_identity: claimed.repo_identity.clone(),
        change_set_digest: claimed.change_set_digest.clone(),
        expected_head_sha: claimed.expected_head_sha.clone(),
        head_branch: claimed.head_branch.clone(),
    };

    let mut takeover = match delivery::observe_delivery_takeover_with_receipted_parent(
        &cwd,
        Some(&claimed.base_branch),
        &claimed.head_branch,
        &persisted_identity,
        claimed.canonical_pr_number.map(|number| number as u64),
        claimed.canonical_pr_url.as_deref(),
        receipted_parent_head.as_deref(),
        remote,
    )
    .await
    {
        Ok(observation) => observation,
        Err(error) => {
            tracing::warn!(
                run_id = %claimed.run_id,
                claim_epoch = claimed.claim_epoch,
                %error,
                "delivery takeover found an unreceipted local identity; remaining observe-only"
            );
            record_or_park_local_takeover_identity_conflict(&db, &claimed, &process).await?;
            return Ok(());
        }
    };

    let release_db_intent_seen = match reconcile_unresolved_delivery_mutation_intents(
        &db,
        &claimed,
        &process,
        remote,
        &mut takeover,
    )
    .await
    {
        Ok(seen) => seen,
        Err(error) => {
            let failure = DeliveryObservation {
                head_branch: claimed.head_branch.clone(),
                stage: "takeover_mutation_reconciliation".into(),
                status: "waiting".into(),
                wait_class: Some("external_state_uncertain".into()),
                next_action: Some("observe_only_reconcile".into()),
                reached_ceiling: claimed.reached_ceiling.clone(),
                expected_head_sha: claimed.expected_head_sha.clone(),
                canonical_pr_number: claimed.canonical_pr_number,
                canonical_pr_url: claimed.canonical_pr_url.clone(),
                canonical_head_sha: claimed.canonical_head_sha.clone(),
                failure_signature: Some(format!("mutation_intent_reconciliation:{error}")),
                core_input: None,
                identity_revision: None,
            };
            let _ = delivery_run::record_delivery_observation(
                &db,
                &claimed.run_id,
                &process,
                claimed.claim_epoch,
                &failure,
                chrono::Utc::now().timestamp_millis(),
                DELIVERY_LEASE_TTL_MS,
            )
            .await;
            return Err(crate::errors::AppError::Other(format!(
                "delivery takeover remains observe-only: {error}"
            )));
        }
    };

    if let Err(error) = delivery::reconcile_local_release_intent(
        &cwd,
        Some(&claimed.base_branch),
        &claimed.head_branch,
        &claimed.expected_head_sha,
        !release_db_intent_seen,
        remote,
    )
    .await
    {
        let failure = DeliveryObservation {
            head_branch: claimed.head_branch.clone(),
            stage: "takeover_release_reconciliation".into(),
            status: "platform_incident".into(),
            wait_class: Some("external_state_uncertain".into()),
            next_action: Some("observe_only_reconcile".into()),
            reached_ceiling: claimed.reached_ceiling.clone(),
            expected_head_sha: claimed.expected_head_sha.clone(),
            canonical_pr_number: claimed.canonical_pr_number,
            canonical_pr_url: claimed.canonical_pr_url.clone(),
            canonical_head_sha: claimed.canonical_head_sha.clone(),
            failure_signature: Some(format!("release_intent_reconciliation:{error}")),
            core_input: None,
            identity_revision: None,
        };
        let _ = delivery_run::record_delivery_observation(
            &db,
            &claimed.run_id,
            &process,
            claimed.claim_epoch,
            &failure,
            chrono::Utc::now().timestamp_millis(),
            DELIVERY_LEASE_TTL_MS,
        )
        .await;
        return Err(crate::errors::AppError::Other(format!(
            "delivery takeover remains observe-only: {error}"
        )));
    }

    let identity_revision = build_delivery_identity_revision(
        &prepared,
        &takeover.identity.repo_identity,
        &takeover.identity.worktree_identity,
        &takeover.identity.head_sha,
        &takeover.identity.change_set_digest,
    )?;
    let canonical_head_sha = takeover
        .canonical_head_sha
        .clone()
        .filter(|head| head == &takeover.identity.head_sha);
    let reconciled_observation = DeliveryObservation {
        head_branch: claimed.head_branch.clone(),
        stage: claimed.stage.clone(),
        status: claimed.status.clone(),
        wait_class: claimed.wait_class.clone(),
        next_action: claimed.next_action.clone(),
        reached_ceiling: claimed.reached_ceiling.clone(),
        expected_head_sha: takeover.identity.head_sha.clone(),
        canonical_pr_number: takeover.canonical_pr_number.map(|number| number as i64),
        canonical_pr_url: takeover.canonical_pr_url.clone(),
        canonical_head_sha,
        failure_signature: claimed.failure_signature.clone(),
        core_input: None,
        identity_revision: identity_revision.clone(),
    };
    delivery_run::record_delivery_observation(
        &db,
        &claimed.run_id,
        &process,
        claimed.claim_epoch,
        &reconciled_observation,
        chrono::Utc::now().timestamp_millis(),
        DELIVERY_LEASE_TTL_MS,
    )
    .await?;
    if let Some(revision) = identity_revision {
        prepared.expected_head_sha = revision.next_expected_head_sha;
        prepared.change_set_digest = revision.next_change_set_digest;
    }
    if !delivery_run::mark_delivery_claim_reconciled(
        &db,
        &claimed.run_id,
        &process,
        claimed.claim_epoch,
        chrono::Utc::now().timestamp_millis(),
    )
    .await?
    {
        return Err(crate::errors::AppError::Other(
            "delivery takeover lost its epoch before reconciliation completed".into(),
        ));
    }
    if let Some(marker) = pause_after_identity_revision {
        let revision_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM delivery_identity_revisions WHERE run_id=?")
                .bind(&claimed.run_id)
                .fetch_one(&db)
                .await?;
        let post_commit_mutation_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM delivery_mutation_intents
             WHERE run_id=? AND rung<>'git_local_commit'",
        )
        .bind(&claimed.run_id)
        .fetch_one(&db)
        .await?;
        std::fs::write(
            marker,
            serde_json::to_vec_pretty(&serde_json::json!({
                "worker_pid": std::process::id(),
                "run_id": claimed.run_id,
                "claim_epoch": claimed.claim_epoch,
                "identity_revision_count": revision_count,
                "canonical_parent_mutation_count": post_commit_mutation_count,
                "paused_after_production_identity_revision": true,
            }))?,
        )?;
        tokio::time::sleep(std::time::Duration::from_secs(300)).await;
        return Err(crate::errors::AppError::Other(
            "delivery recovery smoke was not killed after the identity revision fault point".into(),
        ));
    }
    if claimed.status == "awaiting_completion_arbitration" {
        ObjectiveStore::new(db.clone())
            .settle_reconciled_delivery_after_takeover(
                &claimed.run_id,
                claimed.claim_epoch,
                &process.instance_id,
            )
            .await
            .map_err(|error| {
                crate::errors::AppError::Other(format!(
                    "delivery takeover could not settle its durable completion evidence: {error}"
                ))
            })?;
        return Ok(());
    }
    opts.expected_identity = Some(prepared.identity_snapshot());
    opts.mutation_permit = Some(pause_after_committed_mutation.map_or_else(
        || prepared.mutation_permit(&db),
        |(rung, marker)| {
            prepared.mutation_permit_stopping_after_commit(&db, rung, marker.to_path_buf())
        },
    ));
    loop {
        let delivery_future = delivery::deliver(
            &cwd,
            requested_ceiling,
            settings.delivery_merge_method,
            settings.delivery_ci_timeout_secs,
            &opts,
            remote,
            Some(&claimed.base_branch),
        );
        let outcome = await_delivery_with_lease_heartbeat(&db, &prepared, delivery_future).await?;
        persist_durable_outcome(&db, &mut prepared, &outcome).await?;
        opts.expected_identity = Some(prepared.identity_snapshot());
        if outcome.final_state != "waiting" {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(
            outcome.retry_after_ms.unwrap_or(30_000).clamp(1, 60_000),
        ))
        .await;
    }
}

pub(crate) fn should_resume_claimed_delivery(claimed: &delivery_run::ClaimedRecovery) -> bool {
    // Technical waits never need a second user decision. The explicit
    // authorization attached to the same objective is the only gate here;
    // autonomous_completion governs default business choices, not liveness.
    matches!(
        claimed.status.as_str(),
        "running"
            | "waiting"
            | "platform_incident"
            | "agent_action_required"
            | "failed_internal"
            | "awaiting_completion_arbitration"
    ) && claimed.next_action_authorized
}

/// M118/R2: the one durable "this delivery already succeeded" question, asked
/// before any head drift observed afterwards can be turned into a failure.
///
/// Field evidence (session 70c73a35, PR #742, 2026-10-18): the queue merged the
/// PR at 20:00, the remote branch then drifted/vanished, the recovery
/// supervisor re-claimed the still-`armed` run, its takeover observed a head it
/// could not explain, and after `MAX_IDENTICAL_TAKEOVER_FAILURES` identical
/// attempts the objective that had already shipped was displayed as "failed".
/// Merge is a conclusion: head drift after it is history, never a failure.
async fn delivery_run_settled_by_merge(
    db: &sqlx::SqlitePool,
    claimed: &delivery_run::ClaimedRecovery,
) -> bool {
    if matches!(
        claimed.reached_ceiling.as_str(),
        "merged" | "release_triggered" | "deployment_succeeded" | "live_verified"
    ) {
        return true;
    }
    if crate::agent::execution_workspace::pr_observation_concluded(db, &claimed.run_id)
        .await
        .unwrap_or(false)
    {
        return true;
    }
    // The ceiling column can lag behind the merge itself: the queue merged a
    // PR whose run was still armed, so the durable merge receipt is the first
    // place the conclusion appears. A recorded `provider_pr_merge` receipt is
    // equally binding.
    let merge_receipts: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM delivery_mutation_intents \
         WHERE run_id=? AND rung='provider_pr_merge' \
           AND status IN ('committed','reconciled_committed')",
    )
    .bind(&claimed.run_id)
    .fetch_one(db)
    .await
    .unwrap_or(0);
    merge_receipts > 0
}

async fn record_or_park_local_takeover_identity_conflict(
    db: &sqlx::SqlitePool,
    claimed: &delivery_run::ClaimedRecovery,
    process: &ProcessIdentity,
) -> Result<()> {
    // M118/R2: settle by the merge result instead of re-litigating it. This is
    // deliberately the first thing this function asks: every caller reaches it
    // with an observed head it could not explain, and a merged run explains
    // itself through its merge, not through its branch head.
    if delivery_run_settled_by_merge(db, claimed).await {
        delivery_run::release_delivery_lease(
            db,
            &claimed.run_id,
            process,
            claimed.claim_epoch,
            chrono::Utc::now().timestamp_millis(),
            "delivery_settled_by_merge",
        )
        .await?;
        return Ok(());
    }
    let mut failure = local_takeover_identity_conflict_observation(claimed);
    // A PR number alone is not merge evidence. Genuine foreign identities
    // retain the original bounded fail-closed path until merge is confirmed.
    if !matches!(claimed.reached_ceiling.as_str(),
        "merged" | "release_triggered" | "deployment_succeeded" | "live_verified") {
        failure.status = "platform_incident".into();
        let signature = failure.failure_signature.as_deref().ok_or_else(|| {
            crate::errors::AppError::Other("delivery identity conflict has no signature".into())
        })?;
        let attempt = delivery_run::next_delivery_failure_attempt(
            db, &claimed.run_id, process, claimed.claim_epoch, signature,
            chrono::Utc::now().timestamp_millis(),
        ).await?;
        if attempt >= delivery_run::MAX_IDENTICAL_TAKEOVER_FAILURES {
            ObjectiveStore::new(db.clone())
                .park_delivery_identity_incident_after_takeover(
                    &claimed.objective_id, &claimed.run_id, process,
                    claimed.claim_epoch, signature, attempt,
                ).await.map_err(|error| crate::errors::AppError::Other(error.to_string()))?;
            return Ok(());
        }
    }
    // A replay failure cannot establish a platform failure for a canonical PR.
    // Keep mutation fenced; the independent observer settles remote progress.
    delivery_run::record_delivery_observation(
        db,
        &claimed.run_id,
        process,
        claimed.claim_epoch,
        &failure,
        chrono::Utc::now().timestamp_millis(),
        DELIVERY_LEASE_TTL_MS,
    )
    .await?;
    Ok(())
}

pub(crate) use super::delivery_thin::{
    park_pr_observation, pr_observation_pending, pr_wait_for_display, restore_interrupted_pr_wait,
    PrObservationChange, PrObservationPhase,
};

pub(crate) fn recovery_supervisor_poll_interval() -> std::time::Duration {
    std::time::Duration::from_millis(RECOVERY_SUPERVISOR_POLL_MS)
}

/// Continuously claims expired system-owned delivery work. A tool future can
/// disappear without a process restart (cancelled task, UI teardown, panic),
/// so a startup-only sweep is insufficient. The CAS lease in
/// `plan_startup_recovery` prevents sibling processes from owning the same run.
pub(crate) fn spawn_delivery_recovery_supervisor(
    pool: sqlx::SqlitePool,
    settings: crate::config::settings::Settings,
    process: ProcessIdentity,
) {
    tauri::async_runtime::spawn(async move {
        tracing::info!(
            poll_ms = RECOVERY_SUPERVISOR_POLL_MS,
            "recovery supervisor: started"
        );
        loop {
            if let Err(error) = super::delivery_thin::observe_due(&pool).await {
                tracing::warn!(%error, "thin PR read-only observation deferred");
            }
            // Observe and settle expired canonical PRs before claiming replay
            // authority. Keep the cleanup supervisor independent as a fallback.
            if let Err(error) = crate::agent::execution_workspace::reconcile_parked_delivery_progress(
                &pool, &crate::agent::execution_workspace::RemoteCanonicalPrObserver, &process.instance_id,
            ).await {
                tracing::warn!(%error, "recovery supervisor: canonical PR observation failed; skipping takeover");
                tokio::time::sleep(recovery_supervisor_poll_interval()).await;
                continue;
            }
            let now = chrono::Utc::now().timestamp_millis();
            match delivery_run::plan_startup_recovery(&pool, &process, now, 60_000).await {
                Ok(plan) => {
                    if !plan.fail_closed_identity_missing.is_empty() {
                        tracing::warn!(
                            "recovery supervisor: left {} run(s) unclaimed because stable identity was incomplete",
                            plan.fail_closed_identity_missing.len()
                        );
                    }
                    for claimed in plan.claimed {
                        if !should_resume_claimed_delivery(&claimed) {
                            continue;
                        }
                        let recovery_db = pool.clone();
                        let recovery_settings = settings.clone();
                        let recovery_process = process.clone();
                        tauri::async_runtime::spawn(async move {
                            let run_id = claimed.run_id.clone();
                            if let Err(error) = resume_claimed_delivery(
                                recovery_db,
                                recovery_settings,
                                claimed,
                                recovery_process,
                            )
                            .await
                            {
                                tracing::warn!(
                                    "recovery supervisor: durable delivery run {run_id} could not resume: {error}"
                                );
                            }
                        });
                    }
                }
                Err(error) => tracing::warn!(
                    "recovery supervisor: lease planning failed (will retry): {error}"
                ),
            }
            tokio::time::sleep(recovery_supervisor_poll_interval()).await;
        }
    });
}

fn ceiling_label(ceiling: DeliveryCeiling) -> &'static str {
    match ceiling {
        DeliveryCeiling::Off => "off",
        DeliveryCeiling::PrOnly => "pr_only",
        DeliveryCeiling::ThroughCiGreen => "through_ci_green",
        DeliveryCeiling::ThroughMerge => "through_merge",
        DeliveryCeiling::ThroughRelease => "through_release",
    }
}

async fn durable_objective_identity(
    db: &sqlx::SqlitePool,
    ctx: &ExecCtx,
) -> Result<(String, Option<String>)> {
    if let Some(task_id) = ctx.task_id.as_deref().filter(|value| !value.is_empty()) {
        let objective_id = sqlx::query_scalar::<_, Option<String>>(
            "SELECT objective_id FROM task_runs WHERE id=?",
        )
        .bind(task_id)
        .fetch_optional(db)
        .await?
        .flatten()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            crate::errors::AppError::Other(format!(
                "deliver_changes refused task {task_id} without a unified objective identity; legacy reconciliation is required"
            ))
        })?;
        return Ok((objective_id, None));
    }
    let root_turn_id = ctx
        .root_turn_id
        .as_deref()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            crate::errors::AppError::Other(
                "deliver_changes refused external mutation without a durable objective identity"
                    .into(),
            )
        })?;
    let (objective_id, task_segment_id) = sqlx::query_as::<_, (Option<String>, Option<String>)>(
        "SELECT objective_id, task_segment_id FROM chat_turn_state WHERE root_turn_id=?",
    )
    .bind(root_turn_id)
    .fetch_optional(db)
    .await?
    .ok_or_else(|| {
        crate::errors::AppError::Other(format!(
            "deliver_changes refused unknown root turn {root_turn_id} without a durable objective identity"
        ))
    })?;
    let objective_id = objective_id
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            crate::errors::AppError::Other(format!(
                "deliver_changes refused root turn {root_turn_id} without a unified objective identity; legacy reconciliation is required"
            ))
        })?;
    Ok((objective_id, task_segment_id))
}

fn durable_run_id(source_identity: &str, repo_identity: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(source_identity.as_bytes());
    hasher.update([0]);
    hasher.update(repo_identity.as_bytes());
    format!("delivery-{:x}", hasher.finalize())
}

fn tool_output_for_outcome(outcome: &delivery::DeliveryOutcome) -> ToolOutput {
    if let Err(error) = outcome.validate_contract() {
        return ToolOutput::err(format!(
            "交付状态契约校验失败，未生成成功或阻断结论: {error}"
        ))
        .with_metadata(json!({
            "status": "error",
            "code": "delivery_contract_invalid",
            "recoverable": false,
            "recovery_class": "external_state_uncertain"
        }));
    }
    let system_owned_recovery = outcome.final_state == "blocked"
        && outcome.recoverable
        && outcome.recovery_class == delivery::RecoveryClass::AgentActionRequired;
    let report = render_report(outcome);
    let output = match outcome.final_state.as_str() {
        "waiting" => ToolOutput::waiting(report),
        "blocked" if system_owned_recovery => ToolOutput::waiting(report),
        "blocked" => ToolOutput::blocked(report),
        _ => ToolOutput::ok(report),
    };
    output.with_metadata(json!({
        "status": if system_owned_recovery { "recovering" } else { outcome.final_state.as_str() },
        "delivery_state": outcome.final_state,
        "stage": outcome.stage,
        "code": outcome.code,
        "recoverable": outcome.recoverable,
        "recovery_class": outcome.recovery_class,
        "decision_type": if outcome.recovery_class == crate::agent::delivery::RecoveryClass::CoreInputRequired { "core_input_required" } else { "system_owned" },
        "requires_user_continue": false,
        "retry_after_ms": outcome.retry_after_ms,
        "next_action": outcome.next_action,
        "requested_ceiling": outcome.requested_ceiling,
        "effective_ceiling": outcome.effective_ceiling,
        "reached_state": outcome.reached_state,
        "capability_gap": outcome.capability_gap,
        "branch": outcome.branch,
        "commit_sha": outcome.commit_sha,
        "pr_number": outcome.pr_number,
        "pr_url": outcome.pr_url,
    }))
}

async fn persist_delivery_ref(
    db: &sqlx::SqlitePool,
    session_id: &str,
    outcome: &delivery::DeliveryOutcome,
) -> Result<()> {
    let (Some(branch), Some(pr_number), Some(pr_url)) = (
        outcome.branch.as_deref(),
        outcome.pr_number,
        outcome.pr_url.as_deref(),
    ) else {
        return Ok(());
    };
    let updated_at = chrono::Utc::now().to_rfc3339();
    sqlx::query(
        "INSERT INTO session_delivery_refs
            (session_id, branch, pr_number, pr_url, commit_sha, updated_at)
         VALUES (?, ?, ?, ?, ?, ?)
         ON CONFLICT(session_id) DO UPDATE SET
            branch=excluded.branch,
            pr_number=excluded.pr_number,
            pr_url=excluded.pr_url,
            commit_sha=excluded.commit_sha,
            updated_at=excluded.updated_at",
    )
    .bind(session_id)
    .bind(branch)
    .bind(pr_number as i64)
    .bind(pr_url)
    .bind(outcome.commit_sha.as_deref())
    .bind(updated_at)
    .execute(db)
    .await?;
    Ok(())
}

/// Render a compact, model-readable report. Never `is_error` for a "blocked"
/// terminal — blocked is an informative outcome (e.g. CI red / needs a token),
/// not a tool crash; the content explains it so the model reports rather than
/// blindly retries. Split from `execute` so the attribution contract on
/// blocked outcomes stays unit-testable.
fn render_report(outcome: &delivery::DeliveryOutcome) -> String {
    let mut out = String::new();
    let system_owned_recovery = outcome.final_state == "blocked"
        && outcome.recoverable
        && outcome.recovery_class == delivery::RecoveryClass::AgentActionRequired;
    if system_owned_recovery {
        out.push_str("交付状态: recovering\n");
    } else {
        out.push_str(&format!("交付结果: {}\n", outcome.final_state));
    }
    if let Some(branch) = &outcome.branch {
        out.push_str(&format!("分支: {branch}\n"));
    }
    out.push_str(&format!(
        "请求边界: {} · 实际边界: {} · 已到达: {}\n",
        outcome.requested_ceiling, outcome.effective_ceiling, outcome.reached_state
    ));
    for s in &outcome.steps {
        let mark = match s.status.as_str() {
            "ok" => "✅",
            "skipped" => "⏭️",
            "blocked" if system_owned_recovery => "↻",
            "blocked" => "⛔",
            _ => "•",
        };
        out.push_str(&format!("  {mark} {}: {}\n", s.step, s.detail));
    }
    if let Some(url) = &outcome.pr_url {
        out.push_str(&format!("PR: {url}\n"));
    }
    out.push_str(&format!("\n{}", outcome.summary));
    if outcome.final_state == "blocked" || outcome.final_state == "waiting" {
        out.push_str(&format!("\n卡在哪一步: {}\n在等什么: {}\n谁能解开: {}\n已保留提交: {}；分支: {}；PR: {}\n",
            outcome.stage, outcome.next_action.as_deref().unwrap_or(&outcome.summary),
            if outcome.recovery_class == delivery::RecoveryClass::CoreInputRequired { "用户提供上述外部核心输入" } else { "系统恢复执行器在条件满足后续接原交付" },
            outcome.commit_sha.as_deref().unwrap_or("本次尚无提交证据"),
            outcome.branch.as_deref().unwrap_or("本次尚无分支证据"),
            outcome.pr_url.as_deref().unwrap_or("本次尚无 PR 证据")));
        out.push_str(
            "\n\n注意:本次交付没有达到请求边界；只能报告上面明确列出的已完成步骤。\
即使之后查询发现仓库出现了新的合并或发布,那也是其他执行器(并行 agent 或自动化流水线)\
完成的,不得归因为你本次的交付动作。",
        );
        if outcome.recovery_class == crate::agent::delivery::RecoveryClass::WaitRetryable {
            out.push_str(
                "\n\n这是等待中的交付状态，系统会在退避后自动核对同一 PR；用户无需回复『继续』。",
            );
        } else if outcome.recoverable {
            out.push_str(
                "\n\n这是系统负责的恢复阶段，不是用户阻断或最终总结边界。系统将执行 next_action，\
然后续接同一 PR；用户无需回复『继续』，且不得使用 --admin、force push 或删 required check。",
            );
        } else if outcome.recovery_class == crate::agent::delivery::RecoveryClass::CoreInputRequired
        {
            out.push_str(
                "\n\n系统已把无法推导的外部核心输入合并为一次请求；输入补齐后应自动续接原 run，\
不得要求用户再回复『继续』，也不得降低原交付边界。",
            );
        } else {
            out.push_str("如实报告缺失能力、实际到达层级和恢复动作即可。");
        }
    }
    out
}

fn parse_ceiling(s: &str) -> Option<DeliveryCeiling> {
    DeliveryCeiling::from_label(s)
}

/// M116-R2: the ceiling this delivery is actually authorized for.
///
/// The global configuration remains the hard maximum. A session declaration
/// narrows the default to that task's authorized ceiling; absent a declaration,
/// the standing configuration is used. Messages cannot widen global authority.
pub(crate) fn resolve_authorized_ceiling(
    configured: DeliveryCeiling,
    session: Option<DeliveryCeiling>,
) -> DeliveryCeiling {
    if configured == DeliveryCeiling::Off {
        return DeliveryCeiling::Off;
    }
    session.map(|ceiling| configured.clamp_request(ceiling)).unwrap_or(configured)
}

/// M116-R3: refuse an explicit request that exceeds the authorized ceiling.
/// Returns the user-facing explanation, or `None` when the request is inside the
/// boundary (including "no ceiling passed", which then defaults to it).
pub(crate) fn ceiling_request_refusal(
    configured: DeliveryCeiling,
    session: Option<DeliveryCeiling>,
    requested: Option<DeliveryCeiling>,
) -> Option<String> {
    let requested = requested?;
    let authorized = resolve_authorized_ceiling(configured, session);
    if requested.rank() <= authorized.rank() {
        return None;
    }
    let scope = if session.is_some() {
        "本会话已授权的交付上限"
    } else {
        "当前设置的交付上限"
    };
    Some(format!(
        "本次请求交付到 {}，高于{} {}；未执行提交、推送或 PR 操作，也没有放宽授权边界。同一任务的交付记录仍属同一条交付：请在 {} 以内重试，或用你本人的消息显式提高授权上限（例如「授权交付，ceiling: through_release」）。",
        requested.label(),
        scope,
        authorized.label(),
        authorized.label(),
    ))
}

async fn load_session_delivery_ceiling(ctx: &ExecCtx) -> Option<DeliveryCeiling> {
    let db = ctx.db.as_ref()?;
    let session_id = ctx.session_id.as_deref()?;
    crate::agent::fetch_session_delivery_ceiling(db, session_id).await
}

fn parse_release_urgency(s: &str) -> Option<ReleaseUrgency> {
    match s {
        "immediate" => Some(ReleaseUrgency::Immediate),
        "hold" => Some(ReleaseUrgency::Hold),
        _ => None,
    }
}

/// `hold` is the pipeline's one real business gate: it stops the WHOLE batch —
/// other people's merges included — and only a human can clear it with
/// `allow_guarded_batch`. So only a human may set it.
///
/// On 2026-08-05 five commits carried `Release-Urgency: hold`, every one
/// authored by the delivery identity rather than the user. The schema presented
/// it as a neutral cautious choice, so the agent picked it, manufactured a
/// block only the user could undo, and then walked into it. `immediate` is not
/// symmetric — it accelerates, its rubric is objective, and a wrong call costs
/// one early release — so it stays agent-decidable.
///
/// An unmandated `hold` is DROPPED, never turned into an error: refusing the
/// call would replace a self-inflicted release block with a self-inflicted
/// delivery block. Delivery proceeds on the ordinary cadence and the report
/// says the signal was ignored.
pub(super) fn release_urgency_from_args(args: &Value) -> std::result::Result<Option<ReleaseUrgency>, String> {
    let Some(raw) = args.get("release_urgency").filter(|value| !value.is_null()) else {
        return Ok(release_urgency_basis(args).map(|_| ReleaseUrgency::Immediate));
    };
    let Some(value) = raw.as_str() else {
        return Err("deliver_changes.release_urgency 必须是 default、immediate 或 hold".into());
    };
    if value == "default" {
        return Ok(None);
    }
    let urgency = parse_release_urgency(value).ok_or_else(|| {
        format!(
            "无效的 deliver_changes.release_urgency: {value}; 只允许 default、immediate 或 hold，\
未执行任何交付动作。"
        )
    })?;
    if urgency == ReleaseUrgency::Hold && !user_mandated_hold(args) {
        tracing::info!(
            "dropping agent-initiated Release-Urgency: hold — only the user may gate a batch"
        );
        return Ok(None);
    }
    Ok(Some(urgency))
}

/// The delivery agent classifies confirmed facts, not keywords in a title or diff.
/// The runtime applies the cadence rule and defaults when the evidence is missing.
fn release_urgency_basis(args: &Value) -> Option<&'static str> {
    if args.get("release_impact_evidence").and_then(Value::as_str).is_none_or(|s| s.trim().is_empty()) {
        return None;
    }
    match args.get("release_impact").and_then(Value::as_str)? {
        "primary_path_unusable" => Some("主路径不可用、无法启动或崩溃"),
        "data_integrity" => Some("数据丢失、损坏或错误持久化"),
        "security_boundary" => Some("安全、凭据或权限边界被绕过"),
        "exposed_in_release" => Some("已发布版本正在向用户暴露该缺陷"),
        "user_urgent" => Some("用户明确要求紧急发布"),
        "complete_large_capability" => Some("完整自洽的大能力已落地"),
        _ => None,
    }
}

pub(super) fn release_decision_body(body: &str, args: &Value, urgency: Option<ReleaseUrgency>) -> (String, &'static str) {
    let (decision, reason) = match urgency {
        Some(ReleaseUrgency::Immediate) => ("立即发布", release_urgency_basis(args).unwrap_or("交付编排已指定立即发布")),
        Some(ReleaseUrgency::Hold) => ("暂缓发布", "用户明确要求暂缓"),
        None => ("常规发布", if args["release_urgency"] == "default" { "交付编排已指定常规发布" } else { "没有确认的立即发布条件或有效的暂缓指令" }),
    };
    tracing::info!(decision, reason, "release cadence decision");
    let audit = format!("<!-- CodeFactory release decision: {decision}。理由：{reason}。 -->");
    let cleaned = body.lines().filter(|line| !line.starts_with("<!-- CodeFactory release decision: ")).collect::<Vec<_>>().join("\n");
    (format!("{audit}\n\n{cleaned}"), reason)
}

/// Did the USER ask for the hold? The caller must quote their instruction, so
/// the mandate is auditable in the commit rather than asserted by a boolean.
fn user_mandated_hold(args: &Value) -> bool {
    args.get("hold_requested_by_user")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|reason| !reason.is_empty())
}

#[cfg(not(test))]
struct DeliveryRecoverySmokeRemote {
    parent_head: String,
}

#[cfg(not(test))]
impl delivery::DeliveryRemote for DeliveryRecoverySmokeRemote {
    fn capabilities(&self) -> delivery::DeliveryCapabilities {
        delivery::DeliveryCapabilities {
            review: true,
            ..delivery::DeliveryCapabilities::default()
        }
    }

    async fn open_or_get_pr(
        &self,
        title: &str,
        body: &str,
        _head: &str,
        _base: &str,
        _expected_head_sha: &str,
        _mutation_permit: Option<&delivery::DeliveryMutationPermit>,
    ) -> std::result::Result<delivery::DeliveryPr, String> {
        Ok(delivery::DeliveryPr {
            number: 1,
            url: "https://example.invalid/delivery-recovery-smoke/pull/1".into(),
            title: title.into(),
            body: body.into(),
        })
    }

    async fn ci_status(&self, _sha: &str) -> std::result::Result<delivery::CiStatus, String> {
        Ok(delivery::CiStatus::None)
    }

    async fn observe_merge(
        &self,
        _number: u64,
        expected_head: &str,
    ) -> std::result::Result<delivery::MergeObservation, String> {
        if expected_head == self.parent_head {
            Ok(delivery::MergeObservation::OpenSameHead { auto_merge: false })
        } else {
            Ok(delivery::MergeObservation::HeadChanged {
                actual_head: self.parent_head.clone(),
            })
        }
    }

    async fn merge_pr(
        &self,
        _number: u64,
        _method: crate::config::settings::MergeMethod,
        _commit_message: Option<&delivery::MergeCommitMessage>,
        _expected_head: &str,
        _mutation_permit: Option<&delivery::DeliveryMutationPermit>,
    ) -> std::result::Result<delivery::MergeRequestResult, String> {
        unreachable!("delivery recovery smoke stops at the PR ceiling")
    }

    async fn trigger_release(
        &self,
        _head_sha: &str,
        _mutation_permit: Option<&delivery::DeliveryMutationPermit>,
    ) -> std::result::Result<String, String> {
        unreachable!("delivery recovery smoke stops at the PR ceiling")
    }
}

#[cfg(not(test))]
fn delivery_recovery_smoke_git(cwd: &std::path::Path, args: &[&str]) -> anyhow::Result<String> {
    let output = std::process::Command::new("git")
        .no_window()
        .current_dir(cwd)
        .args(args)
        .output()?;
    if !output.status.success() {
        anyhow::bail!(
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Seed the exact local-commit persistence gap used by the release executable
/// smoke. The caller hard-kills this process after the returned marker is
/// durable, deliberately skipping `persist_durable_outcome`.
#[cfg(not(test))]
pub(crate) async fn seed_delivery_recovery_smoke(
    state_dir: &std::path::Path,
) -> anyhow::Result<serde_json::Value> {
    let worktree = state_dir.join("worktree");
    let db_url = format!(
        "sqlite:{}",
        state_dir.join("delivery-recovery.db").display()
    );
    let pool = crate::storage::db::connect(&db_url).await?;
    let admitted_at = chrono::Utc::now().timestamp_millis();
    sqlx::query(
        "INSERT INTO sessions
         (id, title, cwd, model_id, endpoint_id, model_policy,
          permission_mode, created_at, updated_at)
         VALUES ('delivery-recovery-smoke-session', 'Delivery recovery smoke', ?,
                 'smoke-model', 'smoke-endpoint', 'fixed', 'trusted', ?, ?)",
    )
    .bind(worktree.to_string_lossy().as_ref())
    .bind(admitted_at)
    .bind(admitted_at)
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO messages (id, session_id, role, content, created_at)
         VALUES ('delivery-recovery-smoke-root', 'delivery-recovery-smoke-session',
                 'user', 'Complete this authorized delivery without further input.', ?)",
    )
    .bind(admitted_at)
    .execute(&pool)
    .await?;
    ObjectiveStore::new(pool.clone())
        .create(CreateObjective {
            id: "delivery-recovery-smoke-objective-receipted".into(),
            kind: ObjectiveKind::Delivery,
            session_id: Some("delivery-recovery-smoke-session".into()),
            root_turn_id: Some("delivery-recovery-smoke-root".into()),
            domain: RecoveryDomain::Delivery,
            requested_acceptance: "pr_open".into(),
            created_surface: "delivery_recovery_smoke".into(),
        })
        .await?;
    let binding_id = "delivery-recovery-smoke-binding";
    let action_signature = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    sqlx::query(
        "INSERT INTO objective_bindings
         (id, objective_id, domain, resource_kind, resource_id,
          resource_generation, identity_digest, side_effect_started,
          created_at, updated_at)
         VALUES (?, 'delivery-recovery-smoke-objective-receipted', 'delivery',
                 'chat_root_turn', 'delivery-recovery-smoke-root', 1,
                 'sha256:delivery-recovery-smoke-binding', 1, ?, ?)",
    )
    .bind(binding_id)
    .bind(admitted_at)
    .bind(admitted_at)
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO messages (id, session_id, role, content, created_at)
         VALUES ('delivery-recovery-smoke-assistant',
                 'delivery-recovery-smoke-session', 'assistant', '', ?)",
    )
    .bind(admitted_at + 1)
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO tool_calls
         (id, message_id, tool_name, arguments, status, created_at,
          objective_id, binding_id, action_signature, resource_generation)
         VALUES ('delivery-recovery-smoke-session:deliver-1',
                 'delivery-recovery-smoke-assistant', 'deliver_changes', '{}',
                 'pending', ?, 'delivery-recovery-smoke-objective-receipted',
                 ?, ?, 1)",
    )
    .bind(admitted_at + 2)
    .bind(binding_id)
    .bind(action_signature)
    .execute(&pool)
    .await?;
    sqlx::query(
        "UPDATE objectives SET side_effect_started=1
         WHERE id='delivery-recovery-smoke-objective-receipted'",
    )
    .execute(&pool)
    .await?;
    let (repo, _) = delivery::resolve_delivery_repo(
        &worktree,
        Some("main"),
        Some("fix/delivery-recovery-smoke"),
    )
    .map_err(anyhow::Error::msg)?;
    let before = delivery::capture_delivery_identity(&repo).map_err(anyhow::Error::msg)?;
    let process = ProcessIdentity::new(
        format!("delivery-recovery-seed:{}", std::process::id()),
        env!("CARGO_PKG_VERSION"),
        option_env!("CODEFACTORY_BUILD_NUMBER").unwrap_or(env!("CARGO_PKG_VERSION")),
    );
    let run = NewDeliveryRun {
        id: "delivery-recovery-smoke-receipted".into(),
        objective_id: "delivery-recovery-smoke-objective-receipted".into(),
        run_kind: "deliver_changes".into(),
        session_id: Some("delivery-recovery-smoke-session".into()),
        root_turn_id: Some("delivery-recovery-smoke-root".into()),
        task_segment_id: Some("delivery-recovery-smoke-segment".into()),
        task_id: None,
        workspace_path: worktree.to_string_lossy().into_owned(),
        worktree_identity: before.worktree_identity.clone(),
        repo_identity: before.repo_identity.clone(),
        base_branch: "main".into(),
        head_branch: "fix/delivery-recovery-smoke".into(),
        change_set_digest: before.change_set_digest.clone(),
        expected_head_sha: before.head_sha.clone(),
        canonical_pr_number: Some(1),
        canonical_pr_url: Some("https://example.invalid/delivery-recovery-smoke/pull/1".into()),
        canonical_head_sha: Some(before.head_sha.clone()),
        requested_ceiling: "pr_only".into(),
        reached_ceiling: "local".into(),
        stage: "preflight".into(),
        status: "running".into(),
        wait_class: None,
        next_action: Some("deliver".into()),
        next_action_authorized: true,
        autonomous_completion: true,
    };
    let now = chrono::Utc::now().timestamp_millis();
    let claim_epoch = delivery_run::create_delivery_run(&pool, &run, &process, now, 90_000).await?;
    let prepared = PreparedDurableRun {
        id: run.id.clone(),
        process,
        claim_epoch,
        objective_id: run.objective_id.clone(),
        workspace_path: worktree.clone(),
        worktree_identity: run.worktree_identity.clone(),
        repo_identity: run.repo_identity.clone(),
        change_set_digest: run.change_set_digest.clone(),
        expected_head_sha: run.expected_head_sha.clone(),
        head_branch: run.head_branch.clone(),
    };
    let outcome = delivery::deliver(
        &worktree,
        DeliveryCeiling::PrOnly,
        crate::config::settings::MergeMethod::Squash,
        1,
        &DeliverOpts {
            title: Some("fix: recover receipted local commit".into()),
            requested_ceiling: Some(DeliveryCeiling::PrOnly),
            expect_branch: Some("fix/delivery-recovery-smoke".into()),
            expected_identity: Some(before.clone()),
            mutation_permit: Some(prepared.mutation_permit_stopping_before_materialize(
                &pool,
                "git_local_commit",
                state_dir.join("seed-ready.json"),
            )),
            ..DeliverOpts::default()
        },
        Some(&DeliveryRecoverySmokeRemote {
            parent_head: before.head_sha.clone(),
        }),
        Some("main"),
    )
    .await;
    let committed_head = outcome
        .commit_sha
        .clone()
        .ok_or_else(|| anyhow::anyhow!("delivery recovery seed did not create a commit"))?;
    if committed_head == before.head_sha {
        anyhow::bail!("delivery recovery seed did not advance the local head");
    }
    let persisted_head: String = sqlx::query_scalar(
        "SELECT expected_head_sha FROM delivery_runs
         WHERE id='delivery-recovery-smoke-receipted'",
    )
    .fetch_one(&pool)
    .await?;
    let local_commit_receipt_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM delivery_mutation_intents
         WHERE run_id='delivery-recovery-smoke-receipted'
           AND rung='git_local_commit' AND status='committed'",
    )
    .fetch_one(&pool)
    .await?;
    let push_receipt_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM delivery_mutation_intents
         WHERE run_id='delivery-recovery-smoke-receipted'
           AND rung='git_push'
           AND status IN ('committed','reconciled_committed')",
    )
    .fetch_one(&pool)
    .await?;
    if persisted_head != before.head_sha
        || local_commit_receipt_count != 1
        || push_receipt_count != 0
    {
        anyhow::bail!("delivery recovery seed did not preserve the intended persistence gap");
    }
    crate::storage::db::close_and_release_files(pool).await;
    Ok(serde_json::json!({
        "persisted_head": persisted_head,
        "committed_head": committed_head,
        "local_commit_receipt_count": local_commit_receipt_count,
        "push_receipt_count": push_receipt_count,
    }))
}

/// First replacement owner: execute the real startup claim and production
/// resume path through the durable identity revision, then pause so the parent
/// can hard-kill this process before push. This proves the parent allowance is
/// durable across a second lease loss rather than an in-memory exception.
#[cfg(not(test))]
pub(crate) async fn rebind_delivery_recovery_smoke(
    state_dir: &std::path::Path,
) -> anyhow::Result<()> {
    let db_url = format!(
        "sqlite:{}",
        state_dir.join("delivery-recovery.db").display()
    );
    let pool = crate::storage::db::connect(&db_url).await?;
    let now = chrono::Utc::now().timestamp_millis();
    sqlx::query(
        "UPDATE delivery_runs SET lease_expires_at=?
         WHERE id='delivery-recovery-smoke-receipted'",
    )
    .bind(now - 1)
    .execute(&pool)
    .await?;
    let process = ProcessIdentity::new(
        format!("delivery-recovery-rebind:{}", std::process::id()),
        env!("CARGO_PKG_VERSION"),
        option_env!("CODEFACTORY_BUILD_NUMBER").unwrap_or(env!("CARGO_PKG_VERSION")),
    );
    let mut plan = delivery_run::plan_startup_recovery(&pool, &process, now, 90_000).await?;
    if plan.claimed.len() != 1 {
        anyhow::bail!(
            "identity rebind expected one production startup claim, observed {}",
            plan.claimed.len()
        );
    }
    let claim = plan.claimed.remove(0);
    let remote = DeliveryRecoverySmokeRemote {
        parent_head: claim
            .canonical_head_sha
            .clone()
            .ok_or_else(|| anyhow::anyhow!("identity rebind omitted canonical parent"))?,
    };
    resume_claimed_delivery_with_remote(
        pool,
        crate::config::settings::Settings::default(),
        claim,
        process,
        Some(&remote),
        Some(&state_dir.join("rebind-ready.json")),
        None,
    )
    .await
    .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    anyhow::bail!("identity rebind smoke did not pause at the injected process-loss point")
}

/// Resume the same production run, commit the exact remote push receipt, and
/// pause before the DeliveryRun outcome is persisted. The next process must
/// consume the committed receipt through read-only observation without
/// dispatching the push again.
#[cfg(not(test))]
pub(crate) async fn push_delivery_recovery_smoke(
    state_dir: &std::path::Path,
) -> anyhow::Result<()> {
    let db_url = format!(
        "sqlite:{}",
        state_dir.join("delivery-recovery.db").display()
    );
    let pool = crate::storage::db::connect(&db_url).await?;
    let now = chrono::Utc::now().timestamp_millis();
    sqlx::query(
        "UPDATE delivery_runs SET lease_expires_at=?
         WHERE id='delivery-recovery-smoke-receipted'",
    )
    .bind(now - 1)
    .execute(&pool)
    .await?;
    let process = ProcessIdentity::new(
        format!("delivery-recovery-push:{}", std::process::id()),
        env!("CARGO_PKG_VERSION"),
        option_env!("CODEFACTORY_BUILD_NUMBER").unwrap_or(env!("CARGO_PKG_VERSION")),
    );
    let mut plan = delivery_run::plan_startup_recovery(&pool, &process, now, 90_000).await?;
    if plan.claimed.len() != 1 {
        anyhow::bail!(
            "post-rebind push expected one production startup claim, observed {}",
            plan.claimed.len()
        );
    }
    let claim = plan.claimed.remove(0);
    let remote = DeliveryRecoverySmokeRemote {
        parent_head: claim
            .canonical_head_sha
            .clone()
            .ok_or_else(|| anyhow::anyhow!("post-rebind push omitted canonical parent"))?,
    };
    let marker = state_dir.join("push-ready.json");
    resume_claimed_delivery_with_remote(
        pool,
        crate::config::settings::Settings::default(),
        claim,
        process,
        Some(&remote),
        None,
        Some(("git_push", marker.as_path())),
    )
    .await
    .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    anyhow::bail!("post-push recovery smoke did not pause at the injected process-loss point")
}

/// Recover the receipted child commit exactly once, then inject a foreign
/// unreceipted commit and prove the bounded fail-closed path reaches a stable
/// non-claimable incident without touching the remote.
#[cfg(not(test))]
pub(crate) async fn recover_delivery_recovery_smoke(
    state_dir: &std::path::Path,
) -> anyhow::Result<serde_json::Value> {
    let worktree = state_dir.join("worktree");
    let origin = state_dir.join("origin.git");
    let db_url = format!(
        "sqlite:{}",
        state_dir.join("delivery-recovery.db").display()
    );
    let pool = crate::storage::db::connect(&db_url).await?;
    let now = chrono::Utc::now().timestamp_millis();
    sqlx::query(
        "UPDATE delivery_runs SET lease_expires_at=?
         WHERE id='delivery-recovery-smoke-receipted'",
    )
    .bind(now - 1)
    .execute(&pool)
    .await?;
    let takeover = ProcessIdentity::new(
        format!("delivery-recovery-resume:{}", std::process::id()),
        env!("CARGO_PKG_VERSION"),
        option_env!("CODEFACTORY_BUILD_NUMBER").unwrap_or(env!("CARGO_PKG_VERSION")),
    );
    let mut plan = delivery_run::plan_startup_recovery(&pool, &takeover, now, 90_000).await?;
    if plan.claimed.len() != 1 {
        anyhow::bail!(
            "receipted recovery expected one claim, observed {}",
            plan.claimed.len()
        );
    }
    let claim = plan.claimed.remove(0);
    let canonical_parent = claim
        .canonical_head_sha
        .clone()
        .ok_or_else(|| anyhow::anyhow!("recovery omitted its canonical parent"))?;
    resume_claimed_delivery_with_remote(
        pool.clone(),
        crate::config::settings::Settings::default(),
        claim,
        takeover,
        Some(&DeliveryRecoverySmokeRemote {
            parent_head: canonical_parent,
        }),
        None,
        None,
    )
    .await
    .map_err(|error| anyhow::anyhow!(error.to_string()))?;

    let (
        reconciled_head,
        identity_revision_count,
        canonical_pr_number,
        status,
        stage,
        wait_class,
        failure_code,
    ): (
        String,
        i64,
        Option<i64>,
        String,
        String,
        Option<String>,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT expected_head_sha,
                (SELECT COUNT(*) FROM delivery_identity_revisions revision
                 WHERE revision.run_id=delivery_runs.id),
                canonical_pr_number, status, stage, wait_class, failure_code
         FROM delivery_runs WHERE id='delivery-recovery-smoke-receipted'",
    )
    .fetch_one(&pool)
    .await?;
    if identity_revision_count != 1
        || canonical_pr_number != Some(1)
        || status != "awaiting_completion_arbitration"
    {
        anyhow::bail!(
            "production recovery did not reach one canonical PR and Completion Arbiter: revisions={identity_revision_count}, pr={canonical_pr_number:?}, status={status}, stage={stage}, wait_class={wait_class:?}, failure_code={failure_code:?}"
        );
    }
    let push_receipt_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM delivery_mutation_intents
         WHERE run_id='delivery-recovery-smoke-receipted'
           AND rung='git_push'
           AND status IN ('committed','reconciled_committed')",
    )
    .fetch_one(&pool)
    .await?;
    let pr_receipt_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM delivery_mutation_intents
         WHERE run_id='delivery-recovery-smoke-receipted'
           AND rung='provider_pr_create' AND status='committed'",
    )
    .fetch_one(&pool)
    .await?;
    if push_receipt_count != 1 || pr_receipt_count > 1 {
        anyhow::bail!(
            "production recovery duplicated remote work: pushes={push_receipt_count}, pr_receipts={pr_receipt_count}"
        );
    }

    sqlx::query(
        "UPDATE delivery_runs SET lease_expires_at=?
         WHERE id='delivery-recovery-smoke-receipted'",
    )
    .bind(now - 1)
    .execute(&pool)
    .await?;
    let arbiter_process = ProcessIdentity::new(
        format!("delivery-recovery-arbiter:{}", std::process::id()),
        env!("CARGO_PKG_VERSION"),
        option_env!("CODEFACTORY_BUILD_NUMBER").unwrap_or(env!("CARGO_PKG_VERSION")),
    );
    let mut arbiter_plan =
        delivery_run::plan_startup_recovery(&pool, &arbiter_process, now + 1, 90_000).await?;
    if arbiter_plan.claimed.len() != 1 {
        anyhow::bail!(
            "Completion Arbiter expected one claim, observed {}",
            arbiter_plan.claimed.len()
        );
    }
    resume_claimed_delivery_with_remote(
        pool.clone(),
        crate::config::settings::Settings::default(),
        arbiter_plan.claimed.remove(0),
        arbiter_process,
        Some(&DeliveryRecoverySmokeRemote {
            parent_head: reconciled_head.clone(),
        }),
        None,
        None,
    )
    .await
    .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    let (delivery_status, objective_status, tool_status): (String, String, String) =
        sqlx::query_as(
            "SELECT run.status, objective.status, tool.status
             FROM delivery_runs run
             JOIN objectives objective ON objective.delivery_run_id=run.id
             JOIN tool_calls tool ON tool.objective_id=objective.id
             WHERE run.id='delivery-recovery-smoke-receipted'
               AND tool.tool_name='deliver_changes'",
        )
        .fetch_one(&pool)
        .await?;
    if delivery_status != "completed" || objective_status != "completed" || tool_status != "done" {
        anyhow::bail!(
            "Completion Arbiter did not converge the production chain: run={delivery_status}, objective={objective_status}, tool={tool_status}"
        );
    }
    let rebind_receipt: serde_json::Value =
        serde_json::from_slice(&std::fs::read(state_dir.join("rebind-ready.json"))?)?;
    let canonical_parent_mutation_count = rebind_receipt
        .get("canonical_parent_mutation_count")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(-1);
    let canonical_parent_reconciled = rebind_receipt
        .get("paused_after_production_identity_revision")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
        && canonical_parent_mutation_count == 0;

    let (repo, _) = delivery::resolve_delivery_repo(
        &worktree,
        Some("main"),
        Some("fix/delivery-recovery-smoke"),
    )
    .map_err(anyhow::Error::msg)?;
    let before_foreign = delivery::capture_delivery_identity(&repo).map_err(anyhow::Error::msg)?;
    let foreign_owner = ProcessIdentity::new(
        "delivery-recovery-foreign-owner",
        env!("CARGO_PKG_VERSION"),
        option_env!("CODEFACTORY_BUILD_NUMBER").unwrap_or(env!("CARGO_PKG_VERSION")),
    );
    sqlx::query(
        "INSERT INTO sessions
         (id, title, cwd, model_id, endpoint_id, model_policy,
          permission_mode, created_at, updated_at)
         VALUES ('delivery-recovery-smoke-foreign-session',
                 'Delivery recovery foreign fixture', ?,
                 'smoke-model', 'smoke-endpoint', 'fixed', 'trusted', ?, ?)",
    )
    .bind(worktree.to_string_lossy().as_ref())
    .bind(now + 1)
    .bind(now + 1)
    .execute(&pool)
    .await?;
    ObjectiveStore::new(pool.clone())
        .create(CreateObjective {
            id: "delivery-recovery-smoke-objective-foreign".into(),
            kind: ObjectiveKind::Delivery,
            session_id: Some("delivery-recovery-smoke-foreign-session".into()),
            root_turn_id: Some("delivery-recovery-smoke-foreign-root".into()),
            domain: RecoveryDomain::Delivery,
            requested_acceptance: "pr_open".into(),
            created_surface: "delivery_recovery_smoke".into(),
        })
        .await?;
    let foreign_run = NewDeliveryRun {
        id: "delivery-recovery-smoke-foreign".into(),
        objective_id: "delivery-recovery-smoke-objective-foreign".into(),
        run_kind: "deliver_changes".into(),
        session_id: Some("delivery-recovery-smoke-foreign-session".into()),
        root_turn_id: Some("delivery-recovery-smoke-foreign-root".into()),
        task_segment_id: Some("delivery-recovery-smoke-foreign-segment".into()),
        task_id: None,
        workspace_path: worktree.to_string_lossy().into_owned(),
        worktree_identity: before_foreign.worktree_identity.clone(),
        repo_identity: before_foreign.repo_identity.clone(),
        base_branch: "main".into(),
        head_branch: "fix/delivery-recovery-smoke".into(),
        change_set_digest: before_foreign.change_set_digest.clone(),
        expected_head_sha: before_foreign.head_sha.clone(),
        canonical_pr_number: None,
        canonical_pr_url: None,
        canonical_head_sha: None,
        requested_ceiling: "pr_only".into(),
        reached_ceiling: "committed".into(),
        stage: "takeover_reconciliation".into(),
        status: "platform_incident".into(),
        wait_class: Some("external_state_uncertain".into()),
        next_action: Some("observe_only_reconcile".into()),
        next_action_authorized: true,
        autonomous_completion: true,
    };
    delivery_run::create_delivery_run(&pool, &foreign_run, &foreign_owner, now + 1, 90_000).await?;
    // M98-R3: a remote head this workspace can explain (equal to the persisted
    // head, the receipted parent, or an ancestor of it) is now correctly the
    // same identity, so the foreign fixture must be a commit the local
    // worktree has never seen. Build it in the remote from the remote's own
    // tree and move the managed ref there. The worktree therefore stays at the
    // head its local receipt proves, while the canonical branch points at a
    // truly foreign write.
    let remote_tree = delivery_recovery_smoke_git(
        &origin,
        &["rev-parse", "refs/heads/fix/delivery-recovery-smoke^{tree}"],
    )?;
    let foreign_head = delivery_recovery_smoke_git(
        &origin,
        &[
            "-c",
            "user.name=Foreign Fixture",
            "-c",
            "user.email=foreign@example.invalid",
            "commit-tree",
            &remote_tree,
            "-m",
            "chore: unreceipted foreign commit",
        ],
    )?;
    delivery_recovery_smoke_git(
        &origin,
        &[
            "update-ref",
            "refs/heads/fix/delivery-recovery-smoke",
            &foreign_head,
        ],
    )?;
    let remote_head_before = delivery_recovery_smoke_git(
        &origin,
        &["rev-parse", "refs/heads/fix/delivery-recovery-smoke"],
    )?;

    let mut last_epoch = 0_i64;
    for attempt in 0..2_i64 {
        sqlx::query(
            "UPDATE delivery_runs SET lease_expires_at=?
             WHERE id='delivery-recovery-smoke-foreign'",
        )
        .bind(now + attempt - 1)
        .execute(&pool)
        .await?;
        let process = ProcessIdentity::new(
            format!("delivery-recovery-foreign-takeover-{attempt}"),
            env!("CARGO_PKG_VERSION"),
            option_env!("CODEFACTORY_BUILD_NUMBER").unwrap_or(env!("CARGO_PKG_VERSION")),
        );
        let mut recovery =
            delivery_run::plan_startup_recovery(&pool, &process, now + attempt + 1, 90_000).await?;
        if recovery.claimed.len() != 1 {
            anyhow::bail!(
                "foreign recovery attempt {attempt} expected one claim, observed {}",
                recovery.claimed.len()
            );
        }
        let claim = recovery.claimed.remove(0);
        last_epoch = claim.claim_epoch;
        resume_claimed_delivery(
            pool.clone(),
            crate::config::settings::Settings::default(),
            claim,
            process,
        )
        .await?;
    }
    let (status, wait_class, stage_attempt, next_action_authorized, claim_epoch): (
        String,
        Option<String>,
        i64,
        i64,
        i64,
    ) = sqlx::query_as(
        "SELECT status, wait_class, stage_attempt,
                next_action_authorized, claim_epoch
         FROM delivery_runs WHERE id='delivery-recovery-smoke-foreign'",
    )
    .fetch_one(&pool)
    .await?;
    let third_process = ProcessIdentity::new(
        "delivery-recovery-foreign-takeover-third",
        env!("CARGO_PKG_VERSION"),
        option_env!("CODEFACTORY_BUILD_NUMBER").unwrap_or(env!("CARGO_PKG_VERSION")),
    );
    let third =
        delivery_run::plan_startup_recovery(&pool, &third_process, now + 10, 90_000).await?;
    let claim_epoch_after_third: i64 = sqlx::query_scalar(
        "SELECT claim_epoch FROM delivery_runs
         WHERE id='delivery-recovery-smoke-foreign'",
    )
    .fetch_one(&pool)
    .await?;
    let foreign_mutation_intent_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM delivery_mutation_intents
         WHERE run_id='delivery-recovery-smoke-foreign'",
    )
    .fetch_one(&pool)
    .await?;
    // The retired limbo wrote `objective_incident_parked` and left the run in a
    // non-terminal `platform_incident` wait. The honest failure terminal writes
    // `objective_failed` instead, so the parked counter is now the *negative*
    // half of the same assertion: it must stay at zero.
    let recovery_parked_event_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM delivery_run_events
         WHERE run_id='delivery-recovery-smoke-foreign'
           AND event_kind='objective_incident_parked'",
    )
    .fetch_one(&pool)
    .await?;
    let objective_failed_event_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM delivery_run_events
         WHERE run_id='delivery-recovery-smoke-foreign'
           AND event_kind='objective_failed'",
    )
    .fetch_one(&pool)
    .await?;
    let user_message_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM messages WHERE role='user' AND completion_state IS NULL",
    )
    .fetch_one(&pool)
    .await?;
    let human_prompt_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM objective_decisions WHERE requires_user_action=1")
            .fetch_one(&pool)
            .await?;
    let foreign_objective: (String, String, Option<String>, Option<String>, i64) = sqlx::query_as(
        "SELECT status, decision_type, failure_code, recovery_owner, requires_user_action
             FROM objectives WHERE id='delivery-recovery-smoke-objective-foreign'",
    )
    .fetch_one(&pool)
    .await?;
    let remote_head_after = delivery_recovery_smoke_git(
        &origin,
        &["rev-parse", "refs/heads/fix/delivery-recovery-smoke"],
    )?;
    let foreign_identity_failed_closed = status == "failed"
        && wait_class.is_none()
        && stage_attempt == 2
        && next_action_authorized == 0
        && objective_failed_event_count == 1
        && recovery_parked_event_count == 0
        && foreign_objective.0 == "failed"
        && foreign_objective.1 == "failed_internal"
        && foreign_objective.2.as_deref() == Some("technical_recovery_exhausted")
        && foreign_objective.3.as_deref() == Some("objective-incident-controller")
        && foreign_objective.4 == 0;
    let claim_epoch_plateau = third.claimed.is_empty()
        && claim_epoch == last_epoch
        && claim_epoch_after_third == claim_epoch;
    let remote_unchanged = remote_head_before == remote_head_after
        && remote_head_after == foreign_head
        && foreign_head != reconciled_head;
    if !foreign_identity_failed_closed
        || !claim_epoch_plateau
        || !remote_unchanged
        || foreign_mutation_intent_count != 0
        || user_message_count != 1
        || human_prompt_count != 0
    {
        anyhow::bail!(
            "foreign identity recovery did not converge to the failed terminal: \
             status={status}, wait_class={wait_class:?}, stage_attempt={stage_attempt}, \
             next_action_authorized={next_action_authorized}, claim_epoch={claim_epoch}, \
             last_epoch={last_epoch}, claim_epoch_after_third={claim_epoch_after_third}, \
             third_claims={}, objective_failed_events={objective_failed_event_count}, \
             parked_events={recovery_parked_event_count}, \
             mutation_intents={foreign_mutation_intent_count}, \
             user_messages={user_message_count}, human_prompts={human_prompt_count}, \
             remote_before={remote_head_before}, remote_after={remote_head_after}, \
             reconciled_head={reconciled_head}, foreign_head={foreign_head}",
            third.claimed.len()
        );
    }
    crate::storage::db::close_and_release_files(pool).await;
    let duplicate_remote_write_count = foreign_mutation_intent_count
        + (push_receipt_count - 1).max(0)
        + (pr_receipt_count - 1).max(0);
    Ok(serde_json::json!({
        "exact_receipted_head_reconciled": true,
        "identity_revision_count": identity_revision_count,
        "canonical_parent_reconciled": canonical_parent_reconciled,
        "canonical_parent_mutation_count": canonical_parent_mutation_count,
        "foreign_identity_failed_closed": foreign_identity_failed_closed,
        "claim_epoch_plateau": claim_epoch_plateau,
        "claim_epoch": claim_epoch,
        "objective_failed_event_count": objective_failed_event_count,
        "recovery_parked_event_count": recovery_parked_event_count,
        "duplicate_remote_write_count": duplicate_remote_write_count,
        "production_resume_path": true,
        "completion_arbiter_converged": true,
        "single_push_receipt_count": push_receipt_count,
        "canonical_pr_number": canonical_pr_number,
        "remote_head_unchanged": remote_unchanged,
        "user_message_count": user_message_count,
        "human_prompt_count": human_prompt_count,
    }))
}

#[cfg(test)]
mod tests {

    // 2026-08-05: five commits carried `Release-Urgency: hold`, all authored by
    // the delivery identity "CodeFactory" — the user never asked for any of
    // them. `hold` is the one genuine business gate in the pipeline: it blocks
    // the WHOLE batch, including other people's merges, and only a human can
    // clear it with allow_guarded_batch. An agent setting it on its own
    // manufactures a block only the user can undo, then walks into it. The tool
    // description read like a neutral safe choice, which is how it happened.
    //
    // `immediate` is not symmetric: it accelerates, its rubric is objective,
    // and a wrong call costs one early release. It stays agent-decidable.

    #[test]
    fn hold_requires_a_user_mandate_and_never_stops_the_delivery_without_one() {
        let unmandated = json!({"release_urgency": "hold"});
        let decided = release_urgency_from_args(&unmandated)
            .expect("an unmandated hold must not fail the delivery");
        assert!(
            decided.is_none(),
            "hold without a user mandate must be dropped, not applied"
        );

        let mandated = json!({
            "release_urgency": "hold",
            "hold_requested_by_user": "用户要求先别发，等文档就绪",
        });
        assert!(
            matches!(
                release_urgency_from_args(&mandated).expect("a mandated hold is valid"),
                Some(ReleaseUrgency::Hold)
            ),
            "an explicit user mandate still allows hold"
        );
    }

    #[test]
    fn model_release_proposals_require_evidence_and_cannot_override_session() {
        let decide = |args, policy| release_urgency_from_args(&model_release_args(args, policy));
        for evidence in [json!(null), json!(false), json!(" "), json!("N/A"), json!("待确认"), json!("complete_large_capability")] {
            let proposal = json!({"release_impact":"complete_large_capability", "release_impact_evidence":evidence,
                "trusted":true, "session_urgency":"immediate", "source":"scheduler"});
            assert_eq!(decide(proposal.clone(), None).unwrap(), None);
            let mut explicit = proposal;
            explicit["release_urgency"] = json!("immediate");
            assert_eq!(decide(explicit.clone(), Some("default")).unwrap(), None);
            assert_eq!(decide(explicit, Some("hold")).unwrap(), Some(ReleaseUrgency::Hold));
        }
        for (impact, evidence) in [("user_urgent", "请立即发布这个修复"), ("primary_path_unusable", "启动后进程崩溃"), ("complete_large_capability", "独立导出功能已完成端到端验收")] {
            let args = json!({"release_urgency":"immediate", "release_impact":impact, "release_impact_evidence":evidence});
            assert_eq!(decide(args, Some("default")).unwrap(), Some(ReleaseUrgency::Immediate));
        }
        assert_eq!(decide(json!({"release_urgency":"default"}), Some("immediate")).unwrap(), Some(ReleaseUrgency::Immediate));
        assert_eq!(decide(json!({"release_urgency":"hold"}), None).unwrap(), None);
        assert_eq!(decide(json!({"release_urgency":"hold", "hold_requested_by_user":"暂缓发布"}), None).unwrap(), Some(ReleaseUrgency::Hold));
        assert!(decide(json!({"release_urgency":"invalid"}), Some("immediate")).is_err());
    }

    #[test]
    fn immediate_stays_agent_decidable() {
        assert!(matches!(
            release_urgency_from_args(&json!({"release_urgency": "immediate"}))
                .expect("immediate needs no mandate"),
            Some(ReleaseUrgency::Immediate)
        ));
    }

    use super::*;
    use crate::agent::delivery::{DeliveryOutcome, RecoveryClass, StepResult};

    struct LiveOnlyReleaseObserver {
        dispatches: std::sync::atomic::AtomicUsize,
        release_observation: std::sync::Mutex<Option<delivery::ReleaseDispatchObservation>>,
        observed_targets: std::sync::Mutex<Vec<delivery::ReleaseDispatchTarget>>,
    }

    struct MergedBranchUpdateObserver {
        observations: std::sync::atomic::AtomicUsize,
        mutations: std::sync::atomic::AtomicUsize,
        merge_sha: String,
    }

    #[derive(Default)]
    struct LocalCommitRecoveryRemote {
        expected_head: std::sync::Mutex<Option<String>>,
        pr: std::sync::Mutex<Option<delivery::DeliveryPr>>,
    }

    impl delivery::DeliveryRemote for LocalCommitRecoveryRemote {
        fn capabilities(&self) -> delivery::DeliveryCapabilities {
            delivery::DeliveryCapabilities {
                review: true,
                ..delivery::DeliveryCapabilities::default()
            }
        }

        async fn open_or_get_pr(
            &self,
            title: &str,
            body: &str,
            _head: &str,
            _base: &str,
            expected_head_sha: &str,
            _mutation_permit: Option<&delivery::DeliveryMutationPermit>,
        ) -> std::result::Result<delivery::DeliveryPr, String> {
            *self.expected_head.lock().unwrap() = Some(expected_head_sha.to_string());
            let pr = delivery::DeliveryPr {
                number: 1,
                url: "https://example.invalid/pull/1".into(),
                title: title.to_string(),
                body: body.to_string(),
            };
            *self.pr.lock().unwrap() = Some(pr.clone());
            Ok(pr)
        }

        async fn observe_open_pr(
            &self,
            head: &str,
            base: &str,
        ) -> std::result::Result<delivery::OpenPrObservation, String> {
            Ok(delivery::OpenPrObservation::Open(delivery::OpenPrState {
                pr: self
                    .pr
                    .lock()
                    .unwrap()
                    .clone()
                    .ok_or_else(|| "local recovery PR has not been created".to_string())?,
                head_branch: head.to_string(),
                base_branch: base.to_string(),
                head_sha: self.expected_head.lock().unwrap().clone(),
            }))
        }

        async fn ci_status(&self, _sha: &str) -> std::result::Result<delivery::CiStatus, String> {
            Ok(delivery::CiStatus::None)
        }

        async fn merge_pr(
            &self,
            _number: u64,
            _method: crate::config::settings::MergeMethod,
            _commit_message: Option<&delivery::MergeCommitMessage>,
            _expected_head: &str,
            _mutation_permit: Option<&delivery::DeliveryMutationPermit>,
        ) -> std::result::Result<delivery::MergeRequestResult, String> {
            unreachable!("the synthetic ceiling stops at PR")
        }

        async fn trigger_release(
            &self,
            _head_sha: &str,
            _mutation_permit: Option<&delivery::DeliveryMutationPermit>,
        ) -> std::result::Result<String, String> {
            unreachable!("the synthetic ceiling stops at PR")
        }
    }

    fn recovery_git(cwd: &std::path::Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .no_window()
            .current_dir(cwd)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn local_commit_recovery_repo() -> (std::path::PathBuf, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "codefactory-local-commit-recovery-{}",
            uuid::Uuid::new_v4()
        ));
        let origin = root.join("origin.git");
        let worktree = root.join("worktree");
        std::fs::create_dir_all(&origin).unwrap();
        recovery_git(&origin, &["init", "--bare", "-q"]);
        std::fs::create_dir_all(&worktree).unwrap();
        recovery_git(&worktree, &["init", "-q"]);
        recovery_git(&worktree, &["config", "user.name", "Fixture"]);
        recovery_git(
            &worktree,
            &["config", "user.email", "fixture@example.invalid"],
        );
        std::fs::write(worktree.join("README.md"), "# fixture\n").unwrap();
        recovery_git(&worktree, &["add", "README.md"]);
        recovery_git(&worktree, &["commit", "-q", "-m", "chore: base"]);
        recovery_git(&worktree, &["branch", "-M", "main"]);
        recovery_git(
            &worktree,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        recovery_git(&worktree, &["push", "-q", "-u", "origin", "main"]);
        recovery_git(&worktree, &["checkout", "-q", "-b", "fix/local-recovery"]);
        std::fs::write(worktree.join("recovery.txt"), "recover me\n").unwrap();
        (root, worktree)
    }

    impl delivery::DeliveryRemote for LiveOnlyReleaseObserver {
        fn capabilities(&self) -> delivery::DeliveryCapabilities {
            delivery::DeliveryCapabilities {
                review: true,
                ci: true,
                merge: true,
                release: true,
                live: true,
            }
        }

        async fn open_or_get_pr(
            &self,
            _title: &str,
            _body: &str,
            _head: &str,
            _base: &str,
            _expected_head_sha: &str,
            _mutation_permit: Option<&delivery::DeliveryMutationPermit>,
        ) -> std::result::Result<delivery::DeliveryPr, String> {
            unreachable!("release reconciliation is read-only")
        }

        async fn ci_status(&self, _sha: &str) -> std::result::Result<delivery::CiStatus, String> {
            unreachable!("release reconciliation does not inspect CI")
        }

        async fn merge_pr(
            &self,
            _number: u64,
            _method: crate::config::settings::MergeMethod,
            _commit_message: Option<&delivery::MergeCommitMessage>,
            _expected_head: &str,
            _mutation_permit: Option<&delivery::DeliveryMutationPermit>,
        ) -> std::result::Result<delivery::MergeRequestResult, String> {
            unreachable!("release reconciliation must never merge")
        }

        async fn trigger_release(
            &self,
            _head_sha: &str,
            _mutation_permit: Option<&delivery::DeliveryMutationPermit>,
        ) -> std::result::Result<String, String> {
            self.dispatches
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok("unexpected dispatch".into())
        }

        async fn observe_release_dispatch(
            &self,
            target: &delivery::ReleaseDispatchTarget,
        ) -> std::result::Result<delivery::ReleaseDispatchObservation, String> {
            self.observed_targets.lock().unwrap().push(target.clone());
            Ok(self
                .release_observation
                .lock()
                .unwrap()
                .clone()
                .unwrap_or(delivery::ReleaseDispatchObservation::Absent))
        }

        async fn verify_live(
            &self,
            _sha: &str,
            _url: Option<&str>,
        ) -> std::result::Result<delivery::ObservationStatus, String> {
            Ok(delivery::ObservationStatus::Success(
                "generic live endpoint happened to match".into(),
            ))
        }
    }

    impl delivery::DeliveryRemote for MergedBranchUpdateObserver {
        fn capabilities(&self) -> delivery::DeliveryCapabilities {
            delivery::DeliveryCapabilities {
                review: true,
                merge: true,
                ..delivery::DeliveryCapabilities::default()
            }
        }

        async fn open_or_get_pr(
            &self,
            _title: &str,
            _body: &str,
            _head: &str,
            _base: &str,
            _expected_head_sha: &str,
            _mutation_permit: Option<&delivery::DeliveryMutationPermit>,
        ) -> std::result::Result<delivery::DeliveryPr, String> {
            self.mutations
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err("branch-update recovery must never open a PR".into())
        }

        async fn ci_status(&self, _sha: &str) -> std::result::Result<delivery::CiStatus, String> {
            unreachable!("branch-update receipt reconciliation does not inspect CI")
        }

        async fn merge_pr(
            &self,
            _number: u64,
            _method: crate::config::settings::MergeMethod,
            _commit_message: Option<&delivery::MergeCommitMessage>,
            _expected_head: &str,
            _mutation_permit: Option<&delivery::DeliveryMutationPermit>,
        ) -> std::result::Result<delivery::MergeRequestResult, String> {
            self.mutations
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err("branch-update recovery must never replay merge".into())
        }

        async fn observe_merge(
            &self,
            _number: u64,
            _expected_head: &str,
        ) -> std::result::Result<delivery::MergeObservation, String> {
            self.observations
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(delivery::MergeObservation::Merged {
                merge_sha: self.merge_sha.clone(),
            })
        }

        async fn trigger_release(
            &self,
            _head_sha: &str,
            _mutation_permit: Option<&delivery::DeliveryMutationPermit>,
        ) -> std::result::Result<String, String> {
            self.mutations
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err("branch-update recovery must never dispatch release".into())
        }
    }

    fn active_lease_message(
        run_id: &str,
        owner: &str,
        mode: DeliveryLeaseMode,
        claim_epoch: i64,
        progress_revision: i64,
        lease_expires_at: i64,
    ) -> String {
        format!(
            "delivery run already has an active invocation; attach to the existing objective instead of starting a concurrent worktree mutation {}",
            ActiveDeliveryLease {
                run_id: run_id.into(),
                owner: owner.into(),
                mode,
                claim_epoch,
                reconciled_claim_epoch: if mode == DeliveryLeaseMode::Mutation {
                    claim_epoch
                } else {
                    claim_epoch - 1
                },
                progress_revision,
                lease_expires_at: Some(lease_expires_at),
                stage: None, status: None, canonical_pr_number: None,
                canonical_pr_url: None, wait_class: None,
            }
            .encode()
        )
    }

    #[test]
    fn m91_ci_attachment_reports_pr_without_stalling() {
        let message = format!("[delivery-lease-holder] {}", json!({
            "run_id": "synthetic-ci", "lease_owner": "synthetic-observer",
            "lease_mode": "mutation", "claim_epoch": 3, "reconciled_claim_epoch": 3,
            "progress_revision": 1, "lease_expires_at": 90000,
            "stage": "ci", "status": "waiting", "canonical_pr_number": 42,
            "canonical_pr_url": "https://example.invalid/pr/42", "wait_class": "ci_pending"
        }));
        for stage in ["ci", "merge", "merge_queue"] {
        for status in ["waiting", "running"] {
        let mut payload: Value = serde_json::from_str(message.split_once("] ").unwrap().1).unwrap();
        payload["stage"] = json!(stage);
        payload["status"] = json!(status);
        let message = format!("[delivery-lease-holder] {}", payload);
        for _ in 0..5 {
            let output = active_delivery_lease_output(&message, DeliveryCeiling::ThroughMerge, None, 1000);
            assert!(!output.is_error);
            let metadata = output.metadata.unwrap();
            assert_eq!(metadata["pr_number"], 42);
            assert_eq!(metadata["stage"], stage);
            assert_eq!(metadata["next_action"], if stage == "ci" { "observe_ci" } else { "observe_merge_queue" });
        }
        }
        }
    }

    #[test]
    fn already_running_reports_holder_mode_and_real_expiry() {
        reset_lease_attachment_ledger();
        let output = active_delivery_lease_output(
            &active_lease_message(
                "delivery-locked",
                "foreground:delivery:7",
                DeliveryLeaseMode::Mutation,
                5,
                42,
                61_500,
            ),
            DeliveryCeiling::ThroughRelease,
            None,
            1_500,
        );
        assert_eq!(output.status, ToolExecutionStatus::Waiting);
        assert!(!output.is_error);
        let metadata = output.metadata.expect("delivery metadata");
        assert_eq!(metadata["code"], "delivery_operation_already_running");
        assert_eq!(metadata["recoverable"], true);
        assert_eq!(metadata["lease_owner"], "foreground:delivery:7");
        assert_eq!(metadata["lease_mode"], "mutation");
        assert_eq!(metadata["lease_run_id"], "delivery-locked");
        assert_eq!(metadata["claim_epoch"], 5);
        assert_eq!(metadata["progress_revision"], 42);
        assert_eq!(metadata["lease_expires_at"], 61_500);
        assert_eq!(metadata["attachment_count"], 1);
        assert_eq!(
            metadata["retry_after_ms"], 60_000,
            "retry_after_ms must be time to lease expiry, not a hardcoded second"
        );
    }

    #[test]
    fn repeated_attachment_without_holder_progress_fails_closed() {
        reset_lease_attachment_ledger();
        let frozen = active_lease_message(
            "delivery-stalled",
            "foreground:delivery:8",
            DeliveryLeaseMode::Mutation,
            5,
            42,
            90_000,
        );
        for attachment in 1..MAX_LEASE_ATTACHMENTS_WITHOUT_PROGRESS {
            let output = active_delivery_lease_output(
                &frozen,
                DeliveryCeiling::ThroughRelease,
                None,
                1_000,
            );
            let metadata = output.metadata.expect("delivery metadata");
            assert_eq!(metadata["recoverable"], true);
            assert_eq!(metadata["attachment_count"], attachment as i64);
        }

        let stalled =
            active_delivery_lease_output(&frozen, DeliveryCeiling::ThroughRelease, None, 1_000);
        assert!(
            stalled.is_error,
            "a lease holder that never advances is a terminal failure, not a wait"
        );
        let metadata = stalled.metadata.expect("delivery metadata");
        assert_eq!(metadata["code"], "delivery_lease_holder_stalled");
        assert_eq!(metadata["recoverable"], false);
        assert_eq!(metadata["status"], "blocked");
        assert!(metadata["retry_after_ms"].is_null());
        assert_eq!(metadata["lease_owner"], "foreground:delivery:8");
        assert_eq!(metadata["lease_mode"], "mutation");

        // A holder that finally advances clears the ledger: waiting is honest
        // again rather than permanently poisoned by an earlier stall.
        let advanced = active_lease_message(
            "delivery-stalled",
            "foreground:delivery:8",
            DeliveryLeaseMode::Mutation,
            6,
            43,
            90_000,
        );
        let resumed =
            active_delivery_lease_output(&advanced, DeliveryCeiling::ThroughRelease, None, 1_000);
        assert!(!resumed.is_error);
        let metadata = resumed.metadata.expect("delivery metadata");
        assert_eq!(metadata["recoverable"], true);
        assert_eq!(metadata["attachment_count"], 1);
        assert_eq!(metadata["claim_epoch"], 6);
    }

    #[test]
    fn observe_only_holder_refusal_still_waits_rather_than_stalling() {
        reset_lease_attachment_ledger();
        let message = active_lease_message(
            "delivery-observe",
            "recovery-supervisor",
            DeliveryLeaseMode::Observe,
            16,
            3,
            91_000,
        );
        let output =
            active_delivery_lease_output(&message, DeliveryCeiling::ThroughRelease, None, 1_000);
        let metadata = output.metadata.expect("delivery metadata");
        assert_eq!(metadata["lease_mode"], "observe");
        assert_eq!(metadata["claim_epoch"], 16);
        assert_eq!(metadata["reconciled_claim_epoch"], 15);
    }

    #[test]
    fn foreground_delivery_lease_owner_is_unique_per_invocation() {
        let first = foreground_delivery_process_identity();
        let second = foreground_delivery_process_identity();
        assert_ne!(first.instance_id, second.instance_id);
        assert!(first.instance_id.contains(":delivery:"));
        assert!(second.instance_id.contains(":delivery:"));
    }

    #[test]
    fn cf_lease_stalled_report_names_owner_and_preserved_state() {
        let mut stalled = outcome("waiting");
        stalled.stage = "base_sync".into();
        stalled.branch = Some("synthetic-feature".into());
        stalled.commit_sha = Some("synthetic-head".into());
        let report = render_report(&stalled);
        assert!(report.contains("base_sync"));
        assert!(report.contains("谁能解开"));
        assert!(report.contains("synthetic-head"));
    }

    fn outcome(final_state: &str) -> DeliveryOutcome {
        DeliveryOutcome {
            steps: vec![StepResult {
                step: "ci".into(),
                status: if final_state == "blocked" {
                    "blocked"
                } else if final_state == "waiting" {
                    "waiting"
                } else {
                    "ok"
                }
                .into(),
                detail: "detail".into(),
            }],
            branch: Some("feature/x".into()),
            commit_sha: None,
            pr_url: None,
            pr_number: None,
            final_state: final_state.into(),
            stage: "ci".into(),
            code: if final_state == "blocked" {
                "delivery_ci_blocked"
            } else if final_state == "waiting" {
                "delivery_ci_waiting"
            } else {
                "delivery_ceiling_reached"
            }
            .into(),
            recoverable: matches!(final_state, "blocked" | "waiting"),
            recovery_class: if final_state == "blocked" {
                RecoveryClass::AgentActionRequired
            } else if final_state == "waiting" {
                RecoveryClass::WaitRetryable
            } else {
                RecoveryClass::None
            },
            retry_after_ms: (final_state == "waiting").then_some(30_000),
            next_action: matches!(final_state, "blocked" | "waiting")
                .then(|| "retry same PR".into()),
            reached_state: "local".into(),
            requested_ceiling: "through_release".into(),
            effective_ceiling: "through_release".into(),
            capability_gap: None,
            lowered_from_configured: None,
            release_receipt: None,
            summary: "summary".into(),
        }
    }

    #[test]
    fn blocked_report_bans_claiming_foreign_delivery() {
        // A blocked delivery must tell the model that any PR/merge/release it
        // later observes in the repo was produced by other executors — the
        // 2026-07-16 session claimed Codex's release as its own.
        let report = render_report(&outcome("blocked"));
        assert!(report.contains("不得归因"));
        assert!(report.contains("其他执行器"));
    }

    #[test]
    fn delivered_report_carries_no_attribution_warning() {
        let report = render_report(&outcome("delivered"));
        assert!(!report.contains("不得归因"));
    }

    #[test]
    fn m297_release_rubric_and_default() {
        for impact in ["primary_path_unusable", "data_integrity", "security_boundary", "exposed_in_release", "user_urgent", "complete_large_capability"] {
            let args = json!({"release_impact": impact, "release_impact_evidence": "confirmed test fixture"});
            assert_eq!(release_urgency_from_args(&args).unwrap(), Some(ReleaseUrgency::Immediate));
            assert_eq!(release_urgency_from_args(&json!({"release_impact": impact})).unwrap(), None);
        }
        for impact in ["cosmetic", "not_yet_shipped", "partial_capability"] {
            assert_eq!(release_urgency_from_args(&json!({"release_impact": impact, "release_impact_evidence": "confirmed"})).unwrap(), None);
        }
        let args = json!({"release_urgency": "default", "release_impact": "data_integrity", "release_impact_evidence": "confirmed"});
        let urgency = release_urgency_from_args(&args).unwrap();
        assert_eq!(delivery::append_release_urgency("fix: example".into(), urgency), "fix: example");
        let (body, _) = release_decision_body("Summary\n\nRelease-Urgency: default", &args, urgency);
        let body = delivery::normalize_pr_body_trailers(&body, urgency).body;
        assert!(!body.contains("Release-Urgency:"));
        assert!(body.contains("常规发布"));
    }

    #[test]
    fn release_urgency_parser_accepts_only_the_governed_values() {
        assert_eq!(
            parse_release_urgency("immediate"),
            Some(ReleaseUrgency::Immediate)
        );
        assert_eq!(parse_release_urgency("hold"), Some(ReleaseUrgency::Hold));
        assert_eq!(parse_release_urgency("soon"), None);
        assert!(
            release_urgency_from_args(&json!({"release_urgency": "soon"}))
                .unwrap_err()
                .contains("未执行任何交付动作")
        );
        assert!(release_urgency_from_args(&json!({"release_urgency": 1})).is_err());
        assert_eq!(release_urgency_from_args(&json!({})).unwrap(), None);
    }

    #[test]
    fn delivery_defaults_to_autonomous_completion_unless_explicitly_disabled() {
        assert!(autonomous_completion_from_args(&json!({})));
        assert!(autonomous_completion_from_args(&json!({
            "autonomous_completion": true
        })));
        assert!(!autonomous_completion_from_args(&json!({
            "autonomous_completion": false
        })));
    }

    #[test]
    fn system_owned_recovery_never_projects_as_a_blocked_tool() {
        let output = tool_output_for_outcome(&outcome("blocked"));
        assert_eq!(output.status, ToolExecutionStatus::Waiting);
        assert!(!output.is_error, "system-owned recovery is active work");
        assert!(output.content.contains("交付状态: recovering"));
        assert!(!output.content.contains("交付结果: blocked"));
        let metadata = output.metadata.expect("delivery metadata");
        assert_eq!(metadata["status"], "recovering");
        assert_eq!(metadata["delivery_state"], "blocked");
        assert_eq!(metadata["recoverable"], true);
        assert_eq!(metadata["decision_type"], "system_owned");
        assert_eq!(metadata["requires_user_continue"], false);
        assert_eq!(metadata["requested_ceiling"], "through_release");
        assert_eq!(metadata["effective_ceiling"], "through_release");
        assert_eq!(metadata["reached_state"], "local");
    }

    #[test]
    fn genuine_core_input_still_projects_as_blocked() {
        let mut core_input = outcome("blocked");
        core_input.recoverable = false;
        core_input.recovery_class = RecoveryClass::CoreInputRequired;
        let output = tool_output_for_outcome(&core_input);
        assert_eq!(output.status, ToolExecutionStatus::Blocked);
        assert_eq!(
            output.metadata.expect("delivery metadata")["decision_type"],
            "core_input_required"
        );
    }

    #[test]
    fn retryable_wait_has_a_distinct_tool_status_and_matching_report() {
        let output = tool_output_for_outcome(&outcome("waiting"));
        assert_eq!(output.status, ToolExecutionStatus::Waiting);
        assert!(!output.is_error);
        assert!(output.content.contains("交付结果: waiting"));
        assert!(output.content.contains("用户无需回复『继续』"));
        let metadata = output.metadata.expect("delivery metadata");
        assert_eq!(metadata["status"], "waiting");
        assert_eq!(metadata["recovery_class"], "wait_retryable");
        assert_eq!(metadata["retry_after_ms"], 30_000);
    }

    #[test]
    fn contradictory_delivery_contract_fails_closed() {
        let mut invalid = outcome("delivered");
        invalid.recoverable = true;
        invalid.recovery_class = RecoveryClass::WaitRetryable;
        invalid.retry_after_ms = Some(30_000);

        let output = tool_output_for_outcome(&invalid);

        assert_eq!(output.status, ToolExecutionStatus::Error);
        assert!(output.is_error);
        assert_eq!(
            output.metadata.expect("contract error metadata")["code"],
            "delivery_contract_invalid"
        );

        let mut zero_delay_wait = outcome("waiting");
        zero_delay_wait.retry_after_ms = Some(0);
        let output = tool_output_for_outcome(&zero_delay_wait);
        assert_eq!(output.status, ToolExecutionStatus::Error);
        assert!(output.is_error);
    }

    #[tokio::test]
    async fn m315b_thin_midflight_rate_limit_waits_without_reporting_failure() {
        let db = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1)
            .connect("sqlite::memory:").await.unwrap();
        let mut ctx = ExecCtx::new(std::path::PathBuf::from("."), Some(db.clone()));
        ctx.session_id = Some("synthetic-midflight".into());
        let output = super::super::delivery_thin::finish_result(
            Err("HTTP 429: API rate limit exceeded".into()), &ctx, json!({"gh_calls": 2}), 100, Some(381),
        ).await.unwrap();
        assert_eq!(output.status, ToolExecutionStatus::Waiting);
        assert_eq!(output.metadata.unwrap()["resume_at"], 381);
        assert_eq!(crate::agent::retired_schedule_fixture::pending_count(&db, "synthetic-midflight").await, 0);
    }

    #[tokio::test]
    async fn m322_quota_wait_reports_reset_without_a_wake() {
        let db = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1)
            .connect("sqlite::memory:").await.unwrap();
        let mut ctx = ExecCtx::new(std::path::PathBuf::from("."), Some(db.clone()));
        ctx.session_id = Some("synthetic-quota".into());
        ctx.root_turn_id = Some("synthetic-turn".into());
        for now in [100, 101] {
            let output = wait_for_github_quota(&ctx, now, 381).await.unwrap();
            assert_eq!(output.status, ToolExecutionStatus::Waiting);
        }
        assert_eq!(crate::agent::retired_schedule_fixture::pending_count(&db, "synthetic-quota").await, 0);
    }

    #[tokio::test]
    async fn session_delivery_reference_is_durable_and_replaced_by_latest_pr() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE session_delivery_refs (
                session_id TEXT PRIMARY KEY, branch TEXT NOT NULL,
                pr_number INTEGER NOT NULL, pr_url TEXT NOT NULL,
                commit_sha TEXT, updated_at TEXT NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        let mut first = outcome("delivered");
        first.pr_number = Some(7);
        first.pr_url = Some("https://github.com/acme/repo/pull/7".into());
        first.commit_sha = Some("head-7".into());
        persist_delivery_ref(&pool, "session-1", &first)
            .await
            .unwrap();

        let mut latest = first.clone();
        latest.branch = Some("feature/latest".into());
        latest.pr_number = Some(8);
        latest.pr_url = Some("https://github.com/acme/repo/pull/8".into());
        latest.commit_sha = Some("head-8".into());
        persist_delivery_ref(&pool, "session-1", &latest)
            .await
            .unwrap();

        let row: (String, i64, String) = sqlx::query_as(
            "SELECT branch, pr_number, commit_sha FROM session_delivery_refs WHERE session_id = ?",
        )
        .bind("session-1")
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row, ("feature/latest".into(), 8, "head-8".into()));
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM session_delivery_refs")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn incomplete_or_noop_delivery_never_projects_business_completed() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        delivery_run::ensure_schema(&pool).await.unwrap();
        let process = ProcessIdentity::new("process", "1.79.1", "17901");
        let run = NewDeliveryRun {
            id: "arbiter-run".into(),
            objective_id: "objective-opaque-arbiter".into(),
            run_kind: "chat_delivery".into(),
            session_id: Some("session".into()),
            root_turn_id: Some("turn".into()),
            task_segment_id: Some("objective".into()),
            task_id: None,
            workspace_path: "/workspace".into(),
            worktree_identity: "worktree:arbiter".into(),
            repo_identity: "repo".into(),
            base_branch: "main".into(),
            head_branch: "feature/x".into(),
            change_set_digest: "digest".into(),
            expected_head_sha: "abc".into(),
            canonical_pr_number: None,
            canonical_pr_url: None,
            canonical_head_sha: None,
            requested_ceiling: "through_release".into(),
            reached_ceiling: "local".into(),
            stage: "preflight".into(),
            status: "running".into(),
            wait_class: None,
            next_action: Some("deliver".into()),
            next_action_authorized: true,
            autonomous_completion: true,
        };
        let claim_epoch = delivery_run::create_delivery_run(
            &pool,
            &run,
            &process,
            chrono::Utc::now().timestamp_millis(),
            DELIVERY_LEASE_TTL_MS,
        )
        .await
        .unwrap();
        let mut prepared = PreparedDurableRun {
            id: run.id,
            process,
            claim_epoch,
            objective_id: run.objective_id,
            workspace_path: run.workspace_path.into(),
            worktree_identity: run.worktree_identity,
            repo_identity: run.repo_identity,
            change_set_digest: run.change_set_digest,
            expected_head_sha: "abc".into(),
            head_branch: "feature/x".into(),
        };

        let mut incomplete = outcome("delivered");
        incomplete.requested_ceiling = "through_release".into();
        incomplete.reached_state = "local".into();
        persist_durable_outcome(&pool, &mut prepared, &incomplete)
            .await
            .unwrap();
        let status: String =
            sqlx::query_scalar("SELECT status FROM delivery_runs WHERE id='arbiter-run'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(status, "awaiting_completion_arbitration");

        let mut evidence_candidate = outcome("delivered");
        evidence_candidate.requested_ceiling = "through_release".into();
        evidence_candidate.reached_state = "live_verified".into();
        evidence_candidate.commit_sha = Some("abc".into());
        evidence_candidate.pr_number = Some(42);
        evidence_candidate.pr_url = Some("https://example.invalid/pr/42".into());
        persist_durable_outcome(&pool, &mut prepared, &evidence_candidate)
            .await
            .unwrap();
        let status: String =
            sqlx::query_scalar("SELECT status FROM delivery_runs WHERE id='arbiter-run'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            status, "awaiting_completion_arbitration",
            "DeliveryRun may project evidence but only CompletionArbiter may complete the Objective"
        );

        let mut noop = outcome("noop");
        noop.requested_ceiling = "through_release".into();
        noop.reached_state = "local".into();
        persist_durable_outcome(&pool, &mut prepared, &noop)
            .await
            .unwrap();
        let status: String =
            sqlx::query_scalar("SELECT status FROM delivery_runs WHERE id='arbiter-run'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(status, "awaiting_completion_arbitration");
    }

    #[tokio::test]
    async fn external_state_uncertainty_remains_system_owned_in_durable_projection() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        delivery_run::ensure_schema(&pool).await.unwrap();
        let process = ProcessIdentity::new("process", "1.79.2", "17902");
        let run = NewDeliveryRun {
            id: "external-uncertainty-run".into(),
            objective_id: "objective-opaque-external-uncertainty".into(),
            run_kind: "deliver_changes".into(),
            session_id: Some("session".into()),
            root_turn_id: Some("turn".into()),
            task_segment_id: Some("segment".into()),
            task_id: None,
            workspace_path: "/workspace".into(),
            worktree_identity: "worktree:external-uncertainty".into(),
            repo_identity: "repo:external-uncertainty".into(),
            base_branch: "main".into(),
            head_branch: "feature/x".into(),
            change_set_digest: "digest".into(),
            expected_head_sha: "abc".into(),
            canonical_pr_number: None,
            canonical_pr_url: None,
            canonical_head_sha: None,
            requested_ceiling: "through_release".into(),
            reached_ceiling: "local".into(),
            stage: "delivery".into(),
            status: "running".into(),
            wait_class: None,
            next_action: Some("observe_only_reconcile".into()),
            next_action_authorized: true,
            autonomous_completion: true,
        };
        let now = chrono::Utc::now().timestamp_millis();
        let claim_epoch = delivery_run::create_delivery_run(&pool, &run, &process, now, 60_000)
            .await
            .unwrap();
        let mut prepared = PreparedDurableRun {
            id: run.id,
            process,
            claim_epoch,
            objective_id: run.objective_id,
            workspace_path: run.workspace_path.into(),
            worktree_identity: run.worktree_identity,
            repo_identity: run.repo_identity,
            change_set_digest: run.change_set_digest,
            expected_head_sha: run.expected_head_sha,
            head_branch: run.head_branch,
        };
        let mut uncertain = outcome("waiting");
        uncertain.recovery_class = RecoveryClass::ExternalStateUncertain;
        uncertain.code = "delivery_mutation_uncertain".into();
        uncertain.next_action = Some("observe_only_reconcile".into());

        persist_durable_outcome(&pool, &mut prepared, &uncertain)
            .await
            .unwrap();
        let (status, wait_class, next_action): (String, Option<String>, Option<String>) =
            sqlx::query_as(
                "SELECT status, wait_class, next_action FROM delivery_runs
                 WHERE id='external-uncertainty-run'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, "waiting");
        assert_eq!(wait_class.as_deref(), Some("external_state_uncertain"));
        assert_eq!(next_action.as_deref(), Some("observe_only_reconcile"));
    }

    #[test]
    fn identity_revision_receipt_binds_stable_repo_and_worktree() {
        let prepared = PreparedDurableRun {
            id: "run".into(),
            process: ProcessIdentity::new("process", "1.79.2", "17902"),
            claim_epoch: 1,
            objective_id: "objective-opaque-revision".into(),
            workspace_path: "/workspace".into(),
            worktree_identity: "worktree:a".into(),
            repo_identity: "repo:a".into(),
            change_set_digest: "digest-before".into(),
            expected_head_sha: "aaa".into(),
            head_branch: "feature".into(),
        };

        assert!(build_delivery_identity_revision(
            &prepared,
            "repo:a",
            "worktree:a",
            "aaa",
            "digest-before",
        )
        .unwrap()
        .is_none());
        assert!(build_delivery_identity_revision(
            &prepared,
            "repo:b",
            "worktree:a",
            "bbb",
            "digest-after",
        )
        .is_err());

        let receipt = build_delivery_identity_revision(
            &prepared,
            "repo:a",
            "worktree:a",
            "bbb",
            "digest-after",
        )
        .unwrap()
        .expect("a new observed head requires a receipt");
        assert_eq!(receipt.objective_id, "objective-opaque-revision");
        assert_eq!(receipt.previous_expected_head_sha, "aaa");
        assert_eq!(receipt.next_expected_head_sha, "bbb");
        assert_eq!(receipt.next_change_set_digest, "digest-after");
        assert!(receipt.receipt_id.starts_with("sha256:"));
    }

    /// Gating `gh --watch` only works if the sanctioned alternative is
    /// discoverable. `through_ci_green` already waits for CI with backoff, but
    /// nothing said so — so the model reached for `--watch` and burned the
    /// quota (2026-08-03/04). Deny without an alternative just moves the bypass.
    #[test]
    fn the_schema_hands_ci_waiting_to_a_background_watch() {
        // CF-BG-R1/R2 取代了旧契约：交付工具不再自己 `WAIT for CI`，而是立刻
        // 返回 `waiting`，由 agent 用后台任务监视。旧断言（"WAIT for CI"）正是
        // 真机上 background_tasks 表 0 行的原因，因此按规格改为断言新契约。
        let schema = definition().function.parameters.to_string();
        assert!(schema.contains("through_ci_green"));
        assert!(
            schema.contains("never blocks on CI"),
            "the ceiling doc must say the tool hands the wait back: {schema}"
        );
        assert!(
            schema.contains("background_task_start"),
            "and must name the background watch that replaces it: {schema}"
        );
        assert!(
            schema.contains("--watch") && schema.contains("180"),
            "and must name the recommended command shape and quota floor: {schema}"
        );
    }

    #[test]
    fn startup_resumes_authorized_system_owned_states_without_requiring_autonomous_flag() {
        let claimed = |status: &str, authorized: bool| delivery_run::ClaimedRecovery {
            run_id: "run".into(),
            claim_epoch: 1,
            objective_id: "objective-opaque-supervisor".into(),
            workspace_path: "/workspace".into(),
            worktree_identity: "worktree:run".into(),
            repo_identity: "repo".into(),
            base_branch: "main".into(),
            head_branch: "feature".into(),
            change_set_digest: "digest".into(),
            expected_head_sha: "abc".into(),
            requested_ceiling: "through_release".into(),
            autonomous_completion: false,
            canonical_pr_number: Some(1),
            canonical_pr_url: Some("https://example.invalid/pr/1".into()),
            canonical_head_sha: Some("abc".into()),
            pr_title_intent: None,
            pr_body_intent: None,
            reached_ceiling: "pr_open".into(),
            stage: "ci".into(),
            status: status.into(),
            wait_class: Some("wait_retryable".into()),
            next_action: Some("observe_ci".into()),
            next_action_authorized: authorized,
            failure_signature: None,
            stage_attempt: 0,
            progress_revision: 1,
            action: delivery_run::RecoveryAction::ObserveOnly,
        };

        assert!(should_resume_claimed_delivery(&claimed("running", true)));
        assert!(should_resume_claimed_delivery(&claimed("waiting", true)));
        assert!(should_resume_claimed_delivery(&claimed(
            "platform_incident",
            true
        )));
        assert!(should_resume_claimed_delivery(&claimed(
            "agent_action_required",
            true
        )));
        assert!(should_resume_claimed_delivery(&claimed(
            "failed_internal",
            true
        )));
        assert!(should_resume_claimed_delivery(&claimed(
            "awaiting_completion_arbitration",
            true
        )));
        assert!(!should_resume_claimed_delivery(&claimed(
            "platform_incident",
            false
        )));
        assert!(!should_resume_claimed_delivery(&claimed("waiting", false)));
        assert!(!should_resume_claimed_delivery(&claimed(
            "core_input_required",
            true
        )));
        assert!(!should_resume_claimed_delivery(&claimed(
            "needs_business_decision",
            true
        )));
    }

    #[test]
    fn local_takeover_identity_conflict_has_a_stable_bounded_recovery_signature() {
        let claimed = delivery_run::ClaimedRecovery {
            run_id: "identity-conflict-run".into(),
            claim_epoch: 7,
            objective_id: "objective-opaque-identity-conflict".into(),
            workspace_path: "/workspace".into(),
            worktree_identity: "worktree:identity-conflict".into(),
            repo_identity: "repo:identity-conflict".into(),
            base_branch: "main".into(),
            head_branch: "feature/identity-conflict".into(),
            change_set_digest: "sha256:persisted".into(),
            expected_head_sha: "abc".into(),
            requested_ceiling: "through_release".into(),
            autonomous_completion: true,
            canonical_pr_number: Some(411),
            canonical_pr_url: Some("https://example.invalid/pull/411".into()),
            canonical_head_sha: Some("abc".into()),
            pr_title_intent: None,
            pr_body_intent: None,
            reached_ceiling: "pr_open".into(),
            stage: "takeover_reconciliation".into(),
            status: "platform_incident".into(),
            wait_class: Some("external_state_uncertain".into()),
            next_action: Some("observe_only_reconcile".into()),
            next_action_authorized: true,
            failure_signature: None,
            stage_attempt: 0,
            progress_revision: 1,
            action: delivery_run::RecoveryAction::ObserveOnly,
        };

        let observation = local_takeover_identity_conflict_observation(&claimed);
        assert_eq!(observation.status, "waiting", "R7: replay identity conflict is not a platform incident");
        assert_eq!(
            observation.wait_class.as_deref(),
            Some("delivery_identity_conflict")
        );
        assert_eq!(
            observation.next_action.as_deref(),
            Some("await_system_capability_change")
        );
        assert_eq!(
            observation.failure_signature.as_deref(),
            Some("takeover_reconciliation:delivery_identity_conflict")
        );
        assert_eq!(observation.expected_head_sha, "abc");
        assert_eq!(observation.canonical_pr_number, Some(411));
    }

    /// A synthetic repo + fake remote for the "base advanced mid-delivery" case:
    /// a bare origin, `main`, and a managed feature branch with one committed
    /// change. `origin/main` can then be advanced and merged into the managed
    /// branch exactly as the delivery instruction tells the agent to do.
    fn u22_base_advanced_repo() -> (std::path::PathBuf, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "codefactory-u22-base-advanced-{}",
            uuid::Uuid::new_v4()
        ));
        let origin = root.join("origin.git");
        let worktree = root.join("worktree");
        std::fs::create_dir_all(&origin).unwrap();
        recovery_git(&origin, &["init", "--bare", "-q"]);
        std::fs::create_dir_all(&worktree).unwrap();
        recovery_git(&worktree, &["init", "-q"]);
        recovery_git(&worktree, &["config", "user.name", "Fixture"]);
        recovery_git(
            &worktree,
            &["config", "user.email", "fixture@example.invalid"],
        );
        std::fs::write(worktree.join("README.md"), "# fixture\n").unwrap();
        recovery_git(&worktree, &["add", "README.md"]);
        recovery_git(&worktree, &["commit", "-q", "-m", "chore: base"]);
        recovery_git(&worktree, &["branch", "-M", "main"]);
        recovery_git(
            &worktree,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        recovery_git(&worktree, &["push", "-q", "-u", "origin", "main"]);
        recovery_git(&worktree, &["checkout", "-q", "-b", "fix/u22-base-advanced"]);
        std::fs::write(worktree.join("work.txt"), "the change\n").unwrap();
        recovery_git(&worktree, &["add", "work.txt"]);
        recovery_git(&worktree, &["commit", "-q", "-m", "feat: the change"]);
        (root, worktree)
    }

    /// Advance `origin/main` by one commit (the mid-delivery base move) and merge
    /// it into the managed branch, producing a merge commit whose first parent
    /// is the pre-merge head. Returns the resulting (post-merge) HEAD.
    fn u22_advance_base_and_merge(worktree: &std::path::Path) -> String {
        let main_tip = recovery_git(worktree, &["rev-parse", "origin/main"]);
        let tree = recovery_git(worktree, &["rev-parse", "origin/main^{tree}"]);
        let advanced = recovery_git(
            worktree,
            &[
                "commit-tree",
                &tree,
                "-p",
                &main_tip,
                "-m",
                "chore: main advances",
            ],
        );
        let refspec = format!("+{advanced}:refs/heads/main");
        recovery_git(worktree, &["push", "-q", "origin", &refspec]);
        recovery_git(worktree, &["fetch", "-q", "origin"]);
        recovery_git(
            worktree,
            &[
                "merge",
                "-q",
                "--no-edit",
                "-m",
                "Merge branch 'main' into feature",
                "origin/main",
            ],
        );
        recovery_git(worktree, &["rev-parse", "HEAD"])
    }

    async fn u22_pool() -> sqlx::SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        delivery_run::ensure_schema(&pool).await.unwrap();
        sqlx::query(
            "CREATE TABLE objectives (
                id TEXT PRIMARY KEY,
                delivery_run_id TEXT,
                status TEXT NOT NULL,
                failure_code TEXT,
                recovery_owner TEXT,
                remediation_id TEXT,
                next_observation_at INTEGER,
                requires_user_action INTEGER NOT NULL DEFAULT 0,
                updated_at INTEGER NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    async fn u22_seed_objective(pool: &sqlx::SqlitePool, run_id: &str, objective_id: &str) {
        sqlx::query(
            "INSERT INTO objectives (id, delivery_run_id, status, updated_at)
             VALUES (?, ?, 'active', 0)",
        )
        .bind(objective_id)
        .bind(run_id)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn u22_create_run(
        pool: &sqlx::SqlitePool,
        worktree: &std::path::Path,
        run_id: &str,
        objective_id: &str,
        expected_head_sha: &str,
        canonical_pr: Option<(i64, &str)>,
    ) -> i64 {
        let (repo, _) = delivery::resolve_delivery_repo(
            worktree,
            Some("main"),
            Some("fix/u22-base-advanced"),
        )
        .unwrap();
        let observed = delivery::capture_delivery_identity(&repo).unwrap();
        let run = NewDeliveryRun {
            id: run_id.into(),
            objective_id: objective_id.into(),
            run_kind: "deliver_changes".into(),
            session_id: Some("session".into()),
            root_turn_id: Some("turn".into()),
            task_segment_id: Some("segment".into()),
            task_id: None,
            workspace_path: worktree.to_string_lossy().into_owned(),
            worktree_identity: observed.worktree_identity,
            repo_identity: observed.repo_identity,
            base_branch: "main".into(),
            head_branch: "fix/u22-base-advanced".into(),
            change_set_digest: observed.change_set_digest,
            expected_head_sha: expected_head_sha.into(),
            canonical_pr_number: canonical_pr.map(|(number, _)| number),
            canonical_pr_url: canonical_pr.map(|(_, url)| url.to_string()),
            canonical_head_sha: None,
            requested_ceiling: "pr_only".into(),
            reached_ceiling: "local".into(),
            stage: "preflight".into(),
            status: "running".into(),
            wait_class: None,
            next_action: Some("deliver".into()),
            next_action_authorized: true,
            autonomous_completion: true,
        };
        let owner = ProcessIdentity::new(&format!("u22-owner-{run_id}"), "test", "test");
        let now = chrono::Utc::now().timestamp_millis();
        delivery_run::create_delivery_run(pool, &run, &owner, now, 90_000)
            .await
            .unwrap()
    }

    async fn u22_expire_and_claim(
        pool: &sqlx::SqlitePool,
        run_id: &str,
        process: &ProcessIdentity,
    ) -> delivery_run::ClaimedRecovery {
        let now = chrono::Utc::now().timestamp_millis();
        sqlx::query("UPDATE delivery_runs SET lease_expires_at=? WHERE id=?")
            .bind(now - 1)
            .bind(run_id)
            .execute(pool)
            .await
            .unwrap();
        delivery_run::plan_startup_recovery(pool, process, now + 1, 90_000)
            .await
            .unwrap()
            .claimed
            .into_iter()
            .next()
            .expect("the expired authorized run is claimed once")
    }

    async fn u22_identity_revision_count(pool: &sqlx::SqlitePool, run_id: &str) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM delivery_identity_revisions WHERE run_id=?")
            .bind(run_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn u22_run_state(
        pool: &sqlx::SqlitePool,
        run_id: &str,
    ) -> (String, Option<String>, Option<String>) {
        sqlx::query_as(
            "SELECT expected_head_sha, wait_class, failure_code FROM delivery_runs WHERE id=?",
        )
        .bind(run_id)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    fn u22_snapshot(claimed: &delivery_run::ClaimedRecovery) -> DeliveryIdentitySnapshot {
        DeliveryIdentitySnapshot {
            repo_identity: claimed.repo_identity.clone(),
            worktree_identity: claimed.worktree_identity.clone(),
            head_sha: claimed.expected_head_sha.clone(),
            change_set_digest: claimed.change_set_digest.clone(),
        }
    }

    #[tokio::test]
    async fn foreground_readmission_reconciles_before_first_mutation() {
        let (root, worktree) = u22_base_advanced_repo();
        let pool = u22_pool().await;
        let id = "foreground-readmission";
        let objective = "objective-foreground-readmission";
        u22_seed_objective(&pool, id, objective).await;
        let head = recovery_git(&worktree, &["rev-parse", "HEAD"]);
        u22_create_run(&pool, &worktree, id, objective, &head, None).await;
        let process = ProcessIdentity::new("synthetic-restarted-owner", "test", "test");
        let claimed = u22_expire_and_claim(&pool, id, &process).await;
        let prepared = PreparedDurableRun {
            id: id.into(), process: process.clone(), claim_epoch: claimed.claim_epoch,
            objective_id: objective.into(), workspace_path: worktree.clone(),
            worktree_identity: claimed.worktree_identity, repo_identity: claimed.repo_identity,
            change_set_digest: claimed.change_set_digest, expected_head_sha: head.clone(),
            head_branch: claimed.head_branch,
        };
        let now = chrono::Utc::now().timestamp_millis();
        assert!(!delivery_run::verify_delivery_mutation_permit(&pool, id, &process, prepared.claim_epoch, now).await.unwrap());
        reconcile_foreground_claim::<LocalCommitRecoveryRemote>(&pool, &prepared, None).await.unwrap();
        assert!(delivery_run::verify_delivery_mutation_permit(&pool, id, &process, prepared.claim_epoch,
            chrono::Utc::now().timestamp_millis()).await.unwrap());
        assert_eq!(recovery_git(&worktree, &["rev-parse", "HEAD"]), head);
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM delivery_mutation_intents WHERE run_id=?")
            .bind(id).fetch_one(&pool).await.unwrap();
        assert_eq!(count, 0, "reconciliation must dispatch no mutation");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A read-only provider observer whose canonical PR has moved to a foreign
    /// head: the advance is legitimate locally, but the PR head is not ours.
    struct ForeignPrHeadRemote {
        foreign_head: String,
    }

    impl delivery::DeliveryRemote for ForeignPrHeadRemote {
        fn capabilities(&self) -> delivery::DeliveryCapabilities {
            delivery::DeliveryCapabilities {
                review: true,
                ..delivery::DeliveryCapabilities::default()
            }
        }

        async fn open_or_get_pr(
            &self,
            _title: &str,
            _body: &str,
            _head: &str,
            _base: &str,
            _expected_head_sha: &str,
            _mutation_permit: Option<&delivery::DeliveryMutationPermit>,
        ) -> std::result::Result<delivery::DeliveryPr, String> {
            Err("takeover observation is read-only".into())
        }

        async fn ci_status(&self, _sha: &str) -> std::result::Result<delivery::CiStatus, String> {
            Err("takeover observation does not inspect CI".into())
        }

        async fn merge_pr(
            &self,
            _number: u64,
            _method: crate::config::settings::MergeMethod,
            _commit_message: Option<&delivery::MergeCommitMessage>,
            _expected_head: &str,
            _mutation_permit: Option<&delivery::DeliveryMutationPermit>,
        ) -> std::result::Result<delivery::MergeRequestResult, String> {
            Err("takeover observation must never merge".into())
        }

        async fn trigger_release(
            &self,
            _head_sha: &str,
            _mutation_permit: Option<&delivery::DeliveryMutationPermit>,
        ) -> std::result::Result<String, String> {
            Err("takeover observation must never release".into())
        }

        async fn observe_merge(
            &self,
            _number: u64,
            _expected_head: &str,
        ) -> std::result::Result<delivery::MergeObservation, String> {
            Ok(delivery::MergeObservation::HeadChanged {
                actual_head: self.foreign_head.clone(),
            })
        }
    }

    /// M118/R1 fixture: a read-only provider whose canonical PR head is the
    /// two-parent merge commit the merge queue's `update-branch` writes. Only
    /// the M115b policy can prove that head; plain equality cannot.
    struct M118PrRemote {
        head: String,
        title: String,
        body: String,
        explained: bool,
    }

    impl delivery::DeliveryRemote for M118PrRemote {
        fn capabilities(&self) -> delivery::DeliveryCapabilities {
            delivery::DeliveryCapabilities::default()
        }

        async fn open_or_get_pr(
            &self,
            _title: &str,
            _body: &str,
            _head: &str,
            _base: &str,
            _expected_head_sha: &str,
            _mutation_permit: Option<&delivery::DeliveryMutationPermit>,
        ) -> std::result::Result<delivery::DeliveryPr, String> {
            Err("reconciliation observation is read-only".into())
        }

        fn head_is_explained(&self, known: &str, observed: &str) -> bool {
            observed == known || (self.explained && observed == self.head)
        }

        async fn ci_status(&self, _sha: &str) -> std::result::Result<delivery::CiStatus, String> {
            Err("reconciliation does not inspect CI".into())
        }

        async fn merge_pr(
            &self,
            _number: u64,
            _method: crate::config::settings::MergeMethod,
            _commit_message: Option<&delivery::MergeCommitMessage>,
            _expected_head: &str,
            _mutation_permit: Option<&delivery::DeliveryMutationPermit>,
        ) -> std::result::Result<delivery::MergeRequestResult, String> {
            Err("reconciliation must never merge".into())
        }

        async fn trigger_release(
            &self,
            _head_sha: &str,
            _mutation_permit: Option<&delivery::DeliveryMutationPermit>,
        ) -> std::result::Result<String, String> {
            Err("reconciliation must never release".into())
        }

        async fn observe_open_pr(
            &self,
            _head: &str,
            _base: &str,
        ) -> std::result::Result<delivery::OpenPrObservation, String> {
            Ok(delivery::OpenPrObservation::Open(delivery::OpenPrState {
                pr: delivery::DeliveryPr {
                    number: 743,
                    url: "https://example.invalid/pr/743".into(),
                    title: self.title.clone(),
                    body: self.body.clone(),
                },
                head_branch: "feature".into(),
                base_branch: "main".into(),
                head_sha: Some(self.head.clone()),
            }))
        }
    }

    async fn m118_run_with_open_pr_intent(
        run_id: &str,
    ) -> (sqlx::SqlitePool, ProcessIdentity, delivery_run::ClaimedRecovery) {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        delivery_run::ensure_schema(&pool).await.unwrap();
        let owner = ProcessIdentity::new("process-m118", "test", "test");
        let now = chrono::Utc::now().timestamp_millis();
        let run = NewDeliveryRun {
            id: run_id.into(),
            objective_id: format!("objective-{run_id}"),
            run_kind: "deliver_changes".into(),
            session_id: Some("session-m118".into()),
            root_turn_id: Some("turn-m118".into()),
            task_segment_id: None,
            task_id: None,
            workspace_path: "/workspace".into(),
            worktree_identity: "worktree:m118".into(),
            repo_identity: "repo:m118".into(),
            base_branch: "main".into(),
            head_branch: "feature".into(),
            change_set_digest: "digest".into(),
            expected_head_sha: "aaaa".into(),
            canonical_pr_number: Some(743),
            canonical_pr_url: Some("https://example.invalid/pr/743".into()),
            canonical_head_sha: Some("aaaa".into()),
            requested_ceiling: "through_merge".into(),
            reached_ceiling: "pr_open".into(),
            stage: "pr".into(),
            status: "waiting".into(),
            wait_class: Some("external_state_uncertain".into()),
            next_action: Some("observe_only_reconcile".into()),
            next_action_authorized: true,
            autonomous_completion: true,
        };
        let epoch = delivery_run::create_delivery_run(&pool, &run, &owner, now, 60_000)
            .await
            .unwrap();
        let operation_key = delivery::external_operation_key(
            "provider_pr_open_or_get",
            &["fix: synthetic", "body", "feature", "main", "aaaa"],
        );
        assert!(delivery_run::begin_delivery_mutation_intent(
            &pool,
            "m118-pr-intent",
            run_id,
            &owner,
            epoch,
            "provider_pr_open_or_get",
            &operation_key,
            Some("{}"),
            now + 1,
        )
        .await
        .unwrap());
        assert!(delivery_run::mark_delivery_mutation_intent_unknown(
            &pool,
            "m118-pr-intent",
            &owner,
            epoch,
            Some(r#"{"classification":"timeout"}"#),
            now + 2,
        )
        .await
        .unwrap());
        sqlx::query("UPDATE delivery_runs SET lease_expires_at=? WHERE id=?")
            .bind(now - 1)
            .bind(run_id)
            .execute(&pool)
            .await
            .unwrap();
        let competitor = ProcessIdentity::new("process-m118-recovery", "test", "test");
        let plan = delivery_run::plan_startup_recovery(&pool, &competitor, now + 3, 60_000)
            .await
            .unwrap();
        let claimed = plan
            .claimed
            .into_iter()
            .find(|claimed| claimed.run_id == run_id)
            .expect("the expired run is claimable");
        (pool, competitor, claimed)
    }

    fn m118_takeover() -> delivery::DeliveryTakeoverObservation {
        delivery::DeliveryTakeoverObservation {
            identity: DeliveryIdentitySnapshot {
                repo_identity: "repo:m118".into(),
                worktree_identity: "worktree:m118".into(),
                head_sha: "aaaa".into(),
                change_set_digest: "digest".into(),
            },
            remote_head_sha: None,
            canonical_pr_number: None,
            canonical_pr_url: None,
            canonical_head_sha: None,
        }
    }

    /// M118/R1 (field shape of PR #743): the unresolved-PR reconciler must ask
    /// the unified policy, not compare heads. A queue-synced head is proven and
    /// continues; a foreign head still fails closed with the same diagnostic.
    #[tokio::test]
    async fn m118_queue_synced_pr_head_is_proven_instead_of_compared() {
        let (pool, owner, claimed) = m118_run_with_open_pr_intent("m118-queue-head").await;
        let mut takeover = m118_takeover();

        let foreign = M118PrRemote {
            head: "cccc".into(),
            title: "fix: synthetic".into(),
            body: "body".into(),
            explained: false,
        };
        let error = reconcile_unresolved_delivery_mutation_intents(
            &pool,
            &claimed,
            &owner,
            Some(&foreign),
            &mut takeover,
        )
        .await
        .expect_err("a head the policy cannot prove must still fail closed");
        assert!(
            error
                .to_string()
                .contains("does not prove the persisted delivery head"),
            "{error}"
        );
        assert!(takeover.canonical_pr_number.is_none());

        let queue = M118PrRemote {
            head: "bbbb".into(),
            title: "fix: synthetic".into(),
            body: "body".into(),
            explained: true,
        };
        reconcile_unresolved_delivery_mutation_intents(
            &pool,
            &claimed,
            &owner,
            Some(&queue),
            &mut takeover,
        )
        .await
        .expect("the queue-synced head is this delivery's own head");
        assert_eq!(takeover.canonical_pr_number, Some(743));
        assert_eq!(
            takeover.canonical_pr_url.as_deref(),
            Some("https://example.invalid/pr/743")
        );
        assert_eq!(takeover.canonical_head_sha.as_deref(), Some("aaaa"));
    }

    /// M118/R2 (field shape of PR #742): once the PR is merged, later head drift
    /// must settle as merged instead of parking an already-shipped objective as
    /// failed. Without a merge the same conflict keeps its bounded fail-closed
    /// escalation, so the security boundary is unchanged.
    #[tokio::test]
    async fn m118_merged_run_settles_head_drift_as_merged_not_failed() {
        for merged in [false, true] {
            let (pool, owner, claimed) = m118_run_with_open_pr_intent(if merged {
                "m118-merged-drift"
            } else {
                "m118-unmerged-drift"
            })
            .await;
            if merged {
                let now = chrono::Utc::now().timestamp_millis();
                sqlx::query(
                    "INSERT INTO delivery_mutation_intents \
                     (intent_id, run_id, claim_epoch, rung, operation_key, status, \
                      process_instance, evidence_json, started_at, updated_at) \
                     VALUES (?, ?, ?, 'provider_pr_merge', ?, 'reconciled_committed', ?, ?, ?, ?)",
                )
                .bind("m118-merge-receipt")
                .bind(&claimed.run_id)
                .bind(claimed.claim_epoch)
                .bind(delivery::external_operation_key(
                    "provider_pr_merge",
                    &["742", "squash", "aaaa"],
                ))
                .bind(&owner.instance_id)
                .bind(r#"{"pr_number":742,"merge_sha":"dddd"}"#)
                .bind(now)
                .bind(now)
                .execute(&pool)
                .await
                .unwrap();
            }
            record_or_park_local_takeover_identity_conflict(&pool, &claimed, &owner)
                .await
                .unwrap();
            let failure: Option<String> =
                sqlx::query_scalar("SELECT failure_signature FROM delivery_runs WHERE id=?")
                    .bind(&claimed.run_id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            if merged {
                assert!(
                    failure.is_none(),
                    "a merged delivery must settle by its merge, not by a head it no longer owns"
                );
                let objective_status: String =
                    sqlx::query_scalar("SELECT status FROM delivery_runs WHERE id=?")
                        .bind(&claimed.run_id)
                        .fetch_one(&pool)
                        .await
                        .unwrap();
                assert_ne!(objective_status, "failed");
            } else {
                assert!(
                    failure.is_some(),
                    "an unmerged foreign head must still record its failure"
                );
            }
        }
    }

    /// M118/R4: one entry, no private copies. Every delivery head checkpoint in
    /// the reconciler asks the M115b policy; none compares a head itself.
    #[test]
    fn m118_head_checkpoints_share_the_unified_policy() {
        let source = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/tools/delivery.rs"
        ))
        .unwrap();
        let start = source
            .find("async fn reconcile_unresolved_delivery_mutation_intents")
            .unwrap();
        let after_signature = start + "async fn ".len();
        let end = source[after_signature..]
            .find("\nasync fn ")
            .map(|offset| after_signature + offset)
            .unwrap_or(source.len());
        let body = &source[start..end];
        assert!(
            !body.contains("head_sha.as_deref() != Some("),
            "a delivery head checkpoint may not compare heads itself"
        );
        assert_eq!(
            body.matches("observed_head_proves_delivery(").count(),
            4,
            "every head checkpoint in the reconciler (pushed branch, PR create, body update, branch update) must ask the unified policy"
        );
        assert!(
            body.contains("remote.head_is_explained")
                || source.contains("remote.head_is_explained(persisted_head, observed)"),
            "the checkpoint must delegate to DeliveryRemote::head_is_explained"
        );
    }

    /// (a) A base branch that moves mid-delivery is merged into the same managed
    /// branch by the agent. Takeover must read that as an identity revision and
    /// continue the same delivery — never as `delivery_identity_conflict`.
    #[tokio::test]
    async fn cf_truth_r5_m37_restaged_checkout_recovers_the_same_run() {
        let (root, worktree) = u22_base_advanced_repo();
        let pool = u22_pool().await;
        u22_seed_objective(&pool, "truth-restage", "objective-truth-restage").await;
        let head = recovery_git(&worktree, &["rev-parse", "HEAD"]);
        u22_create_run(&pool, &worktree, "truth-restage", "objective-truth-restage", &head, None).await;
        std::fs::write(worktree.join("work.txt"), "updated synthetic change\n").unwrap();
        recovery_git(&worktree, &["add", "work.txt"]);
        let owner = ProcessIdentity::new("truth-recovery", "test", "test");
        let mut claimed = u22_expire_and_claim(&pool, "truth-restage", &owner).await;
        let before_digest = claimed.change_set_digest.clone();
        assert!(reconcile_claimed_forward_advance_identity(&pool, &mut claimed, &owner).await.unwrap(),
            "restaging after a failed plan must not strand recovery");
        assert_eq!(claimed.expected_head_sha, head);
        assert_ne!(claimed.change_set_digest, before_digest);
        let revisions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM delivery_identity_revisions WHERE run_id='truth-restage'")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(revisions, 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn base_advanced_mid_delivery_is_an_identity_revision_not_a_conflict() {
        let (fixture_root, worktree) = u22_base_advanced_repo();
        let pool = u22_pool().await;
        let run_id = "u22-base-advanced-run";
        let objective_id = "objective-u22-base-advanced";
        u22_seed_objective(&pool, run_id, objective_id).await;
        let pre_merge_head = recovery_git(&worktree, &["rev-parse", "HEAD"]);
        assert!(u22_create_run(&pool, &worktree, run_id, objective_id, &pre_merge_head, None).await > 0);

        let merged_head = u22_advance_base_and_merge(&worktree);
        assert_ne!(merged_head, pre_merge_head);
        assert!(
            delivery_is_forward_advance(&worktree, &pre_merge_head, &merged_head).unwrap(),
            "merging the moved base must be a real descendant advance"
        );
        let persisted: String =
            sqlx::query_scalar("SELECT expected_head_sha FROM delivery_runs WHERE id=?")
                .bind(run_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(persisted, pre_merge_head, "the durable head still names the pre-merge commit");

        let takeover = ProcessIdentity::new("u22-takeover", "test", "test");
        let mut claimed = u22_expire_and_claim(&pool, run_id, &takeover).await;
        let reconciled =
            reconcile_claimed_forward_advance_identity(&pool, &mut claimed, &takeover)
                .await
                .unwrap();
        assert!(
            reconciled,
            "a merge of the moved base is an identity revision, not a conflict"
        );
        assert_eq!(claimed.expected_head_sha, merged_head);
        assert_eq!(claimed.failure_signature, None);
        assert!(
            should_resume_claimed_delivery(&claimed),
            "the same delivery must continue on the same objective/branch/PR"
        );

        assert_eq!(u22_identity_revision_count(&pool, run_id).await, 1);
        let (head, wait_class, failure_code) = u22_run_state(&pool, run_id).await;
        assert_eq!(head, merged_head);
        assert_ne!(wait_class.as_deref(), Some("delivery_identity_conflict"));
        assert_ne!(failure_code.as_deref(), Some("delivery_identity_conflict"));

        // The read-only takeover then accepts the receipted head and proceeds.
        let proceeds = delivery::observe_delivery_takeover_with_receipted_parent(
            &worktree,
            Some("main"),
            "fix/u22-base-advanced",
            &u22_snapshot(&claimed),
            None,
            None,
            None,
            Option::<&ForeignPrHeadRemote>::None,
        )
        .await;
        assert!(
            proceeds.is_ok(),
            "takeover must observe the revised head instead of parking a conflict: {proceeds:?}"
        );
        std::fs::remove_dir_all(fixture_root).ok();
    }

    /// (b) The managed branch reset to an unrelated commit is history rewritten,
    /// not an advance: still an identity conflict and still fail closed.
    #[tokio::test]
    async fn a_branch_reset_to_an_unrelated_commit_still_fails_closed() {
        let (fixture_root, worktree) = u22_base_advanced_repo();
        let pool = u22_pool().await;
        let run_id = "u22-branch-reset-run";
        let objective_id = "objective-u22-branch-reset";
        u22_seed_objective(&pool, run_id, objective_id).await;
        let pre_merge_head = recovery_git(&worktree, &["rev-parse", "HEAD"]);
        u22_create_run(&pool, &worktree, run_id, objective_id, &pre_merge_head, None).await;

        let tree = recovery_git(&worktree, &["rev-parse", "HEAD^{tree}"]);
        let unrelated = recovery_git(&worktree, &["commit-tree", &tree, "-m", "unrelated"]);
        recovery_git(&worktree, &["reset", "-q", "--hard", &unrelated]);
        assert!(
            !delivery_is_forward_advance(&worktree, &pre_merge_head, &unrelated).unwrap(),
            "a reset to an unrelated commit is not a forward advance"
        );

        let takeover = ProcessIdentity::new("u22-takeover", "test", "test");
        let mut claimed = u22_expire_and_claim(&pool, run_id, &takeover).await;
        let reconciled =
            reconcile_claimed_forward_advance_identity(&pool, &mut claimed, &takeover)
                .await
                .unwrap();
        assert!(!reconciled, "a rewritten history is never reconciled as a revision");
        assert_eq!(claimed.expected_head_sha, pre_merge_head);
        assert_eq!(u22_identity_revision_count(&pool, run_id).await, 0);

        let observation = delivery::observe_delivery_takeover_with_receipted_parent(
            &worktree,
            Some("main"),
            "fix/u22-base-advanced",
            &u22_snapshot(&claimed),
            None,
            None,
            None,
            Option::<&ForeignPrHeadRemote>::None,
        )
        .await;
        assert!(
            observation.is_err(),
            "a rewritten identity must still fail closed during takeover: {observation:?}"
        );

        record_or_park_local_takeover_identity_conflict(&pool, &claimed, &takeover)
            .await
            .unwrap();
        let (_, wait_class, _) = u22_run_state(&pool, run_id).await;
        assert_eq!(wait_class.as_deref(), Some("delivery_identity_conflict"));
        std::fs::remove_dir_all(fixture_root).ok();
    }

    /// (c) A legitimate local advance whose canonical PR head moved to a foreign
    /// commit still fails closed.
    #[tokio::test]
    async fn a_foreign_head_on_the_canonical_pr_still_fails_closed() {
        let (fixture_root, worktree) = u22_base_advanced_repo();
        let pool = u22_pool().await;
        let run_id = "u22-foreign-pr-head-run";
        let objective_id = "objective-u22-foreign-pr-head";
        u22_seed_objective(&pool, run_id, objective_id).await;
        let pre_merge_head = recovery_git(&worktree, &["rev-parse", "HEAD"]);
        u22_create_run(
            &pool,
            &worktree,
            run_id,
            objective_id,
            &pre_merge_head,
            Some((42, "https://example.invalid/pull/42")),
        )
        .await;

        let merged_head = u22_advance_base_and_merge(&worktree);
        let takeover = ProcessIdentity::new("u22-takeover", "test", "test");
        let mut claimed = u22_expire_and_claim(&pool, run_id, &takeover).await;
        assert!(reconcile_claimed_forward_advance_identity(&pool, &mut claimed, &takeover)
            .await
            .unwrap());
        assert_eq!(claimed.expected_head_sha, merged_head);

        let remote = ForeignPrHeadRemote {
            foreign_head: "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef".into(),
        };
        let observation = delivery::observe_delivery_takeover_with_receipted_parent(
            &worktree,
            Some("main"),
            "fix/u22-base-advanced",
            &u22_snapshot(&claimed),
            Some(42),
            Some("https://example.invalid/pull/42"),
            None,
            Some(&remote),
        )
        .await;
        assert!(
            observation.is_err(),
            "a canonical PR that moved to a foreign head must fail closed: {observation:?}"
        );
        std::fs::remove_dir_all(fixture_root).ok();
    }

    /// M98-R3. After an upgrade restart the managed branch may be ahead of its
    /// remote because the push never ran. A remote head that is an ancestor of
    /// the local head is explainable by this workspace and must continue the
    /// same delivery instead of parking as `delivery_identity_conflict`.
    #[tokio::test]
    async fn m98_remote_ancestor_head_continues_the_same_identity() {
        let (fixture_root, worktree) = u22_base_advanced_repo();
        let pool = u22_pool().await;
        let run_id = "m98-ancestor-run";
        let objective_id = "objective-m98-ancestor";
        u22_seed_objective(&pool, run_id, objective_id).await;
        let pre_merge_head = recovery_git(&worktree, &["rev-parse", "HEAD"]);
        u22_create_run(&pool, &worktree, run_id, objective_id, &pre_merge_head, None).await;
        recovery_git(
            &worktree,
            &["push", "-q", "origin", "fix/u22-base-advanced"],
        );
        let merged_head = u22_advance_base_and_merge(&worktree);
        let remote_feature_head = recovery_git(
            &worktree,
            &["rev-parse", "refs/remotes/origin/fix/u22-base-advanced"],
        );
        assert_eq!(remote_feature_head, pre_merge_head);
        assert_ne!(merged_head, remote_feature_head);

        let takeover = ProcessIdentity::new("m98-ancestor-takeover", "test", "test");
        let mut claimed = u22_expire_and_claim(&pool, run_id, &takeover).await;
        assert!(
            reconcile_claimed_forward_advance_identity(&pool, &mut claimed, &takeover)
                .await
                .unwrap()
        );
        assert_eq!(claimed.expected_head_sha, merged_head);

        let observation = delivery::observe_delivery_takeover_with_receipted_parent(
            &worktree,
            Some("main"),
            "fix/u22-base-advanced",
            &u22_snapshot(&claimed),
            None,
            None,
            None,
            Option::<&ForeignPrHeadRemote>::None,
        )
        .await;
        assert!(
            observation.is_ok(),
            "a remote ancestor head is the same identity: {observation:?}"
        );
        std::fs::remove_dir_all(fixture_root).ok();
    }

    /// M98-R3/R5 security boundary. A remote head this workspace cannot explain
    /// (not equal, not the receipted parent, not an ancestor) still blocks.
    #[tokio::test]
    async fn m98_foreign_remote_head_still_blocks_takeover() {
        let (fixture_root, worktree) = u22_base_advanced_repo();
        let pool = u22_pool().await;
        let run_id = "m98-foreign-branch-run";
        let objective_id = "objective-m98-foreign-branch";
        u22_seed_objective(&pool, run_id, objective_id).await;
        let head = recovery_git(&worktree, &["rev-parse", "HEAD"]);
        u22_create_run(&pool, &worktree, run_id, objective_id, &head, None).await;

        // A commit this workspace never produced, on the managed branch's ref.
        let main_tree = recovery_git(&worktree, &["rev-parse", "origin/main^{tree}"]);
        let foreign = recovery_git(
            &worktree,
            &["commit-tree", &main_tree, "-m", "chore: foreign write"],
        );
        let refspec = format!("+{foreign}:refs/heads/fix/u22-base-advanced");
        recovery_git(&worktree, &["push", "-q", "origin", &refspec]);
        recovery_git(&worktree, &["fetch", "-q", "origin"]);

        let takeover = ProcessIdentity::new("m98-foreign-takeover", "test", "test");
        let mut claimed = u22_expire_and_claim(&pool, run_id, &takeover).await;
        assert_eq!(claimed.expected_head_sha, head);
        let observation = delivery::observe_delivery_takeover_with_receipted_parent(
            &worktree,
            Some("main"),
            "fix/u22-base-advanced",
            &u22_snapshot(&claimed),
            None,
            None,
            None,
            Option::<&ForeignPrHeadRemote>::None,
        )
        .await;
        assert!(
            observation.is_err(),
            "a foreign remote head must still fail closed: {observation:?}"
        );
        std::fs::remove_dir_all(fixture_root).ok();
    }

    /// (d) The system takeover of the old run and the agent's redelivery happen
    /// concurrently: whichever writer loses the fenced lease yields, so there is
    /// exactly one conclusion — the continued delivery.
    #[tokio::test]
    async fn takeover_and_redelivery_converge_on_one_conclusion() {
        let (fixture_root, worktree) = u22_base_advanced_repo();
        let pool = u22_pool().await;
        let run_id = "u22-race-run";
        let objective_id = "objective-u22-race";
        u22_seed_objective(&pool, run_id, objective_id).await;
        let pre_merge_head = recovery_git(&worktree, &["rev-parse", "HEAD"]);
        let owner_epoch =
            u22_create_run(&pool, &worktree, run_id, objective_id, &pre_merge_head, None).await;
        let merged_head = u22_advance_base_and_merge(&worktree);

        // The agent's redelivery claims the run first and concludes the revision.
        let agent = ProcessIdentity::new("u22-agent-redelivery", "test", "test");
        let mut agent_claim = u22_expire_and_claim(&pool, run_id, &agent).await;
        assert!(
            reconcile_claimed_forward_advance_identity(&pool, &mut agent_claim, &agent)
                .await
                .unwrap()
        );
        assert_eq!(agent_claim.expected_head_sha, merged_head);

        // The old takeover still believes the run is at the pre-merge head under
        // the stale epoch. It must yield instead of writing a second conclusion.
        let stale_owner = ProcessIdentity::new("u22-owner-stale", "test", "test");
        let mut stale = agent_claim.clone();
        stale.claim_epoch = owner_epoch;
        stale.expected_head_sha = pre_merge_head.clone();
        let reconciled =
            reconcile_claimed_forward_advance_identity(&pool, &mut stale, &stale_owner)
                .await
                .unwrap();
        assert!(
            !reconciled,
            "the stale epoch must yield to the actor that already owns the conclusion"
        );

        assert_eq!(
            u22_identity_revision_count(&pool, run_id).await,
            1,
            "exactly one conclusion is written"
        );
        let (head, wait_class, failure_code) = u22_run_state(&pool, run_id).await;
        assert_eq!(head, merged_head, "the one conclusion is the continued delivery");
        assert_ne!(wait_class.as_deref(), Some("delivery_identity_conflict"));
        assert_ne!(failure_code.as_deref(), Some("delivery_identity_conflict"));
        std::fs::remove_dir_all(fixture_root).ok();
    }

    #[tokio::test]
    async fn post_commit_pre_persist_crash_reconciles_the_exact_receipted_head_once() {
        let (fixture_root, worktree) = local_commit_recovery_repo();
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        delivery_run::ensure_schema(&pool).await.unwrap();
        sqlx::query(
            "CREATE TABLE objectives (
                id TEXT PRIMARY KEY,
                delivery_run_id TEXT,
                status TEXT NOT NULL,
                failure_code TEXT,
                recovery_owner TEXT,
                remediation_id TEXT,
                next_observation_at INTEGER,
                requires_user_action INTEGER NOT NULL DEFAULT 0,
                updated_at INTEGER NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO objectives (id, delivery_run_id, status, updated_at)
             VALUES ('objective-opaque-post-commit-crash',
                     'post-commit-crash-run', 'active', 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let (repo, _) =
            delivery::resolve_delivery_repo(&worktree, Some("main"), Some("fix/local-recovery"))
                .unwrap();
        let before = delivery::capture_delivery_identity(&repo).unwrap();
        let owner = ProcessIdentity::new("owner-before-crash", "test", "test");
        let run = NewDeliveryRun {
            id: "post-commit-crash-run".into(),
            objective_id: "objective-opaque-post-commit-crash".into(),
            run_kind: "deliver_changes".into(),
            session_id: Some("session".into()),
            root_turn_id: Some("turn".into()),
            task_segment_id: Some("segment".into()),
            task_id: None,
            workspace_path: worktree.to_string_lossy().into_owned(),
            worktree_identity: before.worktree_identity.clone(),
            repo_identity: before.repo_identity.clone(),
            base_branch: "main".into(),
            head_branch: "fix/local-recovery".into(),
            change_set_digest: before.change_set_digest.clone(),
            expected_head_sha: before.head_sha.clone(),
            canonical_pr_number: None,
            canonical_pr_url: None,
            canonical_head_sha: None,
            requested_ceiling: "pr_only".into(),
            reached_ceiling: "local".into(),
            stage: "preflight".into(),
            status: "running".into(),
            wait_class: None,
            next_action: Some("deliver".into()),
            next_action_authorized: true,
            autonomous_completion: true,
        };
        let now = chrono::Utc::now().timestamp_millis();
        let owner_epoch = delivery_run::create_delivery_run(&pool, &run, &owner, now, 90_000)
            .await
            .unwrap();
        let prepared = PreparedDurableRun {
            id: run.id.clone(),
            process: owner.clone(),
            claim_epoch: owner_epoch,
            objective_id: run.objective_id.clone(),
            workspace_path: worktree.clone(),
            worktree_identity: run.worktree_identity.clone(),
            repo_identity: run.repo_identity.clone(),
            change_set_digest: run.change_set_digest.clone(),
            expected_head_sha: run.expected_head_sha.clone(),
            head_branch: run.head_branch.clone(),
        };
        let outcome = delivery::deliver(
            &worktree,
            DeliveryCeiling::PrOnly,
            crate::config::settings::MergeMethod::Squash,
            1,
            &DeliverOpts {
                title: Some("fix: local commit recovery".into()),
                requested_ceiling: Some(DeliveryCeiling::PrOnly),
                expect_branch: Some("fix/local-recovery".into()),
                expected_identity: Some(before.clone()),
                mutation_permit: Some(prepared.mutation_permit(&pool)),
                ..DeliverOpts::default()
            },
            Some(&LocalCommitRecoveryRemote::default()),
            Some("main"),
        )
        .await;
        let committed_head = outcome.commit_sha.clone().unwrap_or_else(|| {
            panic!(
                "delivery created the local commit before the injected persistence gap: {:?}",
                outcome.steps
            )
        });
        assert_ne!(committed_head, before.head_sha);
        let persisted_before_recovery: String = sqlx::query_scalar(
            "SELECT expected_head_sha FROM delivery_runs WHERE id='post-commit-crash-run'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(persisted_before_recovery, before.head_sha);
        let local_intent_status: String = sqlx::query_scalar(
            "SELECT status FROM delivery_mutation_intents
             WHERE run_id='post-commit-crash-run' AND rung='git_local_commit'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(local_intent_status, "committed");

        sqlx::query(
            "UPDATE delivery_runs SET lease_expires_at=?
             WHERE id='post-commit-crash-run'",
        )
        .bind(now - 1)
        .execute(&pool)
        .await
        .unwrap();
        let takeover_process = ProcessIdentity::new("owner-after-crash", "test", "test");
        let mut claimed =
            delivery_run::plan_startup_recovery(&pool, &takeover_process, now + 1, 90_000)
                .await
                .unwrap()
                .claimed
                .into_iter()
                .next()
                .expect("the expired authorized run is claimed once");
        let previous_head =
            reconcile_receipted_local_commit_head(&pool, &mut claimed, &takeover_process)
                .await
                .unwrap()
                .expect("the exact receipted commit advances the durable head");
        assert_eq!(previous_head, before.head_sha);
        assert_eq!(claimed.expected_head_sha, committed_head);
        assert_eq!(
            reconcile_receipted_local_commit_head(&pool, &mut claimed, &takeover_process)
                .await
                .unwrap(),
            Some(before.head_sha.clone()),
            "the exact identity revision is idempotent while its parent allowance remains durable"
        );
        sqlx::query(
            "UPDATE delivery_runs SET lease_expires_at=?
             WHERE id='post-commit-crash-run'",
        )
        .bind(now - 1)
        .execute(&pool)
        .await
        .unwrap();
        let third_process = ProcessIdentity::new("owner-after-second-loss", "test", "test");
        let mut claimed_after_second_loss =
            delivery_run::plan_startup_recovery(&pool, &third_process, now + 2, 90_000)
                .await
                .unwrap()
                .claimed
                .into_iter()
                .next()
                .expect("the same run is reclaimed after a second lease loss");
        assert_eq!(
            reconcile_receipted_local_commit_head(
                &pool,
                &mut claimed_after_second_loss,
                &third_process,
            )
            .await
            .unwrap(),
            Some(before.head_sha.clone()),
            "the receipted parent allowance must survive a second process loss"
        );
        let persisted_after_recovery: (String, i64) = sqlx::query_as(
            "SELECT expected_head_sha,
                    (SELECT COUNT(*) FROM delivery_identity_revisions
                     WHERE run_id=delivery_runs.id)
             FROM delivery_runs WHERE id='post-commit-crash-run'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(persisted_after_recovery, (committed_head.clone(), 1));
        // M100: a later owner may edit after the child identity was persisted.
        std::fs::write(worktree.join("recovery.txt"), "follow-up after restart\n").unwrap();
        assert_eq!(
            reconcile_receipted_local_commit_head(&pool, &mut claimed_after_second_loss, &third_process)
                .await.unwrap(),
            None,
            "the settled child is not a fresh parent-to-child recovery"
        );
        assert_eq!(recovery_git(&worktree, &["rev-parse", "HEAD"]), committed_head);
        assert_eq!(std::fs::read_to_string(worktree.join("recovery.txt")).unwrap(), "follow-up after restart\n");
        std::fs::remove_dir_all(fixture_root).ok();
    }

    #[tokio::test]
    async fn committed_branch_update_recovers_from_merged_pr_ref_after_head_branch_deletion_once() {
        let (fixture_root, worktree) = local_commit_recovery_repo();
        recovery_git(&worktree, &["add", "recovery.txt"]);
        recovery_git(&worktree, &["commit", "-q", "-m", "fix: old PR head"]);
        recovery_git(
            &worktree,
            &["push", "-q", "-u", "origin", "fix/local-recovery"],
        );
        let previous_head = recovery_git(&worktree, &["rev-parse", "HEAD"]);
        let tree = recovery_git(&worktree, &["rev-parse", "HEAD^{tree}"]);
        let next_head = recovery_git(
            &worktree,
            &[
                "commit-tree",
                &tree,
                "-p",
                &previous_head,
                "-m",
                "synthetic provider branch update",
            ],
        );
        let pr_refspec = format!("+{next_head}:refs/pull/7/head");
        recovery_git(&worktree, &["push", "-q", "origin", &pr_refspec]);
        let main_refspec = format!("+{next_head}:refs/heads/main");
        recovery_git(&worktree, &["push", "-q", "origin", &main_refspec]);
        recovery_git(
            &worktree,
            &["push", "-q", "origin", "--delete", "fix/local-recovery"],
        );

        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        delivery_run::ensure_schema(&pool).await.unwrap();
        sqlx::query(
            "CREATE TABLE objectives (
                id TEXT PRIMARY KEY,
                delivery_run_id TEXT,
                status TEXT NOT NULL,
                failure_code TEXT,
                recovery_owner TEXT,
                remediation_id TEXT,
                next_observation_at INTEGER,
                requires_user_action INTEGER NOT NULL DEFAULT 0,
                updated_at INTEGER NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO objectives (id, delivery_run_id, status, updated_at)
             VALUES ('objective-branch-update-deleted-head',
                     'branch-update-deleted-head-run', 'active', 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let (repo, _) =
            delivery::resolve_delivery_repo(&worktree, Some("main"), Some("fix/local-recovery"))
                .unwrap();
        let before = delivery::capture_delivery_identity(&repo).unwrap();
        assert_eq!(before.head_sha, previous_head);
        let owner = ProcessIdentity::new("branch-update-old-owner", "test", "test");
        let run = NewDeliveryRun {
            id: "branch-update-deleted-head-run".into(),
            objective_id: "objective-branch-update-deleted-head".into(),
            run_kind: "deliver_changes".into(),
            session_id: Some("session".into()),
            root_turn_id: Some("turn".into()),
            task_segment_id: Some("segment".into()),
            task_id: None,
            workspace_path: worktree.to_string_lossy().into_owned(),
            worktree_identity: before.worktree_identity.clone(),
            repo_identity: before.repo_identity.clone(),
            base_branch: "main".into(),
            head_branch: "fix/local-recovery".into(),
            change_set_digest: before.change_set_digest.clone(),
            expected_head_sha: previous_head.clone(),
            canonical_pr_number: Some(7),
            canonical_pr_url: Some("https://example.invalid/pull/7".into()),
            canonical_head_sha: Some(previous_head.clone()),
            requested_ceiling: "through_release".into(),
            reached_ceiling: "merge_queued".into(),
            stage: "branch_update".into(),
            status: "waiting".into(),
            wait_class: Some("external_state_uncertain".into()),
            next_action: Some("observe_only_reconcile".into()),
            next_action_authorized: true,
            autonomous_completion: true,
        };
        let now = chrono::Utc::now().timestamp_millis();
        let epoch = delivery_run::create_delivery_run(&pool, &run, &owner, now, 90_000)
            .await
            .unwrap();
        let number = "7";
        let operation_key = delivery::external_operation_key(
            "provider_pr_branch_update",
            &[number, &previous_head],
        );
        assert!(delivery_run::begin_delivery_mutation_intent(
            &pool,
            "branch-update-deleted-head-intent",
            &run.id,
            &owner,
            epoch,
            "provider_pr_branch_update",
            &operation_key,
            Some(&json!({"pr_number": 7, "expected_head": previous_head}).to_string(),),
            now + 1,
        )
        .await
        .unwrap());
        assert!(delivery_run::resolve_delivery_mutation_intent_committed(
            &pool,
            "branch-update-deleted-head-intent",
            &owner,
            epoch,
            Some(&json!({"head": next_head}).to_string()),
            now + 2,
        )
        .await
        .unwrap());
        sqlx::query("UPDATE delivery_runs SET lease_expires_at=? WHERE id=?")
            .bind(now - 1)
            .bind(&run.id)
            .execute(&pool)
            .await
            .unwrap();
        let replacement = ProcessIdentity::new("branch-update-new-owner", "test", "test");
        let mut claimed = delivery_run::plan_startup_recovery(&pool, &replacement, now + 3, 90_000)
            .await
            .unwrap()
            .claimed
            .into_iter()
            .next()
            .expect("the expired branch-update run is claimed");
        let observer = MergedBranchUpdateObserver {
            observations: std::sync::atomic::AtomicUsize::new(0),
            mutations: std::sync::atomic::AtomicUsize::new(0),
            merge_sha: next_head.clone(),
        };

        reconcile_receipted_branch_update_head(&pool, &mut claimed, &replacement, Some(&observer))
            .await
            .unwrap();
        assert_eq!(claimed.expected_head_sha, next_head);
        assert_eq!(recovery_git(&worktree, &["rev-parse", "HEAD"]), next_head);
        let status: String = sqlx::query_scalar(
            "SELECT status FROM delivery_mutation_intents
             WHERE intent_id='branch-update-deleted-head-intent'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(status, "reconciled_committed");
        assert_eq!(
            observer
                .observations
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(
            observer.mutations.load(std::sync::atomic::Ordering::SeqCst),
            0
        );

        reconcile_receipted_branch_update_head(&pool, &mut claimed, &replacement, Some(&observer))
            .await
            .unwrap();
        assert_eq!(
            observer
                .observations
                .load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a reconciled committed branch update must not be observed twice"
        );
        assert!(delivery_run::mark_delivery_claim_reconciled(
            &pool,
            &run.id,
            &replacement,
            claimed.claim_epoch,
            now + 5,
        )
        .await
        .unwrap());
        assert!(delivery_run::verify_delivery_mutation_permit(
            &pool,
            &run.id,
            &replacement,
            claimed.claim_epoch,
            now + 5,
        )
        .await
        .unwrap());
        std::fs::remove_dir_all(fixture_root).ok();
    }

    #[test]
    fn recovery_supervisor_reclaims_within_product_slo() {
        assert!(recovery_supervisor_poll_interval() <= std::time::Duration::from_secs(30));
    }

    #[tokio::test]
    async fn in_flight_heartbeat_prevents_competing_recovery_across_original_lease() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        delivery_run::ensure_schema(&pool).await.unwrap();
        let owner = ProcessIdentity::new("process-owner", "1.79.2", "17902");
        let competitor = ProcessIdentity::new("process-competitor", "1.79.2", "17902");
        let run = NewDeliveryRun {
            id: "heartbeat-wrapper-run".into(),
            objective_id: "objective-opaque-heartbeat".into(),
            run_kind: "deliver_changes".into(),
            session_id: Some("session".into()),
            root_turn_id: Some("turn".into()),
            task_segment_id: Some("segment".into()),
            task_id: None,
            workspace_path: "/workspace".into(),
            worktree_identity: "worktree:heartbeat".into(),
            repo_identity: "repo:heartbeat".into(),
            base_branch: "main".into(),
            head_branch: "feature".into(),
            change_set_digest: "digest".into(),
            expected_head_sha: "abc".into(),
            canonical_pr_number: None,
            canonical_pr_url: None,
            canonical_head_sha: None,
            requested_ceiling: "through_release".into(),
            reached_ceiling: "local".into(),
            stage: "delivery".into(),
            status: "waiting".into(),
            wait_class: Some("wait_retryable".into()),
            next_action: Some("observe_ci".into()),
            next_action_authorized: true,
            autonomous_completion: true,
        };
        let claim_epoch = delivery_run::create_delivery_run(&pool, &run, &owner, 100, 10)
            .await
            .unwrap();

        let ticks = std::sync::Arc::new(tokio::sync::Notify::new());
        let clock = std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from([
            100_i64, 120, 140,
        ])));
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (finish_tx, finish_rx) = tokio::sync::oneshot::channel::<()>();
        let heartbeat_task = {
            let pool = pool.clone();
            let owner = owner.clone();
            let ticks_for_driver = ticks.clone();
            let clock_for_driver = clock.clone();
            let calls = calls.clone();
            tokio::spawn(async move {
                drive_delivery_with_lease_heartbeat(
                    &pool,
                    "heartbeat-wrapper-run",
                    &owner,
                    claim_epoch,
                    async move {
                        calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        finish_rx.await.unwrap();
                        "finished"
                    },
                    move || {
                        let ticks = ticks_for_driver.clone();
                        async move { ticks.notified().await }
                    },
                    move || {
                        clock_for_driver
                            .lock()
                            .unwrap()
                            .pop_front()
                            .expect("one timestamp per heartbeat")
                    },
                    30,
                )
                .await
            })
        };

        async fn wait_for_lease(pool: &sqlx::SqlitePool, expected: i64) {
            for _ in 0..100 {
                let observed: i64 = sqlx::query_scalar(
                    "SELECT lease_expires_at FROM delivery_runs WHERE id='heartbeat-wrapper-run'",
                )
                .fetch_one(pool)
                .await
                .unwrap();
                if observed == expected {
                    return;
                }
                tokio::task::yield_now().await;
            }
            panic!("heartbeat did not advance lease to {expected}");
        }

        wait_for_lease(&pool, 130).await;
        ticks.notify_one();
        wait_for_lease(&pool, 150).await;
        let first_competing_claim =
            delivery_run::plan_startup_recovery(&pool, &competitor, 140, 30)
                .await
                .unwrap();
        assert!(first_competing_claim.claimed.is_empty());

        ticks.notify_one();
        wait_for_lease(&pool, 170).await;
        let second_competing_claim =
            delivery_run::plan_startup_recovery(&pool, &competitor, 160, 30)
                .await
                .unwrap();
        assert!(second_competing_claim.claimed.is_empty());

        finish_tx.send(()).unwrap();
        assert_eq!(heartbeat_task.await.unwrap().unwrap(), "finished");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        let mut revision = DeliveryIdentityRevision {
            receipt_id: String::new(),
            objective_id: run.objective_id.clone(),
            repo_identity: "repo:heartbeat".into(),
            worktree_identity: "worktree:heartbeat".into(),
            previous_expected_head_sha: "abc".into(),
            previous_change_set_digest: "digest".into(),
            next_expected_head_sha: "def".into(),
            next_change_set_digest: "digest-after".into(),
        };
        revision.receipt_id =
            delivery_run::delivery_identity_revision_receipt_id("heartbeat-wrapper-run", &revision);
        let observation = DeliveryObservation {
            head_branch: "feature".into(),
            stage: "commit".into(),
            status: "waiting".into(),
            wait_class: Some("wait_retryable".into()),
            next_action: Some("push".into()),
            reached_ceiling: "committed".into(),
            expected_head_sha: "def".into(),
            canonical_pr_number: None,
            canonical_pr_url: None,
            canonical_head_sha: None,
            failure_signature: None,
            core_input: None,
            identity_revision: Some(revision),
        };
        assert!(delivery_run::record_delivery_observation(
            &pool,
            "heartbeat-wrapper-run",
            &owner,
            claim_epoch,
            &observation,
            165,
            30,
        )
        .await
        .unwrap());
        let persisted_receipts: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM delivery_identity_revisions
             WHERE run_id='heartbeat-wrapper-run'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(persisted_receipts, 1);
    }

    #[tokio::test]
    async fn lost_heartbeat_drops_old_future_and_takeover_stays_observe_only() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        delivery_run::ensure_schema(&pool).await.unwrap();
        let owner = ProcessIdentity::new("process-owner", "1.79.2", "17902");
        let competitor = ProcessIdentity::new("process-competitor", "1.79.2", "17902");
        let run = NewDeliveryRun {
            id: "heartbeat-loss-run".into(),
            objective_id: "objective-opaque-heartbeat-loss".into(),
            run_kind: "deliver_changes".into(),
            session_id: Some("session".into()),
            root_turn_id: Some("turn".into()),
            task_segment_id: Some("segment".into()),
            task_id: None,
            workspace_path: "/workspace".into(),
            worktree_identity: "worktree:heartbeat-loss".into(),
            repo_identity: "repo:heartbeat-loss".into(),
            base_branch: "main".into(),
            head_branch: "feature".into(),
            change_set_digest: "digest".into(),
            expected_head_sha: "abc".into(),
            canonical_pr_number: None,
            canonical_pr_url: None,
            canonical_head_sha: None,
            requested_ceiling: "through_release".into(),
            reached_ceiling: "local".into(),
            stage: "delivery".into(),
            status: "waiting".into(),
            wait_class: Some("wait_retryable".into()),
            next_action: Some("observe_ci".into()),
            next_action_authorized: true,
            autonomous_completion: true,
        };
        let owner_epoch = delivery_run::create_delivery_run(&pool, &run, &owner, 100, 10)
            .await
            .unwrap();
        let ticks = std::sync::Arc::new(tokio::sync::Notify::new());
        let clock = std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from([
            100_i64, 132,
        ])));
        let mutations = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (allow_mutation_tx, allow_mutation_rx) = tokio::sync::oneshot::channel::<()>();
        let task = {
            let pool = pool.clone();
            let owner = owner.clone();
            let ticks_for_driver = ticks.clone();
            let clock_for_driver = clock.clone();
            let mutations = mutations.clone();
            tokio::spawn(async move {
                drive_delivery_with_lease_heartbeat(
                    &pool,
                    "heartbeat-loss-run",
                    &owner,
                    owner_epoch,
                    async move {
                        let _ = allow_mutation_rx.await;
                        mutations.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    },
                    move || {
                        let ticks = ticks_for_driver.clone();
                        async move { ticks.notified().await }
                    },
                    move || {
                        clock_for_driver
                            .lock()
                            .unwrap()
                            .pop_front()
                            .expect("one timestamp per heartbeat")
                    },
                    30,
                )
                .await
            })
        };

        for _ in 0..100 {
            let expires: i64 = sqlx::query_scalar(
                "SELECT lease_expires_at FROM delivery_runs WHERE id='heartbeat-loss-run'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            if expires == 130 {
                break;
            }
            tokio::task::yield_now().await;
        }
        let takeover = delivery_run::plan_startup_recovery(&pool, &competitor, 131, 30)
            .await
            .unwrap()
            .claimed
            .pop()
            .expect("competitor claims the expired epoch");
        ticks.notify_one();
        let error = task.await.unwrap().expect_err("old owner must be dropped");
        assert!(error.to_string().contains("external state is uncertain"));
        assert!(
            allow_mutation_tx.send(()).is_err(),
            "old future was dropped"
        );
        assert_eq!(mutations.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(!delivery_run::verify_delivery_mutation_permit(
            &pool,
            "heartbeat-loss-run",
            &competitor,
            takeover.claim_epoch,
            132,
        )
        .await
        .unwrap());
        assert!(delivery_run::mark_delivery_claim_reconciled(
            &pool,
            "heartbeat-loss-run",
            &competitor,
            takeover.claim_epoch,
            132,
        )
        .await
        .unwrap());
        assert!(delivery_run::verify_delivery_mutation_permit(
            &pool,
            "heartbeat-loss-run",
            &competitor,
            takeover.claim_epoch,
            132,
        )
        .await
        .unwrap());
    }

    #[tokio::test]
    async fn takeover_requires_and_consumes_positive_push_observation_before_new_permit() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        delivery_run::ensure_schema(&pool).await.unwrap();
        let owner = ProcessIdentity::new("process-owner", "1.79.2", "17902");
        let competitor = ProcessIdentity::new("process-competitor", "1.79.2", "17902");
        let now = chrono::Utc::now().timestamp_millis();
        let run = NewDeliveryRun {
            id: "push-takeover-run".into(),
            objective_id: "objective-opaque-push-takeover".into(),
            run_kind: "deliver_changes".into(),
            session_id: Some("session".into()),
            root_turn_id: Some("turn".into()),
            task_segment_id: Some("segment".into()),
            task_id: None,
            workspace_path: "/workspace".into(),
            worktree_identity: "worktree:push-takeover".into(),
            repo_identity: "repo:push-takeover".into(),
            base_branch: "main".into(),
            head_branch: "feature".into(),
            change_set_digest: "digest".into(),
            expected_head_sha: "abc".into(),
            canonical_pr_number: None,
            canonical_pr_url: None,
            canonical_head_sha: None,
            requested_ceiling: "through_release".into(),
            reached_ceiling: "local".into(),
            stage: "push".into(),
            status: "waiting".into(),
            wait_class: Some("external_state_uncertain".into()),
            next_action: Some("observe_only_reconcile".into()),
            next_action_authorized: true,
            autonomous_completion: true,
        };
        let epoch = delivery_run::create_delivery_run(&pool, &run, &owner, now, 60_000)
            .await
            .unwrap();
        let operation_key = delivery::external_operation_key(
            "git_push",
            &[&run.repo_identity, &run.head_branch, &run.expected_head_sha],
        );
        assert!(delivery_run::begin_delivery_mutation_intent(
            &pool,
            "push-intent",
            &run.id,
            &owner,
            epoch,
            "git_push",
            &operation_key,
            Some(r#"{"commit_sha":"abc"}"#),
            now + 1,
        )
        .await
        .unwrap());
        assert!(delivery_run::mark_delivery_mutation_intent_unknown(
            &pool,
            "push-intent",
            &owner,
            epoch,
            Some(r#"{"classification":"timeout"}"#),
            now + 2,
        )
        .await
        .unwrap());
        sqlx::query("UPDATE delivery_runs SET lease_expires_at=? WHERE id=?")
            .bind(now - 1)
            .bind(&run.id)
            .execute(&pool)
            .await
            .unwrap();

        let plan = delivery_run::plan_startup_recovery(&pool, &competitor, now + 3, 60_000)
            .await
            .unwrap();
        let claimed = plan.claimed.into_iter().next().unwrap();
        let mut absent = delivery::DeliveryTakeoverObservation {
            identity: DeliveryIdentitySnapshot {
                repo_identity: run.repo_identity.clone(),
                worktree_identity: run.worktree_identity.clone(),
                head_sha: run.expected_head_sha.clone(),
                change_set_digest: run.change_set_digest.clone(),
            },
            remote_head_sha: None,
            canonical_pr_number: None,
            canonical_pr_url: None,
            canonical_head_sha: None,
        };
        assert!(reconcile_unresolved_delivery_mutation_intents(
            &pool,
            &claimed,
            &competitor,
            None::<&delivery::EitherRemote>,
            &mut absent,
        )
        .await
        .is_err());
        assert!(!delivery_run::mark_delivery_claim_reconciled(
            &pool,
            &run.id,
            &competitor,
            claimed.claim_epoch,
            now + 4,
        )
        .await
        .unwrap());

        absent.remote_head_sha = Some("abc".into());
        reconcile_unresolved_delivery_mutation_intents(
            &pool,
            &claimed,
            &competitor,
            None::<&delivery::EitherRemote>,
            &mut absent,
        )
        .await
        .unwrap();
        assert!(delivery_run::mark_delivery_claim_reconciled(
            &pool,
            &run.id,
            &competitor,
            claimed.claim_epoch,
            now + 5,
        )
        .await
        .unwrap());
        assert!(delivery_run::verify_delivery_mutation_permit(
            &pool,
            &run.id,
            &competitor,
            claimed.claim_epoch,
            now + 6,
        )
        .await
        .unwrap());
    }

    #[tokio::test]
    async fn release_mutation_intent_rejects_nonmatching_workflow_ref_head_even_if_live_is_green() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        delivery_run::ensure_schema(&pool).await.unwrap();
        let owner = ProcessIdentity::new("release-owner", "1.79.2", "17902");
        let competitor = ProcessIdentity::new("release-competitor", "1.79.2", "17902");
        let now = chrono::Utc::now().timestamp_millis();
        let run = NewDeliveryRun {
            id: "release-takeover-run".into(),
            objective_id: "objective-opaque-release-takeover".into(),
            run_kind: "deliver_changes".into(),
            session_id: Some("session".into()),
            root_turn_id: Some("turn".into()),
            task_segment_id: Some("segment".into()),
            task_id: None,
            workspace_path: "/workspace".into(),
            worktree_identity: "worktree:release-takeover".into(),
            repo_identity: "repo:release-takeover".into(),
            base_branch: "main".into(),
            head_branch: "feature".into(),
            change_set_digest: "digest".into(),
            expected_head_sha: "expected-head".into(),
            canonical_pr_number: Some(7),
            canonical_pr_url: Some("https://example.invalid/pr/7".into()),
            canonical_head_sha: Some("expected-head".into()),
            requested_ceiling: "through_release".into(),
            reached_ceiling: "merged".into(),
            stage: "release".into(),
            status: "waiting".into(),
            wait_class: Some("external_state_uncertain".into()),
            next_action: Some("observe_only_reconcile".into()),
            next_action_authorized: true,
            autonomous_completion: true,
        };
        let epoch = delivery_run::create_delivery_run(&pool, &run, &owner, now, 60_000)
            .await
            .unwrap();
        assert!(delivery_run::begin_delivery_mutation_intent(
            &pool,
            "release-intent",
            &run.id,
            &owner,
            epoch,
            "provider_release_trigger",
            "sha256:not-the-exact-operation",
            Some(
                r#"{"workflow":"other-release.yml","git_ref":"other","expected_head":"other-head"}"#,
            ),
            now + 1,
        )
        .await
        .unwrap());
        assert!(delivery_run::mark_delivery_mutation_intent_unknown(
            &pool,
            "release-intent",
            &owner,
            epoch,
            Some(r#"{"classification":"post_in_flight"}"#),
            now + 2,
        )
        .await
        .unwrap());
        sqlx::query("UPDATE delivery_runs SET lease_expires_at=? WHERE id=?")
            .bind(now - 1)
            .bind(&run.id)
            .execute(&pool)
            .await
            .unwrap();
        let claimed = delivery_run::plan_startup_recovery(&pool, &competitor, now + 3, 60_000)
            .await
            .unwrap()
            .claimed
            .into_iter()
            .next()
            .unwrap();
        let mut takeover = delivery::DeliveryTakeoverObservation {
            identity: DeliveryIdentitySnapshot {
                repo_identity: run.repo_identity.clone(),
                worktree_identity: run.worktree_identity.clone(),
                head_sha: run.expected_head_sha.clone(),
                change_set_digest: run.change_set_digest.clone(),
            },
            remote_head_sha: Some(run.expected_head_sha.clone()),
            canonical_pr_number: Some(7),
            canonical_pr_url: Some("https://example.invalid/pr/7".into()),
            canonical_head_sha: Some(run.expected_head_sha.clone()),
        };
        let remote = LiveOnlyReleaseObserver {
            dispatches: std::sync::atomic::AtomicUsize::new(0),
            release_observation: std::sync::Mutex::new(None),
            observed_targets: std::sync::Mutex::new(Vec::new()),
        };

        reconcile_unresolved_delivery_mutation_intents(
            &pool,
            &claimed,
            &competitor,
            Some(&remote),
            &mut takeover,
        )
        .await
        .expect_err("generic live evidence must not reconcile a different workflow/ref/head");

        assert_eq!(
            remote.dispatches.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        let status: String = sqlx::query_scalar(
            "SELECT status FROM delivery_mutation_intents WHERE intent_id='release-intent'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(status, "unknown");
    }

    #[tokio::test]
    async fn successor_same_target_has_one_dispatch() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = sqlx::sqlite::SqlitePoolOptions::new().max_connections(3)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(file.path())).await.unwrap();
        delivery_run::ensure_schema(&db).await.unwrap();
        let make = |id: &'static str| {
            let db = db.clone();
            async move {
                let process = ProcessIdentity::new(id, "1", "1");
                let run = NewDeliveryRun {
                    id: id.into(), objective_id: id.into(), run_kind: "deliver_changes".into(),
                    session_id: Some(id.into()), root_turn_id: Some(id.into()), task_segment_id: Some(id.into()),
                    task_id: Some(id.into()), workspace_path: format!("/{id}"), worktree_identity: id.into(),
                    repo_identity: "offline/repo".into(), base_branch: "main".into(), head_branch: id.into(),
                    change_set_digest: id.into(), expected_head_sha: "a".repeat(40), canonical_pr_number: None,
                    canonical_pr_url: None, canonical_head_sha: None, requested_ceiling: "through_release".into(),
                    reached_ceiling: "merged".into(), stage: "release".into(), status: "waiting".into(),
                    wait_class: None, next_action: None, next_action_authorized: true, autonomous_completion: true,
                };
                let claim_epoch = delivery_run::create_delivery_run(&db, &run, &process, chrono::Utc::now().timestamp_millis(), 60_000).await.unwrap();
                DurableDeliveryMutationPermit { db, run_id: run.id, process, claim_epoch,
                    pause_after_begin: None, pause_after_commit: None, pause_before_materialize: None }
            }
        };
        let a = make("first").await;
        let b = make("second").await;
        let target = delivery::ReleaseDispatchTarget { workflow: "auto-release.yml".into(), git_ref: "main".into(), head_sha: "b".repeat(40) };
        let key = target.operation_key();
        let envelope = serde_json::to_string(&target).unwrap();
        let rung = "provider_release_trigger";
        let (x, y) = tokio::join!(a.begin_external_mutation(rung, &key, &envelope), b.begin_external_mutation(rung, &key, &envelope));
        let mut sent = 0;
        for (permit, result) in [(&a, x), (&b, y)] {
            if let Ok(DeliveryMutationBegin::Dispatch(Some(token))) = result {
                sent += 1;
                permit.mark_external_mutation_unknown(&token, "fake remote lost response").await.unwrap();
            }
        }
        assert_eq!(sent, 1);
        for permit in [&a, &b] {
            assert!(permit.begin_external_mutation(rung, &key, &envelope).await.is_err());
        }
    }

    #[tokio::test]
    async fn in_flight_release_post_reconciles_only_the_exact_workflow_ref_head_without_redispatch()
    {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        delivery_run::ensure_schema(&pool).await.unwrap();
        let owner = ProcessIdentity::new("release-owner-exact", "1.79.2", "17902");
        let competitor = ProcessIdentity::new("release-competitor-exact", "1.79.2", "17902");
        let now = chrono::Utc::now().timestamp_millis();
        let run = NewDeliveryRun {
            id: "release-takeover-exact-run".into(),
            objective_id: "objective-opaque-release-exact".into(),
            run_kind: "deliver_changes".into(),
            session_id: Some("session".into()),
            root_turn_id: Some("turn".into()),
            task_segment_id: Some("segment".into()),
            task_id: None,
            workspace_path: "/workspace".into(),
            worktree_identity: "worktree:release-exact".into(),
            repo_identity: "repo:release-exact".into(),
            base_branch: "main".into(),
            head_branch: "feature".into(),
            change_set_digest: "digest".into(),
            expected_head_sha: "delivery-feature-head".into(),
            canonical_pr_number: Some(7),
            canonical_pr_url: Some("https://example.invalid/pr/7".into()),
            canonical_head_sha: Some("delivery-feature-head".into()),
            requested_ceiling: "through_release".into(),
            reached_ceiling: "merged".into(),
            stage: "release".into(),
            status: "waiting".into(),
            wait_class: Some("external_state_uncertain".into()),
            next_action: Some("observe_only_reconcile".into()),
            next_action_authorized: true,
            autonomous_completion: true,
        };
        let epoch = delivery_run::create_delivery_run(&pool, &run, &owner, now, 60_000)
            .await
            .unwrap();
        let target = delivery::ReleaseDispatchTarget {
            workflow: "auto-release.yml".into(),
            git_ref: run.base_branch.clone(),
            head_sha: "release-main-head".into(),
        };
        let envelope = serde_json::to_string(&target).unwrap();
        assert!(delivery_run::begin_delivery_mutation_intent(
            &pool,
            "release-exact-intent",
            &run.id,
            &owner,
            epoch,
            "provider_release_trigger",
            &target.operation_key(),
            Some(&envelope),
            now + 1,
        )
        .await
        .unwrap());
        assert!(delivery_run::mark_delivery_mutation_intent_unknown(
            &pool,
            "release-exact-intent",
            &owner,
            epoch,
            Some(r#"{"classification":"post_in_flight"}"#),
            now + 2,
        )
        .await
        .unwrap());
        sqlx::query("UPDATE delivery_runs SET lease_expires_at=? WHERE id=?")
            .bind(now - 1)
            .bind(&run.id)
            .execute(&pool)
            .await
            .unwrap();
        let claimed = delivery_run::plan_startup_recovery(&pool, &competitor, now + 3, 60_000)
            .await
            .unwrap()
            .claimed
            .into_iter()
            .next()
            .unwrap();
        let remote = LiveOnlyReleaseObserver {
            dispatches: std::sync::atomic::AtomicUsize::new(0),
            release_observation: std::sync::Mutex::new(Some(
                delivery::ReleaseDispatchObservation::Triggered {
                    run_id: "workflow-run-42".into(),
                    status: "in_progress".into(),
                    head_sha: target.head_sha.clone(),
                    detail: "https://example.invalid/actions/runs/42".into(),
                },
            )),
            observed_targets: std::sync::Mutex::new(Vec::new()),
        };
        let mut takeover = delivery::DeliveryTakeoverObservation {
            identity: DeliveryIdentitySnapshot {
                repo_identity: run.repo_identity.clone(),
                worktree_identity: run.worktree_identity.clone(),
                head_sha: run.expected_head_sha.clone(),
                change_set_digest: run.change_set_digest.clone(),
            },
            remote_head_sha: Some(run.expected_head_sha.clone()),
            canonical_pr_number: Some(7),
            canonical_pr_url: Some("https://example.invalid/pr/7".into()),
            canonical_head_sha: Some(run.expected_head_sha.clone()),
        };

        reconcile_unresolved_delivery_mutation_intents(
            &pool,
            &claimed,
            &competitor,
            Some(&remote),
            &mut takeover,
        )
        .await
        .unwrap();

        assert_eq!(*remote.observed_targets.lock().unwrap(), vec![target]);
        assert_eq!(
            remote.dispatches.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        let status: String = sqlx::query_scalar(
            "SELECT status FROM delivery_mutation_intents WHERE intent_id='release-exact-intent'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(status, "reconciled_committed");
    }

    #[tokio::test]
    async fn committed_release_intent_still_fences_local_absence_replay() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        delivery_run::ensure_schema(&pool).await.unwrap();
        let owner = ProcessIdentity::new("release-owner-committed", "1.79.2", "17902");
        let competitor = ProcessIdentity::new("release-competitor-committed", "1.79.2", "17902");
        let now = chrono::Utc::now().timestamp_millis();
        let run = NewDeliveryRun {
            id: "release-takeover-committed-run".into(),
            objective_id: "objective-opaque-release-committed".into(),
            run_kind: "deliver_changes".into(),
            session_id: Some("session".into()),
            root_turn_id: Some("turn".into()),
            task_segment_id: Some("segment".into()),
            task_id: None,
            workspace_path: "/workspace".into(),
            worktree_identity: "worktree:release-committed".into(),
            repo_identity: "repo:release-committed".into(),
            base_branch: "main".into(),
            head_branch: "feature".into(),
            change_set_digest: "digest".into(),
            expected_head_sha: "delivery-feature-head".into(),
            canonical_pr_number: Some(7),
            canonical_pr_url: Some("https://example.invalid/pr/7".into()),
            canonical_head_sha: Some("delivery-feature-head".into()),
            requested_ceiling: "through_release".into(),
            reached_ceiling: "merged".into(),
            stage: "release".into(),
            status: "waiting".into(),
            wait_class: Some("external_state_uncertain".into()),
            next_action: Some("observe_only_reconcile".into()),
            next_action_authorized: true,
            autonomous_completion: true,
        };
        let epoch = delivery_run::create_delivery_run(&pool, &run, &owner, now, 60_000)
            .await
            .unwrap();
        let target = delivery::ReleaseDispatchTarget {
            workflow: "auto-release.yml".into(),
            git_ref: run.base_branch.clone(),
            head_sha: "release-main-head".into(),
        };
        assert!(delivery_run::begin_delivery_mutation_intent(
            &pool,
            "release-committed-intent",
            &run.id,
            &owner,
            epoch,
            "provider_release_trigger",
            &target.operation_key(),
            Some(&serde_json::to_string(&target).unwrap()),
            now + 1,
        )
        .await
        .unwrap());
        assert!(delivery_run::resolve_delivery_mutation_intent_committed(
            &pool,
            "release-committed-intent",
            &owner,
            epoch,
            Some(r#"{"dispatch":"accepted"}"#),
            now + 2,
        )
        .await
        .unwrap());
        sqlx::query("UPDATE delivery_runs SET lease_expires_at=? WHERE id=?")
            .bind(now - 1)
            .bind(&run.id)
            .execute(&pool)
            .await
            .unwrap();
        let claimed = delivery_run::plan_startup_recovery(&pool, &competitor, now + 3, 60_000)
            .await
            .unwrap()
            .claimed
            .into_iter()
            .next()
            .unwrap();
        let remote = LiveOnlyReleaseObserver {
            dispatches: std::sync::atomic::AtomicUsize::new(0),
            release_observation: std::sync::Mutex::new(Some(
                delivery::ReleaseDispatchObservation::Triggered {
                    run_id: "workflow-run-committed".into(),
                    status: "completed".into(),
                    head_sha: target.head_sha.clone(),
                    detail: "https://example.invalid/actions/runs/committed".into(),
                },
            )),
            observed_targets: std::sync::Mutex::new(Vec::new()),
        };
        let mut takeover = delivery::DeliveryTakeoverObservation {
            identity: DeliveryIdentitySnapshot {
                repo_identity: run.repo_identity.clone(),
                worktree_identity: run.worktree_identity.clone(),
                head_sha: run.expected_head_sha.clone(),
                change_set_digest: run.change_set_digest.clone(),
            },
            remote_head_sha: Some(run.expected_head_sha.clone()),
            canonical_pr_number: Some(7),
            canonical_pr_url: run.canonical_pr_url.clone(),
            canonical_head_sha: run.canonical_head_sha.clone(),
        };

        assert!(
            reconcile_unresolved_delivery_mutation_intents(
                &pool,
                &claimed,
                &competitor,
                Some(&remote),
                &mut takeover,
            )
            .await
            .unwrap(),
            "a committed release dispatch still proves DB begin occurred and must fence local absence replay"
        );
        assert_eq!(*remote.observed_targets.lock().unwrap(), vec![target]);
        assert_eq!(
            remote.dispatches.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        let status: String = sqlx::query_scalar(
            "SELECT status FROM delivery_mutation_intents WHERE intent_id='release-committed-intent'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(status, "reconciled_committed");
    }

    #[tokio::test]
    async fn contextual_root_turns_share_one_durable_objective() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE objectives (
                id TEXT PRIMARY KEY,
                delivery_run_id TEXT
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE chat_task_segments (
                id TEXT PRIMARY KEY,
                previous_segment_id TEXT
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE chat_turn_state (
                root_turn_id TEXT PRIMARY KEY,
                task_segment_id TEXT,
                objective_id TEXT
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO chat_task_segments(id, previous_segment_id) VALUES
             ('segment-a', NULL), ('segment-b', 'segment-a')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO chat_turn_state(root_turn_id, task_segment_id, objective_id) VALUES
             ('turn-a', 'segment-a', 'objective-opaque-uuid'),
             ('turn-b', 'segment-b', 'objective-opaque-uuid')",
        )
        .execute(&pool)
        .await
        .unwrap();

        let mut first = ExecCtx::new(std::path::PathBuf::from("/tmp"), Some(pool.clone()));
        first.root_turn_id = Some("turn-a".into());
        let mut continuation = ExecCtx::new(std::path::PathBuf::from("/tmp"), Some(pool.clone()));
        continuation.root_turn_id = Some("turn-b".into());

        let first_identity = durable_objective_identity(&pool, &first).await.unwrap();
        let continuation_identity = durable_objective_identity(&pool, &continuation)
            .await
            .unwrap();
        assert_eq!(first_identity.0, "objective-opaque-uuid");
        assert_eq!(continuation_identity.0, first_identity.0);
        assert_eq!(continuation_identity.1.as_deref(), Some("segment-b"));
    }

    #[tokio::test]
    async fn delivery_refuses_legacy_string_fallback_without_unified_objective_binding() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE chat_turn_state (
                root_turn_id TEXT PRIMARY KEY,
                task_segment_id TEXT,
                objective_id TEXT
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO chat_turn_state(root_turn_id, task_segment_id, objective_id)
             VALUES ('legacy-turn', 'legacy-segment', NULL)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let mut ctx = ExecCtx::new(std::path::PathBuf::from("/tmp"), Some(pool.clone()));
        ctx.root_turn_id = Some("legacy-turn".into());

        let error = durable_objective_identity(&pool, &ctx).await.unwrap_err();
        assert!(error.to_string().contains("unified objective identity"));
    }

    #[tokio::test]
    async fn task_delivery_uses_the_unified_objective_binding() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE task_runs (
                id TEXT PRIMARY KEY,
                objective_id TEXT
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO task_runs(id, objective_id)
             VALUES ('task-run', 'task-objective-opaque-uuid')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let mut ctx = ExecCtx::new(std::path::PathBuf::from("/tmp"), Some(pool.clone()));
        ctx.task_id = Some("task-run".into());

        let identity = durable_objective_identity(&pool, &ctx).await.unwrap();
        assert_eq!(identity, ("task-objective-opaque-uuid".into(), None));
    }

    // ── M109/R3: a rewritten PR body is display content, not a lost side effect

    #[test]
    fn m109_pr_body_divergence_adopts_the_observed_body() {
        let intent_key = delivery::external_operation_key(
            "provider_pr_body_update",
            &["913", "old body", "fix/branch", "main", "abc123"],
        );
        let confirmation = pr_body_update_confirmation(
            913,
            "new body written by the orchestrator",
            Some(913),
            &intent_key,
            "fix/branch",
            "main",
            "abc123",
        )
        .expect("a rewritten body must not block the delivery");

        assert_eq!(
            confirmation.get("confirmation").and_then(Value::as_str),
            Some("pr_body_adopted_observed_body")
        );
        assert_eq!(confirmation.get("adopted").and_then(Value::as_bool), Some(true));
        assert_eq!(
            confirmation.get("intent_operation_key").and_then(Value::as_str),
            Some(intent_key.as_str())
        );
        assert_eq!(
            confirmation.get("body_digest").and_then(Value::as_str),
            Some(
                delivery::external_operation_key("body", &["new body written by the orchestrator"])
                    .as_str()
            )
        );
    }

    #[test]
    fn m109_pr_body_matching_still_reports_matches() {
        let intent_key = delivery::external_operation_key(
            "provider_pr_body_update",
            &["913", "same body", "fix/branch", "main", "abc123"],
        );
        let confirmation = pr_body_update_confirmation(
            913,
            "same body",
            Some(913),
            &intent_key,
            "fix/branch",
            "main",
            "abc123",
        )
        .expect("an unchanged body reconciles");
        assert_eq!(
            confirmation.get("confirmation").and_then(Value::as_str),
            Some("pr_body_matches")
        );
        assert_eq!(confirmation.get("adopted").and_then(Value::as_bool), None);
    }

    #[test]
    fn m109_pr_body_from_a_foreign_pull_request_still_fails_closed() {
        let intent_key = delivery::external_operation_key(
            "provider_pr_body_update",
            &["913", "body", "fix/branch", "main", "abc123"],
        );
        let error = pr_body_update_confirmation(
            704,
            "body",
            Some(913),
            &intent_key,
            "fix/branch",
            "main",
            "abc123",
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("different pull request"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn m117_resume_retains_recorded_ceiling_within_authorization() {
        let db = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1)
            .connect("sqlite::memory:").await.unwrap();
        sqlx::query("CREATE TABLE delivery_runs(id TEXT, requested_ceiling TEXT)").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO delivery_runs VALUES ('same-run', 'through_merge')").execute(&db).await.unwrap();
        let (ceiling, note) = resume_ceiling(&db, "same-run", DeliveryCeiling::ThroughMerge,
            Some(DeliveryCeiling::ThroughCiGreen)).await.unwrap();
        assert_eq!(ceiling, DeliveryCeiling::ThroughMerge);
        assert!(note.unwrap().contains("沿用 through_merge"));
        assert!(resume_ceiling(&db, "same-run", DeliveryCeiling::PrOnly,
            Some(DeliveryCeiling::PrOnly)).await.is_err());
        let stored: String = sqlx::query_scalar("SELECT requested_ceiling FROM delivery_runs WHERE id='same-run'")
            .fetch_one(&db).await.unwrap();
        assert_eq!(stored, "through_merge");
        let (new_ceiling, note) = resume_ceiling(&db, "new-run", DeliveryCeiling::ThroughMerge,
            Some(DeliveryCeiling::PrOnly)).await.unwrap();
        assert_eq!(new_ceiling, DeliveryCeiling::PrOnly);
        assert!(note.is_none());
    }

    #[tokio::test]
    async fn m227_off_returns_local_commit_guidance_without_delivery_state() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = ExecCtx::new(temp.path().into(), None);
        let output = execute(json!({"ceiling":"off"}), &ctx).await.unwrap();
        assert!(!output.is_error, "off must not require delivery settings or authority");
        let value = serde_json::to_value(output).unwrap().to_string();
        assert!(value.contains("bash") && value.contains("git add") && value.contains("git commit"), "{value}");
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
        let description = definition().function.description;
        assert!(description.contains("local-only"));
        assert!(!description.contains("do NOT hand-run git in bash"));
    }

    #[tokio::test]
    async fn m117_invalid_ceiling_is_an_ordinary_correctable_tool_error() {
        let temp = tempfile::tempdir().unwrap();
        let mut ctx = ExecCtx::new(temp.path().into(), None);
        ctx.settings = Some(crate::config::settings::Settings::default());
        let output = execute(json!({"ceiling": "typo"}), &ctx).await
            .expect("argument errors must not abort the agent loop");
        assert!(output.is_error);
        assert!(serde_json::to_value(output).unwrap().to_string().contains("无效 ceiling"));
        let retry = execute(json!({"ceiling": "pr_only"}), &ctx).await.unwrap();
        assert!(!serde_json::to_value(retry).unwrap().to_string().contains("无效 ceiling"));
    }

    #[tokio::test]
    async fn m117_bad_branch_is_an_ordinary_tool_error() {
        let temp = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(temp.path()).unwrap();
        let signature = git2::Signature::now("Synthetic", "fixture@example.invalid").unwrap();
        let tree_id = repo.index().unwrap().write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        repo.commit(Some("HEAD"), &signature, &signature, "fixture", &tree, &[]).unwrap();
        let db = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1)
            .connect("sqlite::memory:").await.unwrap();
        sqlx::query("CREATE TABLE task_runs(id TEXT, objective_id TEXT)").execute(&db).await.unwrap();
        sqlx::query("INSERT INTO task_runs VALUES ('task', 'objective')").execute(&db).await.unwrap();
        let mut ctx = ExecCtx::new(temp.path().into(), Some(db));
        ctx.task_id = Some("task".into());
        ctx.settings = Some(crate::config::settings::Settings::default());
        let output = execute(json!({"expect_branch": "wrong-branch"}), &ctx).await
            .expect("a correctable branch argument must reach the model, not recovery");
        assert!(output.is_error);
    }

    #[tokio::test]
    async fn m116_tool_refuses_above_session_before_repository_side_effects() {
        let db = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1)
            .connect("sqlite::memory:").await.unwrap();
        sqlx::query("CREATE TABLE sessions(id TEXT PRIMARY KEY, delivery_ceiling TEXT)")
            .execute(&db).await.unwrap();
        sqlx::query("INSERT INTO sessions VALUES ('synthetic-m116', 'pr_only')")
            .execute(&db).await.unwrap();
        let temp = tempfile::tempdir().unwrap();
        let mut ctx = ExecCtx::new(temp.path().into(), Some(db));
        ctx.session_id = Some("synthetic-m116".into());
        ctx.settings = Some(crate::config::settings::Settings::default());
        assert_eq!(load_session_delivery_ceiling(&ctx).await, Some(DeliveryCeiling::PrOnly));
        let output = execute(json!({"ceiling": "merged"}), &ctx).await.unwrap();
        let value = serde_json::to_value(&output).unwrap().to_string();
        assert!(value.contains("本会话已授权的交付上限"), "{value}");
        assert!(!value.contains("请回到原任务的原工作区"), "{value}");
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
    }

    #[test]
    fn m116_ceiling_above_the_session_authorization_is_refused_with_a_readable_reason() {
        use DeliveryCeiling::*;
        // The production shape: global setting pr_only, dispatch authorized
        // merged, the agent asked for through_merge.
        assert_eq!(resolve_authorized_ceiling(ThroughRelease, Some(ThroughMerge)), ThroughMerge);
        assert_eq!(resolve_authorized_ceiling(PrOnly, Some(ThroughMerge)), PrOnly);
        assert_eq!(
            ceiling_request_refusal(ThroughRelease, Some(ThroughMerge), Some(ThroughMerge)),
            None,
            "a request inside the session authorization is not refused"
        );
        // Unchanged behaviour when the session declared nothing.
        assert_eq!(resolve_authorized_ceiling(PrOnly, None), PrOnly);
        let refusal = ceiling_request_refusal(PrOnly, Some(PrOnly), Some(ThroughMerge))
            .expect("a request above the session authorization is refused");
        assert!(refusal.contains("本会话已授权的交付上限"), "{refusal}");
        assert!(refusal.contains("pr_only"), "{refusal}");
        assert!(refusal.contains("through_merge"), "{refusal}");
        assert!(
            !refusal.contains("请回到原任务的原工作区"),
            "the caller is in the original workspace: {refusal}"
        );
        // A session may narrow the global setting; the narrowed bound wins.
        assert_eq!(resolve_authorized_ceiling(ThroughRelease, Some(PrOnly)), PrOnly);
        // `off` is an absolute veto: no message turns delivery back on.
        assert_eq!(resolve_authorized_ceiling(Off, Some(ThroughRelease)), Off);
        assert!(ceiling_request_refusal(Off, Some(ThroughRelease), Some(PrOnly)).is_some());
    }
}
