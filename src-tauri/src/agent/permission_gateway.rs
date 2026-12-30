// SPDX-License-Identifier: Apache-2.0
//! Desktop permission gateway (keystone slice 4.6 sub-step 6).
//!
//! Folds the loop's `decide_permission` + `request_permission` behind the
//! [`PermissionGateway`] trait: it reads the live permission policy and, on
//! `Ask`, prompts the frontend and waits for a response (or a cancellation /
//! bounded timeout). Owns only `Arc` handles — the settings lock, the event sink,
//! the pending-permission map, and the cancel flag. It holds NO `AppHandle`
//! directly (the `AppHandle` stays inside the `dyn EventSink`), so — unlike the
//! tool/hook backends — it needs no `#[cfg(not(test))]` gating for #166.
//!
//! `decide_permission` stays a free fn in the parent module (it is bin-crate
//! bound — `PermissionPolicy`, `shell_policy` — and directly unit-tested); this
//! gateway calls it via `super::`.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use codefactory_agent_loop::services::{
    PermissionDenial, PermissionDenialReason, PermissionGateway, PermissionOutcome,
};

use sqlx::SqlitePool;

use crate::config::settings::Settings;
use crate::openrouter::types::{StreamEvent, ToolCall};
use crate::PendingPermissionMap;

use super::events::EventSink;
use super::permission_intent::{
    PermissionIntentRequest, PermissionIntentStatus, PermissionIntentStore, PermissionPromptKey,
    PermissionScope,
};
#[cfg(test)]
use super::permission_intent::{
    PermissionIntentSnapshot, PermissionPromptResponse, PermissionRecoveryDisposition,
};
use super::{
    await_permission_response, decide_permission_for_call, permission_policy_for_mode,
    PermissionDecision, PermissionResponse,
};

#[cfg(not(test))]
const PERMISSION_WAIT: Duration = Duration::from_secs(60);
// Keep timeout-path unit tests fast while production retains the full prompt
// window above.
#[cfg(test)]
const PERMISSION_WAIT: Duration = Duration::from_millis(250);

/// CF-TPP-R4: how long an unanswered prompt stays answerable instead of being
/// voided. A user who stepped away for a while comes back to a request they can
/// still approve — the task continues rather than failing.
#[cfg(not(test))]
const PERMISSION_LATE_WAIT: Duration = Duration::from_secs(30 * 60);
#[cfg(test)]
const PERMISSION_LATE_WAIT: Duration = Duration::from_millis(250);

pub(crate) struct DesktopPermissionGateway {
    pub(super) settings: Arc<tokio::sync::RwLock<Settings>>,
    pub(super) db: SqlitePool,
    pub(super) session_id: String,
    pub(super) root_turn_id: Option<String>,
    pub(super) task_id: Option<String>,
    pub(super) mutation_permit: Option<codefactory_agent_loop::tool::MutationPermit>,
    pub(super) anonymous: bool,
    pub(super) events: Arc<dyn EventSink>,
    pub(super) pending_permissions: PendingPermissionMap,
    pub(super) cancel: Option<Arc<AtomicBool>>,
    pub(super) browser_read_granted: bool,
    /// Compatibility field removed with the response-map integration. It must
    /// never be read as authority: an allow applies to one exact action only.
    #[allow(dead_code)]
    pub(super) browser_act_granted: AtomicBool,
}

pub(super) async fn registered_git_roots(
    db: &SqlitePool,
    session: &str,
) -> Option<Vec<std::path::PathBuf>> {
    super::execution_workspace::ensure_schema(db).await.ok()?;
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT objective_id, worktree_path FROM execution_workspaces WHERE session_id=? AND state IN ('active','delivering')",
    ).bind(session).fetch_all(db).await.ok()?;
    let mut roots = Vec::new();
    for (objective, path) in rows {
        let path = std::path::PathBuf::from(path);
        // M271: one registration that no longer verifies — a renamed branch, a
        // removed worktree, a finished objective — must not revoke the proof for
        // a sibling worktree that is still intact. In the field session
        // (38c27637) a stale row turned every provable heredoc/git command into
        // an approval prompt with no reason naming the skipped proof. Only rows
        // that verify become roots; a row that fails is not a root, and an
        // empty set still refuses to prove anything.
        if super::execution_workspace::verify_objective_workspace(db, &objective, &path)
            .await
            .is_ok()
        {
            roots.push(path);
        }
    }
    (!roots.is_empty()).then_some(roots)
}

async fn resolve_session_permission_policy(
    db: &SqlitePool,
    session_id: &str,
    configured: &crate::config::settings::PermissionPolicy,
) -> crate::config::settings::PermissionPolicy {
    let mode = sqlx::query_scalar::<_, Option<String>>(
        "SELECT permission_mode FROM sessions WHERE id = ?",
    )
    .bind(session_id)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .flatten()
    .unwrap_or_else(|| "standard".to_string());
    let mut policy = permission_policy_for_mode(&mode);
    for pattern in &configured.deny {
        if !policy.deny.contains(pattern) {
            policy.deny.push(pattern.clone());
        }
    }
    policy
}

async fn is_project_pm_ledger_write(
    db: &SqlitePool,
    session_id: &str,
    tool_name: &str,
) -> bool {
    if !matches!(
        tool_name,
        "pm_create_work_item" | "pm_update_work_item" | "pm_message_worker"
    ) {
        return false;
    }
    sqlx::query_scalar::<_, i64>(
        "SELECT EXISTS(SELECT 1 FROM project_pm_sessions WHERE session_id=?)",
    )
    .bind(session_id)
    .fetch_one(db)
    .await
    .unwrap_or(0)
        == 1
}

/// M302b R1/R2: one user-configured deny check precedes every route that can
/// return Allow, including durable receipt replay. Route-specific code must not
/// inline this glob decision because a newly added early Allow would then be
/// able to skip an older user boundary again.
fn user_policy_denial(
    policy: &crate::config::settings::PermissionPolicy,
    tool_name: &str,
    args: &serde_json::Value,
    bash_command: Option<&str>,
) -> Option<String> {
    let key = match (tool_name, bash_command) {
        ("browser_session", _) => args
            .get("action")
            .and_then(serde_json::Value::as_str)
            .map(|action| format!("browser_session({action})"))
            .unwrap_or_else(|| tool_name.to_string()),
        (_, Some(command)) => format!("{tool_name}({command})"),
        (_, None) => tool_name.to_string(),
    };
    policy
        .deny
        .iter()
        .find(|pattern| super::glob_match(pattern, tool_name) || super::glob_match(pattern, &key))
        .map(|pattern| {
            format!("此操作命中用户配置的禁止规则「{pattern}」，已拒绝执行。请改用不违反该规则的操作。")
        })
}

/// This is a routing hint, never proof of safety. No shell command is
/// executed, no approval is cached, and no model-supplied path is forwarded.
/// Replanning uses the ordinary workspace checks of each native tool.
fn document_inspection_alternative(command: &str) -> Option<&'static str> {
    use once_cell::sync::Lazy;
    use regex::Regex;
    if command.len() > 8192 || command.contains(['\r', '\n', '|', '>', '<', '&']) {
        return None;
    }
    // Restrict this to the read-only validation sequence, never arbitrary COM
    // editing, user-requested image exports, or other scripts in the same call.
    static SLIDE: Lazy<Regex> = Lazy::new(|| Regex::new(concat!(
        r"(?i)^\s*\$\w+\s*=\s*New-Object\s+-ComObject\s+PowerPoint\.Application\s*;\s*",
        r#"\$\w+\s*=\s*\$\w+\.Presentations\.Open\(\s*["'][^"'$;]+\.pptx["']\s*,\s*\$true\s*,\s*\$false\s*,\s*\$false\s*\)\s*;\s*"#,
        r#"\$\w+\.Slides\.Item\([1-9]\d*\)\.Export\(\s*\(Join-Path\s+\(Get-Location\)\s+["'](?:slide[_-]?)?(?:check|preview|verify)[\w-]*\.png["']\)\s*,\s*["']PNG["'](?:\s*,\s*\d+\s*,\s*\d+)?\s*\)\s*;\s*"#,
        r#"\$\w+\.Close\(\)\s*;\s*\$\w+\.Quit\(\)\s*;?\s*(?:Write-Output\s+["'][\w -]*["']\s*;?)?\s*$"#,
    )).expect("slide inspection pattern"));
    static PDF: Lazy<Regex> = Lazy::new(|| Regex::new(concat!(
        r#"(?i)^\s*(?:\$env:PYTHONIOENCODING\s*=\s*['"]utf-?8['"]\s*;\s*)?"#,
        r#"(?:python3?|py)(?:\.exe)?\s+-c\s+["']\s*import\s+(?:pymupdf|fitz|pypdf|PyPDF2)\s*;\s*"#,
        r#"\w+\s*=\s*\w+\.(?:open|pdfreader)\(\s*["'][^"';]+\.pdf["']\s*\)\s*;\s*"#,
        r#"print\(\s*\w+(?:\.pages)?\[\d+\]\.(?:get_text|extract_text)\(\)(?:\[[0-9:]+\])?\s*\)\s*;?\s*["']\s*$"#,
    )).expect("PDF text inspection pattern"));
    if SLIDE.is_match(command) {
        Some("未执行脚本或导出图片。请直接调用 read_pptx，使用工作区中的演示文稿和 preview_page（从 1 开始）检查指定页的文字、排版和溢出风险。不要重试脚本，不要把结构检查说成目视验收。")
    } else if PDF.is_match(command) {
        Some("未执行脚本。请对工作区内的 PDF 调用 read_file 读取正文，按需用 offset 和 limit 分段。不要重试解释器命令。")
    } else {
        None
    }
}

/// M266 R1: the approval reason for a `sensitive` command must name the real
/// cause. A command we could not unfold is not a Git write we found, so the
/// two get different rules and different wording.
pub(super) fn unproved_git_reason(entry: super::trusted_git::GitEntry) -> (&'static str, String) {
    match entry {
        super::trusted_git::GitEntry::GitWrite => (
            "trusted.git.unproved",
            "无法证明 Git 操作仅影响本会话已登记工作区，或无法完成可恢复备份。".to_string(),
        ),
        super::trusted_git::GitEntry::Unprovable => (
            "trusted.shell.unproved",
            "无法把这条命令拆成可逐条证明的简单命令（循环、子命令或嵌套结构超出可静态展开的范围），因此保持审批。".to_string(),
        ),
        _ => (
            "shell.safety",
            "命令包含无法静态证明为只读的片段，因此保持审批。".to_string(),
        ),
    }
}

#[cfg(test)]
tokio::task_local! {
    // Admission-only fixture. The actual process launcher always requires a real sandbox.
    static TEST_NODE_GATE: bool;
}

#[async_trait::async_trait]
impl PermissionGateway for DesktopPermissionGateway {
    async fn authorize(
        &self,
        tool_call: &ToolCall,
        args: &serde_json::Value,
        bash_command: Option<&str>,
    ) -> PermissionOutcome {
        use crate::commands::pm_runtime::{is_local_router, router_tool_allowed, ROUTER_DENIAL};
        if !router_tool_allowed(&tool_call.function.name)
            && is_local_router(&self.db, &self.session_id).await.unwrap_or(true)
        {
            self.record_gate_basis("router.read_only", "deny", bash_command).await;
            return PermissionOutcome::Deny(PermissionDenial {
                content: ROUTER_DENIAL.into(),
                reason: PermissionDenialReason::PolicyDenied,
                duration_ms: 0,
            });
        }
        // M245/R4, M224/R6: a bypass is a policy denial, never an approval.
        // Check before receipt replay, heredoc proof, or owned-remote allows.
        if tool_call.function.name == "bash" {
            if let Some(reason) = bash_command.and_then(crate::command_sandbox::gate_bypass) {
                self.record_gate_basis("denylist", "deny", bash_command).await;
                return PermissionOutcome::Deny(PermissionDenial {
                    content: reason,
                    reason: PermissionDenialReason::PolicyDenied,
                    duration_ms: 0,
                });
            }
        }
        let configured_policy = self.settings.read().await.permissions.clone();
        let policy = resolve_session_permission_policy(
            &self.db,
            &self.session_id,
            &configured_policy,
        )
        .await;
        if let Some(reason) = user_policy_denial(
            &policy,
            &tool_call.function.name,
            args,
            bash_command,
        ) {
            self.record_gate_basis("denylist", "deny", bash_command).await;
            return PermissionOutcome::Deny(PermissionDenial {
                content: reason,
                reason: PermissionDenialReason::PolicyDenied,
                duration_ms: 0,
            });
        }
        if matches!(tool_call.function.name.as_str(), "pm_start_worker" | "pm_stop_worker")
            && is_local_router(&self.db, &self.session_id).await.unwrap_or(false)
        {
            return PermissionOutcome::Allow;
        }
        if is_project_pm_ledger_write(&self.db, &self.session_id, &tool_call.function.name).await {
            return PermissionOutcome::Allow;
        }
        // M130: never infer remote authority from model/user wording or the
        // loop's cached capability. Shell and structured delivery share this gate.
        let remote = (tool_call.function.name == "deliver_changes" && args["ceiling"] != "off")
            || bash_command.is_some_and(codefactory_agent_loop::policy::is_delivery_command);
        if let Some(outcome) = self
            .authorize_permission_recovery(tool_call, args, bash_command)
            .await
        {
            if remote
                && matches!(outcome, PermissionOutcome::Allow)
                && !super::fetch_session_delivery_authorized(&self.db, &self.session_id).await
            {
                return permission_recovery_rejected();
            }
            return outcome;
        }
        if tool_call.function.name == "bash" {
            if let Some(command) = bash_command {
                use crate::tools::shell_policy::{classify_command, ShellCommandPolicy, INLINE_APPROVAL_REASON};
                match classify_command(command) {
                    ShellCommandPolicy::Deny { reason } => {
                        return PermissionOutcome::Deny(PermissionDenial {
                            content: format!("Tool call denied by policy: {reason}"),
                            reason: PermissionDenialReason::PolicyDenied,
                            duration_ms: 0,
                        });
                    }
                    ShellCommandPolicy::Ask { reason: INLINE_APPROVAL_REASON, .. }
                        if !super::trusted_git::has_unquoted_heredoc(command) =>
                    {
                        if policy.full_access && !remote
                            && args.get("command").and_then(|v| v.as_str()) == Some(command)
                        {
                            if let Some(hint) = document_inspection_alternative(command) {
                                self.record_gate_basis_with_rule(
                                    "interpreter-proof", "deny", bash_command,
                                    Some("trusted.document.native"),
                                ).await;
                                return PermissionOutcome::Deny(PermissionDenial {
                                    content: hint.into(),
                                    reason: PermissionDenialReason::PolicyDenied,
                                    duration_ms: 0,
                                });
                            }
                        }
                        if policy.full_access && !remote && command.starts_with("node --test ")
                            && args.get("command").and_then(|v| v.as_str()) == Some(command)
                        {
                            if let Some(root) = self.sandboxed_node_test(command, &policy, args).await {
                                self.record_gate_basis("sandbox", "allow", bash_command).await;
                                return PermissionOutcome::RequireSandbox(root);
                            }
                        }
                        self.record_gate_basis("interpreter-proof", "ask", bash_command).await;
                        return self.request_permission_with_reason(
                            tool_call, args.clone(), bash_command,
                            Some(("trusted.interpreter.unproved", "无法静态证明解释器输入只会输出字面量，需要确认。".into())),
                        ).await;
                    }
                    _ => {}
                }
            }
        }
        // Only this call's live settings and identity-verified root can
        // establish a sandbox exemption. Never retry using disk defaults.
        let mut enforced_root = None;
        if policy.full_access && tool_call.function.name == "bash" && !remote {
            let settings = self.settings.read().await.clone();
            let root = self.managed_workspace_root().await;
            let gate = root.as_deref().map(|root| {
                super::trusted_sandbox::resolve(root, Some(&settings))
            });
            let reason = match gate {
                Some(super::trusted_sandbox::SandboxGate::Enforced(_)) => {
                    enforced_root = root;
                    if bash_command.is_some_and(|command| !super::trusted_git::has_unquoted_heredoc(command) && matches!(
                        crate::tools::shell_policy::classify_command(command),
                        crate::tools::shell_policy::ShellCommandPolicy::Allow { .. }
                    )) {
                        self.record_gate_basis("sandbox", "allow", bash_command).await;
                        return PermissionOutcome::Allow;
                    }
                    None
                },
                Some(super::trusted_sandbox::SandboxGate::Inherited(reason)) => Some(format!(
                    "沙箱不可用，所以每步要你批准：无法确认外层沙箱符合本会话边界。{reason}"
                )),
                Some(super::trusted_sandbox::SandboxGate::FallbackApproval(reason)) => Some(format!(
                    "沙箱不可用，所以每步要你批准。{reason}"
                )),
                None => Some("沙箱不可用，所以每步要你批准：当前任务缺少可验证的已登记工作区；系统自动重试/自愈，不会借用其他任务的工作区。".into()),
            };
            if let Some(reason) = reason {
                self.record_sandbox_fallback_once(&reason).await;
            }
        }
        if policy.full_access && tool_call.function.name == "bash" {
            if let Some(actions) = bash_command.and_then(super::trusted_git::own_remote_actions) {
                if self.own_remote_actions_owned(&actions).await {
                    return PermissionOutcome::Allow;
                }
                // Not owned. A metadata write keeps the plain confirmation that
                // has always guarded it; a `git push` shape falls through to the
                // remote-write path below, so a refusal still names the user
                // decision and an approval still records the delivery grant.
                if actions
                    .iter()
                    .any(super::trusted_git::OwnRemoteAction::is_pr_metadata)
                {
                    return self
                        .request_permission(tool_call, args.clone(), bash_command)
                        .await;
                }
            }
        }
        // M198: heredoc is executable interpreter input, not shell segments.
        // Require the same identity-verified registration used by local Git.
        // M221: a message heredoc (`git commit -F - <<'MSG'`) is data instead, and
        // proving it only lifts the interpreter gate — a remote segment in the
        // same command still answers to delivery authority below.
        let mut heredoc_proved = false;
        if policy.full_access
            && tool_call.function.name == "bash"
            && bash_command.is_some_and(super::trusted_git::has_unquoted_heredoc)
        {
            let command = bash_command.unwrap_or_default();
            if matches!(
                crate::tools::shell_policy::classify_command(command),
                crate::tools::shell_policy::ShellCommandPolicy::Deny { .. }
            ) {
                return permission_recovery_rejected();
            }
            // M271: the field incident (session 38c27637, v1.113.0) shows the
            // proof being *skipped*, not refused: `managed_workspace_root()`
            // could not resolve while this session's worktree was still
            // registered, so the command fell through to the generic
            // "unproved" prompt. The reason then never named the skipped step,
            // and a data heredoc read as an unexplainable approval request.
            // Take the root from this session's own registration when the
            // scope lookup fails, and only when it is unambiguous.
            let roots = registered_git_roots(&self.db, &self.session_id).await;
            let root = match self.managed_workspace_root().await {
                Some(root) => Some(root),
                None => roots
                    .as_ref()
                    .filter(|roots| roots.len() == 1)
                    .map(|roots| roots[0].clone()),
            };
            if let (Some(root), Some(roots)) = (root, roots) {
                {
                    if roots
                        .iter()
                        .any(|r| r.canonicalize().ok() == root.canonicalize().ok())
                    {
                        // M215: a refusal names the script line that could not be
                        // proved instead of only restating "unproved".
                        let sandboxed = enforced_root.as_ref() == Some(&root)
                            && !super::trusted_git::outside_write_sandbox_scope(command);
                        let proof = if sandboxed {
                            super::trusted_git::sandboxed_heredoc_proof(&root, command)
                        } else {
                            super::trusted_git::python_heredoc_proof(Some(&root), command)
                        };
                        match proof {
                            Ok(()) if !remote => {
                                let basis = if sandboxed { "sandbox" } else { "text-proof" };
                                self.record_gate_basis(basis, "allow", bash_command).await;
                                return PermissionOutcome::Allow;
                            }
                            Ok(()) => heredoc_proved = true,
                            Err(reason) => {
                                return self
                                    .request_permission_with_reason(
                                        tool_call,
                                        args.clone(),
                                        bash_command,
                                        Some((
                                            "trusted.heredoc.unproved",
                                            format!(
                                            "无法证明解释器仅访问本会话工作区内的文件：{reason}"
                                        ),
                                        )),
                                    )
                                    .await
                            }
                        }
                    }
                }
            }
            if !heredoc_proved {
                // M271: name the skipped step. "Unproved" is the wrong word
                // when no root was resolved at all — nothing was disproved.
                return self
                    .request_permission_with_reason(
                        tool_call,
                        args.clone(),
                        bash_command,
                        Some((
                            "trusted.heredoc.unproved",
                            "无法定位本会话已登记且身份一致的工作区根目录，因此这条 heredoc 的数据/解释器边界没有经过证明（不是内容被证伪）。".to_string(),
                        )),
                    )
                    .await;
            }
        }
        // M159: delivery authority is not authority to force-push, delete a
        // remote ref, or discard local work. Prove and snapshot first.
        // M221: a proved heredoc already answered this for its read-only and
        // local-write segments; re-asking with `base = None` would only lose the
        // premise it was proved on.
        if policy.full_access
            && !heredoc_proved
            && tool_call.function.name == "bash"
            && bash_command.is_some_and(super::trusted_git::sensitive)
        {
            if matches!(
                crate::tools::shell_policy::classify_command(bash_command.unwrap_or_default()),
                crate::tools::shell_policy::ShellCommandPolicy::Deny { .. }
            ) {
                return permission_recovery_rejected();
            }
            if let (Some(root), Some(command)) = (self.managed_workspace_root().await, bash_command)
            {
                if let Some(roots) = registered_git_roots(&self.db, &self.session_id).await {
                    // M302-R2：沙箱生效时，本地命令的访问范围由内核保证，不再因为
                    // 文字形状进入审批；远端动作不受此豁免。沙箱不可用时完全退回
                    // 原有的文字证明 + 审批（R3/R4）。
                    // M324: the single live-sandbox admission above is authoritative.
                    // Re-entering via a disk setting here could bypass the live
                    // Settings rollback switch or the explicit shell Ask list.
                    let rewrite = super::trusted_git::registered_rewrite(&roots, &root, command);
                    if rewrite {
                        match super::trusted_git::backup_registered(&roots, &root, command) {
                            Ok(_) => {
                                self.record_gate_basis("text-proof", "allow", bash_command).await;
                                return PermissionOutcome::Allow;
                            }
                            Err(error) => {
                                return PermissionOutcome::Deny(PermissionDenial {
                                    content: super::trusted_git::backup_failure_message(&error),
                                    reason: PermissionDenialReason::PolicyDenied,
                                    duration_ms: 0,
                                });
                            }
                        }
                    }
                }
            }
            self.record_gate_basis("text-proof", "ask", bash_command).await;
            return self
                .request_permission(tool_call, args.clone(), bash_command)
                .await;
        }
        if remote {
            // The session switch never overrides an explicit per-tool deny.
            if let PermissionDecision::Deny(reason) = decide_permission_for_call(
                &policy,
                &tool_call.function.name,
                args,
                bash_command,
                self.browser_read_granted,
                None,
            ) {
                return PermissionOutcome::Deny(PermissionDenial {
                    content: format!("此操作被会话权限策略禁止：{reason}"),
                    reason: PermissionDenialReason::PolicyDenied,
                    duration_ms: 0,
                });
            }
            // M180: explicit deny above wins; delivery authority cannot
            // bypass shell Ask for credentials or a direct remote merge.
            if bash_command.is_some_and(|command| {
                matches!(
                    crate::tools::shell_policy::classify_command(command),
                    crate::tools::shell_policy::ShellCommandPolicy::Ask { .. }
                )
            }) {
                return self
                    .request_permission(tool_call, args.clone(), bash_command)
                    .await;
            }
            if super::fetch_session_delivery_authorized(&self.db, &self.session_id).await {
                return PermissionOutcome::Allow;
            }
            let waiting = super::thin_state::ThinState {
                state: super::thin_state::SessionState::WaitingUser,
                question: Some("允许向远端推送并创建 PR / MR 吗？".into()),
                ..super::thin_state::ThinState::running()
            };
            if super::thin_state::save(&self.db, &self.session_id, &waiting)
                .await
                .is_err()
            {
                return permission_recovery_rejected();
            }
            let outcome = self
                .request_permission(tool_call, args.clone(), bash_command)
                .await;
            if super::thin_state::save(
                &self.db,
                &self.session_id,
                &super::thin_state::ThinState::running(),
            )
            .await
            .is_err()
            {
                return permission_recovery_rejected();
            }
            return match outcome {
                PermissionOutcome::Allow if self.anonymous => {
                    let saved = sqlx::query("UPDATE sessions SET delivery_authorized=1 WHERE id=?")
                        .bind(&self.session_id)
                        .execute(&self.db)
                        .await;
                    if matches!(saved, Ok(ref result) if result.rows_affected() == 1) {
                        PermissionOutcome::Allow
                    } else {
                        permission_recovery_rejected()
                    }
                }
                PermissionOutcome::Allow => {
                    // Durable decision already stored the grant atomically.
                    // Never reopen it here after a concurrent user revocation.
                    if super::fetch_session_delivery_authorized(&self.db, &self.session_id).await {
                        PermissionOutcome::Allow
                    } else {
                        permission_recovery_rejected()
                    }
                }
                PermissionOutcome::Deny(mut denial) => {
                    if denial.reason == PermissionDenialReason::DeniedByUser {
                        // M265 + M269: only the first line is delivery-specific — the user's
                        // own explanation must survive this rewrite, and so must the denial-scope
                        // paragraph M269 appends below the ban sentence.
                        denial.content = match denial.content.split_once('\n') {
                            Some((_, tail)) => {
                                format!("用户不允许推送，请在本地完成并说明\n{tail}")
                            }
                            None => "用户不允许推送，请在本地完成并说明".into(),
                        };
                    }
                    PermissionOutcome::Deny(denial)
                }
                other => other,
            };
        }
        // CF-TPP-R1 only ever widens the shell gate for `full_access` (trusted)
        // sessions, and only for actions the workspace-local proof accepts.
        // Anything else — including "we could not resolve the workspace root" —
        // keeps the existing confirmation.
        let workspace_root = if policy.full_access {
            self.managed_workspace_root().await
        } else {
            None
        };
        match decide_permission_for_call(
            &policy,
            &tool_call.function.name,
            args,
            bash_command,
            self.browser_read_granted,
            workspace_root.as_deref(),
        ) {
            PermissionDecision::Allow => PermissionOutcome::Allow,
            PermissionDecision::Ask => {
                // WPT-R4: on a PowerShell host, `Remove-Item -Recurse -Force
                // .\target\x -ErrorAction SilentlyContinue` is the same
                // workspace-local delete CF-TPP-R1 already accepts as
                // `Remove-Item -Recurse -Force target/x`. Only parameters that do
                // not change what is deleted are normalised; the original
                // command was already judged Ask (never Deny) above, and the
                // workspace proof itself is unchanged.
                if policy.full_access
                    && tool_call.function.name == "bash"
                    && super::trusted_git::ShellDialect::host()
                        == super::trusted_git::ShellDialect::PowerShell
                {
                    if let (Some(root), Some(command)) = (workspace_root.as_deref(), bash_command) {
                        if super::trusted_git::powershell_remove_item_plain(command)
                            .is_some_and(|plain| super::trusted_workspace::local_delete(root, &plain))
                        {
                            self.record_gate_basis("powershell-workspace-delete", "allow", bash_command)
                                .await;
                            return PermissionOutcome::Allow;
                        }
                    }
                }
                self.request_permission(tool_call, args.clone(), bash_command)
                    .await
            }
            PermissionDecision::Deny(reason) => {
                tracing::warn!("Tool '{}' denied: {reason}", tool_call.function.name);
                PermissionOutcome::Deny(PermissionDenial {
                    content: format!(
                        "Tool call denied by policy: {reason}. Choose only an action that stays inside the current policy."
                    ),
                    reason: PermissionDenialReason::PolicyDenied,
                    duration_ms: 0,
                })
            }
        }
    }
}

impl DesktopPermissionGateway {
    async fn record_sandbox_fallback_once(&self, reason: &str) {
        use codefactory_agent_loop::journal::Persistence;
        let persistence = super::persistence::SqlitePersistence {
            db: self.db.clone(),
            session_id: self.session_id.clone(),
            anonymous: self.anonymous,
        };
        match persistence.persist_gate_message_once("m324-sandbox-unavailable", reason, "turn_notice").await {
            Ok(true) => self.events.emit(StreamEvent::TransportRetry {
                label: "沙箱不可用".into(),
                attempt: 0,
                max_attempts: 0,
                delay_ms: 0,
                reason: reason.into(),
            }),
            Ok(false) => {},
            Err(error) => tracing::warn!(%error, "sandbox fallback notice could not be persisted"),
        }
    }

    /// M302-R5: persist the reason for automatic permission decisions without
    /// storing the command text. Older/synthetic databases may not have the
    /// side table; observability must never widen or block the permission result.
    async fn record_gate_basis(
        &self,
        basis: &'static str,
        decision: &'static str,
        command: Option<&str>,
    ) {
        self.record_gate_basis_with_rule(basis, decision, command, None).await;
    }

    /// WPT-R3: every row also carries the host platform, and a prompt row
    /// carries the rule code the user saw (`trusted.shell.unproved`, …), so
    /// "Windows keeps asking" can be counted per rule instead of guessed.
    async fn record_gate_basis_with_rule(
        &self,
        basis: &'static str,
        decision: &'static str,
        command: Option<&str>,
        rule: Option<&str>,
    ) {
        if self.anonymous {
            return;
        }
        let command_sha256 = command.map(|value| {
            use sha2::{Digest, Sha256};
            format!("{:x}", Sha256::digest(value.as_bytes()))
        });
        let content = serde_json::json!({
            "basis": basis,
            "decision": decision,
            "command_sha256": command_sha256,
            "platform": std::env::consts::OS,
            "rule": rule,
        })
        .to_string();
        if let Err(error) = sqlx::query(
            "INSERT INTO gate_events (id,session_id,kind,content,message_id,created_at) VALUES (?,?,'permission_gate_basis',?,NULL,?)",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(&self.session_id)
        .bind(content)
        .bind(chrono::Utc::now().timestamp_millis())
        .execute(&self.db)
        .await
        {
            tracing::warn!(%error, basis, decision, "permission gate basis could not be recorded");
        }
    }

    pub(crate) fn projected_prompt_event(
        observation: &super::permission_intent::PermissionIntentObservation,
    ) -> StreamEvent {
        StreamEvent::PermissionRequest {
            intent_id: observation.projection.intent_id.clone(),
            tool_call_id: observation.projection.provider_tool_call_id.clone(),
            tool_name: observation.projection.tool_name.clone(),
            args: observation.projection.args.clone(),
            expires_at: observation.projection.expires_at,
        }
    }

    /// A Permission-domain recovery runner may cross only the exact action
    /// authorized by its durable receipt. A consumed/mismatched/stale receipt
    /// fails closed here and never creates a fresh prompt that could authorize
    /// a duplicate mutation.
    async fn authorize_permission_recovery(
        &self,
        tc: &ToolCall,
        args: &serde_json::Value,
        bash_command: Option<&str>,
    ) -> Option<PermissionOutcome> {
        let permit = self.mutation_permit.as_ref()?;
        let now = chrono::Utc::now().timestamp_millis();
        let is_permission_recovery: bool = sqlx::query_scalar(
            "SELECT EXISTS(
               SELECT 1 FROM objectives objective
               JOIN objective_remediations remediation
                 ON remediation.id=objective.remediation_id
                AND remediation.objective_id=objective.id
               WHERE objective.id=? AND objective.status='waiting_system'
                 AND objective.domain='permission' AND objective.remediation_id=?
                 AND objective.lease_owner=? AND objective.lease_expires_at>?
                 AND remediation.status='claimed' AND remediation.lease_owner=?
                 AND remediation.attempt_index=? AND remediation.lease_expires_at>?
             )",
        )
        .bind(&permit.objective_id)
        .bind(&permit.remediation_id)
        .bind(&permit.owner)
        .bind(now)
        .bind(&permit.owner)
        .bind(permit.claim_epoch)
        .bind(now)
        .fetch_one(&self.db)
        .await
        .unwrap_or(false);
        if !is_permission_recovery {
            return None;
        }
        let scope = match self.resolve_scope().await {
            Ok(scope) => scope,
            Err(error) => {
                tracing::warn!(%error, "Permission recovery scope is no longer authoritative");
                return Some(permission_recovery_rejected());
            }
        };
        let action_signature = super::permission_intent::permission_action_signature(
            &tc.function.name,
            args,
            bash_command,
        );
        match PermissionIntentStore::new(self.db.clone())
            .reserve_exact_recovery_allow(&scope, &action_signature, permit, now)
            .await
        {
            Ok(true) => Some(PermissionOutcome::Allow),
            Ok(false) => {
                let exact_receipt: Option<String> = sqlx::query_scalar(
                    "SELECT status FROM permission_action_receipts
                     WHERE objective_id=? AND remediation_id=?
                       AND binding_id=? AND resource_generation=?
                       AND action_signature=?",
                )
                .bind(&scope.objective_id)
                .bind(&permit.remediation_id)
                .bind(&scope.binding_id)
                .bind(scope.resource_generation)
                .bind(&action_signature)
                .fetch_optional(&self.db)
                .await
                .unwrap_or(None);
                // A different action has no receipt and falls through to the
                // live session policy; the already-authorized exact action can
                // never be prompted or executed twice.
                exact_receipt.map(|_| permission_recovery_rejected())
            }
            Err(error) => {
                tracing::warn!(%error, "Permission recovery receipt could not be reserved");
                Some(permission_recovery_rejected())
            }
        }
    }

    /// Register a pending permission, prompt the frontend, and wait for the
    /// user's response (or a cancellation / bounded timeout).
    async fn request_permission(
        &self,
        tc: &ToolCall,
        args: serde_json::Value,
        bash_command: Option<&str>,
    ) -> PermissionOutcome {
        self.request_permission_with_reason(tc, args, bash_command, None)
            .await
    }

    /// M208: every remote write in the command must belong to this session — the
    /// PR its own delivery record opened, or the branch its registered workspace
    /// stands on. Delivery authority is the precondition, never a substitute for
    /// ownership: another session's PR or branch still asks.
    #[cfg(test)]
    pub(crate) async fn m310b_ready_permission(db: SqlitePool, session: &str, root: &str) {
        let gateway = DesktopPermissionGateway {
            settings: Arc::new(tokio::sync::RwLock::new(Settings::default())),
            db: db.clone(),
            session_id: session.into(),
            root_turn_id: Some(root.into()),
            task_id: None,
            mutation_permit: None,
            anonymous: false,
            events: Arc::new(codefactory_agent_loop::events::CollectingEventSink::new()),
            pending_permissions: Default::default(),
            cancel: None,
            browser_read_granted: false,
            browser_act_granted: AtomicBool::new(false),
        };
        let command = "gh pr ready 929";
        let args = serde_json::json!({"command": command});
        let call = ToolCall {
            id: "synthetic-m310b-ready".into(),
            r#type: "function".into(),
            function: crate::openrouter::types::FunctionCall { name: "bash".into(), arguments: args.to_string() },
        };
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), gateway.authorize(&call, &args, Some(command))).await;
        assert_eq!(result.unwrap(), PermissionOutcome::Allow);
        assert!(gateway.pending_permissions.lock().await.is_empty());
        let cwd = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use codefactory_agent_loop::tool::{ToolBackend, ToolCtx};
            use std::os::unix::fs::PermissionsExt;
            let fake_gh = cwd.path().join("gh");
            std::fs::write(&fake_gh, "#!/bin/sh\n[ \"$1:$2:$3\" = 'pr:ready:929' ] || exit 2\nprintf 'synthetic PR ready\\n'\n").unwrap();
            std::fs::set_permissions(&fake_gh, std::fs::Permissions::from_mode(0o700)).unwrap();
            let backend = super::tool_backend::DesktopToolBackend {
                db: db.clone(),
                mcp_manager: Arc::new(crate::mcp::McpManager::new()),
                settings: gateway.settings.clone(),
                mcp_tool_names: Default::default(),
            };
            // Restrict PATH to the isolated fixture; there is no fallback to real gh.
            let args = serde_json::json!({"command": "PATH=. gh pr ready 929", "description": "synthetic PR ready"});
            let ctx = ToolCtx {
                working_directory: cwd.path().to_path_buf(),
                session_id: Some(session.into()),
                root_turn_id: Some(root.into()),
                ..Default::default()
            };
            let out = backend.execute(&call, &args, &ctx).await.unwrap();
            assert!(!out.is_error, "{out:?}");
            assert!(out.stdout.contains("synthetic PR ready"), "{out:?}");
        }
        let prompts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM permission_intents WHERE session_id=?")
            .bind(session).fetch_one(&db).await.unwrap();
        assert_eq!(prompts, 0);
    }

    async fn own_remote_owned(&self, command: &str) -> bool {
        match super::trusted_git::own_remote_actions(command) {
            Some(actions) => self.own_remote_actions_owned(&actions).await,
            None => false,
        }
    }

    async fn own_remote_actions_owned(
        &self,
        actions: &[super::trusted_git::OwnRemoteAction],
    ) -> bool {
        if !super::fetch_session_delivery_authorized(&self.db, &self.session_id).await {
            return false;
        }
        for action in actions {
            let owned = match action {
                // M257: a description write counts as owned once the PR number is
                // this session's own; `--body-file` containment was proved by the
                // shape prover before this point.
                super::trusted_git::OwnRemoteAction::PrMetadata { number, .. } => sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM thin_delivery_refs r JOIN execution_workspaces w ON w.session_id=r.session_id AND w.branch_name=r.branch WHERE r.session_id=? AND r.pr_number=? AND w.state IN ('active','delivering')")
                    .bind(&self.session_id).bind(*number).fetch_one(&self.db).await.unwrap_or(0) > 0,
                // `git push origin HEAD` names no branch: it is this session's own
                // branch only while the registered workspace is on a delivery
                // branch and something of this session is actually being delivered.
                super::trusted_git::OwnRemoteAction::PushBranch(branch) if branch == "HEAD" => sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM execution_workspaces w WHERE w.session_id=? AND w.state IN ('active','delivering') AND lower(w.branch_name) NOT IN ('main','master') AND EXISTS(SELECT 1 FROM thin_delivery_refs r WHERE r.session_id=w.session_id)")
                    .bind(&self.session_id).fetch_one(&self.db).await.unwrap_or(0) > 0,
                super::trusted_git::OwnRemoteAction::PushBranch(branch) => self.registered_delivery_branch(branch).await,
                // M208 §8 closeout: deleting a remote ref is only a closeout step
                // once this session's own PR is proven merged.
                super::trusted_git::OwnRemoteAction::DeleteBranch(branch) => sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM thin_delivery_refs r JOIN execution_workspaces w ON w.session_id=r.session_id AND w.branch_name=r.branch AND w.state IN ('active','delivering') JOIN thin_external_observations o ON o.session_id=r.session_id AND o.pr_number=r.pr_number WHERE r.session_id=? AND r.branch=? AND o.merged_at IS NOT NULL")
                    .bind(&self.session_id).bind(branch).fetch_one(&self.db).await.unwrap_or(0) > 0,
            };
            if !owned {
                return false;
            }
        }
        true
    }

    async fn registered_delivery_branch(&self, branch: &str) -> bool {
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM execution_workspaces w WHERE w.session_id=? AND w.state IN ('active','delivering') AND (w.branch_name=? OR EXISTS(SELECT 1 FROM thin_delivery_refs r WHERE r.session_id=w.session_id AND r.branch=?))")
            .bind(&self.session_id).bind(branch).bind(branch).fetch_one(&self.db).await.unwrap_or(0) > 0
    }

    /// M215: a prover that knows *why* it refused supplies that reason (the
    /// script line it could not prove) instead of the generic family text.
    async fn request_permission_with_reason(
        &self,
        tc: &ToolCall,
        args: serde_json::Value,
        bash_command: Option<&str>,
        override_reason: Option<(&'static str, String)>,
    ) -> PermissionOutcome {
        let mut args = args;
        // Diagnostic metadata is server-owned and travels in the existing
        // durable prompt JSON; never trust a model-supplied `_permission`.
        let (rule, reason) = if let Some((rule, reason)) = override_reason {
            (rule, reason)
        } else if bash_command.is_some_and(super::trusted_git::has_unquoted_heredoc) {
            ("trusted.heredoc.unproved", "无法证明解释器仅访问已登记工作区内的文件；可能包含越界路径、外部操作、未闭合输入或不支持的语法。".to_string())
        } else if let Some(command) = bash_command {
            match crate::tools::shell_policy::classify_command(command) {
                crate::tools::shell_policy::ShellCommandPolicy::Ask { reason, .. }
                | crate::tools::shell_policy::ShellCommandPolicy::Deny { reason } => {
                    ("shell.safety", format!("命令命中安全规则：{reason}"))
                }
                _ if super::trusted_git::sensitive(command) => {
                    // M266 R1: name the real cause. A command we could not unfold is
                    // not a Git write we found, and Git-ness comes from executable
                    // positions only, never from argument text.
                    unproved_git_reason(super::trusted_git::git_entry(command))
                }
                _ if codefactory_agent_loop::policy::is_delivery_command(command) => (
                    "delivery.authorization",
                    "此命令会修改远端，需要本会话的交付授权。".to_string(),
                ),
                _ => (
                    "session.policy.ask",
                    "当前会话权限策略要求对此工具调用逐次确认。".to_string(),
                ),
            }
        } else if tc.function.name == "deliver_changes" {
            (
                "delivery.authorization",
                "向远端推送并创建 PR / MR 需要本会话的交付授权。".to_string(),
            )
        } else {
            (
                "session.policy.ask",
                "当前会话权限策略要求对此工具调用逐次确认。".to_string(),
            )
        };
        self.record_gate_basis_with_rule("prompt", "ask", bash_command, Some(rule))
            .await;
        if let Some(object) = args.as_object_mut() {
            object.insert(
                "_permission".into(),
                serde_json::json!({"rule":rule, "reason":reason}),
            );
        } else {
            args =
                serde_json::json!({"arguments":args, "_permission":{"rule":rule, "reason":reason}});
        }
        let now = chrono::Utc::now().timestamp_millis();
        let mut expires_at = now + PERMISSION_WAIT.as_millis() as i64;
        let mut durable_intent = if self.anonymous {
            None
        } else {
            match self
                .admit_permission_intent(tc, &args, bash_command, expires_at, now)
                .await
            {
                Ok(intent) => Some(intent),
                Err(error) => {
                    tracing::error!(%error, "permission identity reconciliation exhausted one retry");
                    return PermissionOutcome::Deny(PermissionDenial {
                        content: "权限请求暂时无法与当前任务对齐，尚未执行任何操作；系统自动重试/自愈，工作区和改动保留。".into(),
                        reason: PermissionDenialReason::ChannelClosed,
                        duration_ms: 0,
                    });
                }
            }
        };
        loop {
        let intent_id = durable_intent
            .as_ref()
            .map(|intent| intent.intent_id.clone())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let (sender, mut receiver) = tokio::sync::oneshot::channel();
        // M281 R1: a slot whose receiver is already gone belongs to a wait that
        // was torn down (app restart, cancelled run, recovery takeover). It can
        // never deliver a decision, so keeping it is what let an approval die
        // before it expired: the retried call hit its own dead slot and answered
        // `ChannelClosed`. A slot that is still on screen keeps the ownership
        // conflict below — a live wait is never pre-empted.
        let mut adopted_stale_slot = false;
        let registry_collision = {
            use std::collections::hash_map::Entry;
            let mut pending = self.pending_permissions.lock().await;
            match pending.entry(intent_id.clone()) {
                Entry::Vacant(entry) => {
                    entry.insert(sender);
                    false
                }
                Entry::Occupied(mut entry) => {
                    if entry.get().is_closed() {
                        entry.insert(sender);
                        adopted_stale_slot = true;
                        false
                    } else {
                        true
                    }
                }
            }
        };
        if adopted_stale_slot {
            tracing::info!(
                intent_id,
                "adopted an interrupted permission slot instead of voiding the approval"
            );
        }
        if registry_collision {
            tracing::error!(intent_id, "permission intent sender collision");
            let intent_store = PermissionIntentStore::new(self.db.clone());
            let intent_key = durable_intent.as_ref().map(|intent| intent.prompt_key());
            persist_interruption(
                &intent_store,
                intent_key.as_ref(),
                PermissionIntentStatus::ChannelClosed,
            )
            .await;
            return PermissionOutcome::Deny(PermissionDenial {
                content: "Permission request ownership conflicted before display. No action was executed.".into(),
                reason: PermissionDenialReason::ChannelClosed,
                duration_ms: 0,
            });
        }

        let args_for_reemit = args.clone();
        self.events.emit(StreamEvent::PermissionRequest {
            intent_id: intent_id.clone(),
            tool_call_id: tc.id.clone(),
            tool_name: tc.function.name.clone(),
            args: args_for_reemit.clone(),
            expires_at,
        });
        {
            let settings = self.settings.read().await;
            crate::notify::send(
                &settings,
                crate::notify::NotifyEvent::PermissionWaiting,
                format!("工具 {} 正在等待你的批准", tc.function.name),
            );
        }

        let started = std::time::Instant::now();
        // CF-TPP-R4 / CF-TPP-R5: the prompt window closing is not a decision.
        // Keep the request owned, visible and answerable for a much longer
        // window instead of voiding it, and never record it as a user choice.
        let mut response =
            await_permission_response(&mut receiver, self.cancel.as_ref(), PERMISSION_WAIT).await;
        if matches!(response, PermissionResponse::TimedOut) {
            tracing::info!(
                intent_id,
                "permission prompt is still unanswered; keeping it waiting for the user"
            );
            // Keep the durable request answerable: the prompt clock closing is
            // not a decision, so the recorded deadline moves with the window.
            if let Some(key) = durable_intent.as_ref().map(|intent| intent.prompt_key()) {
                let late_expires_at = expires_at + PERMISSION_LATE_WAIT.as_millis() as i64;
                if let Err(error) = PermissionIntentStore::new(self.db.clone())
                    .extend_pending(&key, late_expires_at, chrono::Utc::now().timestamp_millis())
                    .await
                {
                    tracing::warn!(%error, "permission waiting window could not be extended");
                }
            }
            // Re-publish the exact same intent (same id, later expiry) so a
            // user who left the screen, or switched to another session, still
            // sees the request when they come back — CF-TPP-R6.
            self.events.emit(StreamEvent::PermissionRequest {
                intent_id: intent_id.clone(),
                tool_call_id: tc.id.clone(),
                tool_name: tc.function.name.clone(),
                args: args_for_reemit.clone(),
                expires_at: expires_at + PERMISSION_LATE_WAIT.as_millis() as i64,
            });
            let settings = self.settings.read().await;
            crate::notify::send(
                &settings,
                crate::notify::NotifyEvent::PermissionWaiting,
                format!(
                    "工具 {} 仍在等待你的批准；无人应答不会记成你拒绝，回到电脑后批准即可继续。",
                    tc.function.name
                ),
            );
            drop(settings);
            response = await_permission_response(
                &mut receiver,
                self.cancel.as_ref(),
                PERMISSION_LATE_WAIT,
            )
            .await;
        }
        let duration_ms = started.elapsed().as_millis() as u64;
        self.pending_permissions.lock().await.remove(&intent_id);
        let intent_store = PermissionIntentStore::new(self.db.clone());
        let intent_key = durable_intent.as_ref().map(|intent| intent.prompt_key());
        return match response {
            PermissionResponse::Allow => {
                if let Some(key) = intent_key.as_ref() {
                    match intent_store
                        .consume_exact_allow(key, chrono::Utc::now().timestamp_millis())
                        .await
                    {
                        Ok(true) => PermissionOutcome::Allow,
                        denied => {
                            if let Err(error) = denied {
                                let sqlite_code = error.downcast_ref::<sqlx::Error>()
                                    .and_then(|e| e.as_database_error())
                                    .and_then(|e| e.code());
                                tracing::warn!(?sqlite_code, "permission_consume_storage_error");
                            } else {
                                tracing::info!("permission_consume_no_exact_match");
                            }
                            PermissionOutcome::Deny(PermissionDenial {
                                content: "The recorded permission no longer owns this exact Objective revision. No action was executed.".into(),
                                reason: PermissionDenialReason::ChannelClosed,
                                duration_ms,
                            })
                        }
                    }
                } else {
                    PermissionOutcome::Allow
                }
            }
            PermissionResponse::DeniedByUser { note } => {
                PermissionOutcome::Deny(PermissionDenial {
                    content: denial_content_with_note(DENIED_BY_USER_CONTENT, note.as_deref()),
                    reason: PermissionDenialReason::DeniedByUser,
                    duration_ms,
                })
            }
            PermissionResponse::TimedOut => {
                persist_interruption(
                    &intent_store,
                    intent_key.as_ref(),
                    PermissionIntentStatus::TimedOut,
                )
                .await;
                // Only a cancellable run can own an open-ended approval wait.
                // Detached callers must return a bounded, non-authorizing result.
                if intent_key.is_some() && self.cancel.is_some() {
                    let now = chrono::Utc::now().timestamp_millis();
                    expires_at = now + PERMISSION_WAIT.as_millis() as i64;
                    match intent_store.rehydrate_interrupted(&intent_id, &crate::agent::objective::current_process_instance(), expires_at, now).await {
                        Ok(next) if next.status == PermissionIntentStatus::Pending => {
                            tracing::info!(intent_id, successor = %next.intent_id, "live approval deadline elapsed; asking again");
                            durable_intent = Some(next);
                            continue;
                        }
                        result => tracing::warn!(intent_id, ?result, "live approval deadline elapsed; cannot renew exact permission"),
                    }
                }
                PermissionOutcome::Deny(PermissionDenial {
                content: format!("工具 {} 的权限请求已过期，操作未执行。要恢复，请在本会话重新请求该操作。", tc.function.name),
                reason: PermissionDenialReason::TimedOut,
                duration_ms,
            })
            }
            PermissionResponse::ChannelClosed => {
                persist_interruption(
                    &intent_store,
                    intent_key.as_ref(),
                    PermissionIntentStatus::ChannelClosed,
                )
                .await;
                PermissionOutcome::Deny(PermissionDenial {
                content: "Permission request was interrupted because its response channel closed. No user decision was recorded and the requested action was not executed.".to_string(),
                reason: PermissionDenialReason::ChannelClosed,
                duration_ms,
            })
            }
            PermissionResponse::Cancelled => {
                persist_interruption(
                    &intent_store,
                    intent_key.as_ref(),
                    PermissionIntentStatus::Cancelled,
                )
                .await;
                PermissionOutcome::Cancelled
            }
        };
        }
    }

    /// A test runner is not an inline payload only under the same enforced
    /// sandbox as the equivalent script. No fallback or inherited sandbox.
    async fn sandboxed_node_test(
        &self,
        command: &str,
        policy: &crate::config::settings::PermissionPolicy,
        args: &serde_json::Value,
    ) -> Option<std::path::PathBuf> {
        use crate::tools::shell_policy::{classify_command, classify_legacy_command, ShellCommandPolicy};
        let root = self.managed_workspace_root().await?;
        let path = super::trusted_sandbox::explicit_node_test(&root, command)?;
        super::trusted_sandbox::node_runtime(&root)?;
        let direct = format!("node {path}");
        let settings = self.settings.read().await;
        // The ordinary script would have taken the existing sandbox Allow branch.
        // No expansion of script permissions or of the global interpreter proof.
        let enforced = super::trusted_sandbox::is_enforced(&root, Some(&settings));
        #[cfg(test)]
        let enforced = TEST_NODE_GATE.try_with(|v| *v).unwrap_or(enforced);
        if !matches!(settings.sandbox_mode, crate::config::settings::SandboxMode::Off)
            || !settings.trusted_command_sandbox || !enforced
            || !matches!(classify_legacy_command(command), ShellCommandPolicy::Allow { .. })
            || !matches!(classify_command(&direct), ShellCommandPolicy::Allow { .. })
            || crate::command_sandbox::gate_bypass(&direct).is_some()
            || user_policy_denial(policy, "bash", args, Some(&direct)).is_some()
            || codefactory_agent_loop::policy::is_delivery_command(&direct)
        {
            return None;
        }
        Some(root)
    }

    /// The session's own managed workspace root, when one is recorded. `None`
    /// keeps every existing confirmation: an unknown root can never widen the
    /// automatic-allow rule.
    async fn managed_workspace_root(&self) -> Option<std::path::PathBuf> {
        let scope = self.resolve_scope().await.ok()?;
        let (objective_id, worktree_path, state): (String, String, String) = sqlx::query_as(
            "SELECT objective_id,worktree_path,state FROM execution_workspaces WHERE objective_id=? AND session_id=?",
        )
        .bind(&scope.objective_id)
        .bind(&self.session_id)
        .fetch_optional(&self.db)
        .await
        .ok()
        .flatten()?;
        if objective_id != scope.objective_id
            || !matches!(state.as_str(), "active" | "delivering")
        {
            return None;
        }
        let path = std::path::PathBuf::from(worktree_path);
        super::execution_workspace::verify_objective_workspace(
            &self.db,
            &scope.objective_id,
            &path,
        )
        .await
        .ok()?;
        path.is_dir().then_some(path)
    }

    /// Resolve again once after admission loses a revision race. This never
    /// carries an old allow forward: every attempt admits a fresh exact scope.
    async fn admit_permission_intent(
        &self,
        tc: &ToolCall,
        args: &serde_json::Value,
        bash_command: Option<&str>,
        expires_at: i64,
        now: i64,
    ) -> anyhow::Result<super::permission_intent::PermissionIntentSnapshot> {
        let store = PermissionIntentStore::new(self.db.clone());
        let mut failure = None;
        for attempt in 0..2 {
            let result = async {
                let scope = self.resolve_scope().await?;
                store
                    .create_pending(
                        &PermissionIntentRequest {
                            scope,
                            session_id: self.session_id.clone(),
                            provider_tool_call_id: tc.id.clone(),
                            tool_name: tc.function.name.clone(),
                            args: args.clone(),
                            bash_command: bash_command.map(str::to_string),
                            expires_at,
                            created_process_instance:
                                crate::agent::objective::current_process_instance(),
                        },
                        now,
                    )
                    .await
            }
            .await;
            match result {
                Ok(intent) => return Ok(intent),
                Err(error) => {
                    tracing::warn!(attempt, %error, "permission admission will reconcile live scope");
                    failure = Some(error);
                }
            }
        }
        Err(failure.expect("two unsuccessful admission attempts"))
    }

    async fn resolve_scope(&self) -> anyhow::Result<PermissionScope> {
        use sqlx::Row;
        let resource = if let Some(task_id) = self.task_id.as_deref() {
            ("task_run", task_id)
        } else if let Some(root_turn_id) = self.root_turn_id.as_deref() {
            ("chat_root_turn", root_turn_id)
        } else {
            anyhow::bail!("permission request has no task or chat root identity");
        };
        let row = sqlx::query(
            "SELECT objective.id AS objective_id, objective.revision,
                    binding.id AS binding_id, binding.resource_generation
             FROM objective_bindings binding
             JOIN objectives objective ON objective.id=binding.objective_id
             WHERE binding.resource_kind=? AND binding.resource_id=?
               AND objective.status NOT IN ('completed','cancelled','failed','legacy_orphan')
             ORDER BY binding.resource_generation DESC LIMIT 2",
        )
        .bind(resource.0)
        .bind(resource.1)
        .fetch_all(&self.db)
        .await?;
        if row.is_empty() && resource.0 == "chat_root_turn" {
            // A synthetic wake message need not be the persisted root turn.
            // Recover only one active Objective in this session, never a task
            // or a different session, and read its live revision from SQLite.
            let candidates = sqlx::query(
                "SELECT DISTINCT objective.id AS objective_id, objective.revision
                 FROM objectives objective JOIN chat_turn_state turn
                   ON turn.objective_id=objective.id AND turn.session_id=objective.session_id
                 WHERE objective.session_id=? AND objective.status='active'",
            )
            .bind(&self.session_id)
            .fetch_all(&self.db)
            .await?;
            if candidates.len() == 1 {
                let objective_id: String = candidates[0].try_get("objective_id")?;
                let bindings = sqlx::query(
                    "SELECT binding.id AS binding_id,binding.resource_generation
                     FROM objective_bindings binding JOIN chat_turn_state turn
                       ON turn.root_turn_id=binding.resource_id
                     WHERE binding.objective_id=? AND turn.objective_id=?
                       AND turn.session_id=? AND binding.resource_kind='chat_root_turn'
                     ORDER BY binding.resource_generation DESC,turn.updated_at DESC LIMIT 1",
                )
                .bind(&objective_id)
                .bind(&objective_id)
                .bind(&self.session_id)
                .fetch_optional(&self.db)
                .await?;
                if let Some(binding) = bindings {
                    return Ok(PermissionScope {
                        objective_id,
                        objective_revision: candidates[0].try_get("revision")?,
                        binding_id: binding.try_get("binding_id")?,
                        resource_generation: binding.try_get("resource_generation")?,
                    });
                }
            }
        }
        if row.len() != 1 {
            anyhow::bail!("permission request requires one authoritative Objective binding");
        }
        let row = &row[0];
        Ok(PermissionScope {
            objective_id: row.try_get("objective_id")?,
            objective_revision: row.try_get("revision")?,
            binding_id: row.try_get("binding_id")?,
            resource_generation: row.try_get("resource_generation")?,
        })
    }
}

fn permission_recovery_rejected() -> PermissionOutcome {
    PermissionOutcome::Deny(PermissionDenial {
        content: "The resumed action did not match the exact durable permission receipt. No action was executed and no replacement authorization was created.".into(),
        reason: PermissionDenialReason::ChannelClosed,
        duration_ms: 0,
    })
}

/// M265 + M269/R1: the text the model sees when the user denies.
///
/// M265's no-bypass sentence stays first and byte-for-byte unchanged — a denial is
/// still a refusal, never a hint that another tool may do the same thing. M269 adds
/// the missing scope: the incident (session 833ac8cb) showed a model reading one
/// refusal as "the whole task was cancelled" and writing a blocker summary. So the
/// text now also says the task continues, that a different approach is welcome, and
/// that a user note is guidance to follow. M276: session afc40ac6 proved the M269
/// wording still left a door open — the model read `If the denial really blocks the
/// whole task, stop and ask` as permission to write `## 阻塞总结` and end the turn.
/// The denial now forbids that outcome outright and asks for one concrete question
/// when a decision really is the user's alone.
pub(super) const DENIED_BY_USER_CONTENT: &str = "Tool call denied by the user. The requested action was not executed; do not bypass this decision with another tool.\n\nThe denial covers this one operation only: the task is not cancelled; change approach and continue. Keep working in this same turn — do not answer with a blocker summary, and do not report the task as ended or blocked. A different, safe route to the same goal is the expected next step; the same denied operation must not be repeated. Only when every remaining step genuinely needs a decision that is yours alone, ask one concrete question instead of declaring a blocker.\n\nWhen one is present, a `User note` section carries the reason the user gave: follow it, and treat it as guidance about this refusal, never as an authorization to do the same thing another way.";

/// M265 + M269/R1: attach the user's own explanation to the denial the model reads.
///
/// The note is labelled as the user's words so the model treats it as guidance
/// about *this* refusal — not as a new instruction, and never as an
/// authorization to do the same thing another way.
fn denial_content_with_note(base: &str, note: Option<&str>) -> String {
    match note.map(str::trim).filter(|note| !note.is_empty()) {
        None => base.to_string(),
        Some(note) => format!(
            "{base}\n\nUser note (why the user denied this; it is guidance, not an authorization): {note}"
        ),
    }
}

async fn persist_interruption(
    store: &PermissionIntentStore,
    key: Option<&PermissionPromptKey>,
    status: PermissionIntentStatus,
) {
    let Some(key) = key else { return };
    if let Err(error) = store
        .record_interruption(key, status, chrono::Utc::now().timestamp_millis())
        .await
    {
        tracing::warn!(intent_id = %key.intent_id, %error, "permission interruption CAS lost to another terminal");
    }
}

#[cfg(test)]
mod tests {
    use crate::util::no_window::NoWindow;
    use std::collections::HashMap;

    /// M266/R1: the rule id and the wording both have to say which cause fired.
    ///
    /// A refusal we caused by not being able to unfold a command must stop
    /// claiming a Git write was found, because a distinct rule id printed next
    /// to Git wording still misleads. The git rule must stay untouched for a
    /// real git write. Lives here (not in `trusted_git`) because `trusted_git`
    /// is included verbatim by the integration tests, which cannot reach
    /// `crate::agent`.
    #[test]
    fn m266_unproved_reasons_stay_distinct() {
        use crate::agent::trusted_git;

        let (git_rule, git_reason) = super::unproved_git_reason(trusted_git::GitEntry::GitWrite);
        let (shell_rule, shell_reason) =
            super::unproved_git_reason(trusted_git::GitEntry::Unprovable);
        assert_eq!(
            git_rule, "trusted.git.unproved",
            "M266/R1: a real git write keeps the git rule"
        );
        assert_eq!(
            shell_rule, "trusted.shell.unproved",
            "M266/R1: an unfolded command must not claim a git write"
        );
        assert!(
            git_reason.contains("Git"),
            "M266/R1: the git wording must name Git: {git_reason}"
        );
        assert!(
            !shell_reason.contains("Git"),
            "M266/R1: the unfold wording must not name Git: {shell_reason}"
        );
        // The classification that feeds those rules never lets a loop borrow the
        // git rule: no executable git write is found there, so the wording above
        // is the only thing the user can read.
        assert_ne!(
            trusted_git::git_entry("for i in 1 2; do echo $i; done"),
            trusted_git::GitEntry::GitWrite,
            "M266/R1: an unfolded loop is not a git write"
        );
    }

    use sqlx::sqlite::SqlitePoolOptions;
    use tokio::sync::oneshot;

    use super::*;
    use crate::agent::events::CollectingEventSink;
    use crate::agent::{decide_permission, PermissionDecision};
    use crate::openrouter::types::FunctionCall;

    fn browser_call(id: &str, action: &str) -> (ToolCall, serde_json::Value) {
        let args = serde_json::json!({"action": action});
        (
            ToolCall {
                id: id.to_string(),
                r#type: "function".to_string(),
                function: FunctionCall {
                    name: "browser_session".to_string(),
                    arguments: args.to_string(),
                },
            },
            args,
        )
    }

    #[tokio::test]
    async fn m179_rebinds_latest_active_session_revision_before_permission() {
        let mut gateway = durable_test_gateway().await;
        sqlx::raw_sql("ALTER TABLE objectives ADD COLUMN session_id TEXT; UPDATE objectives SET session_id='permission-test',revision=8; CREATE TABLE chat_turn_state(root_turn_id TEXT,session_id TEXT,objective_id TEXT,updated_at INTEGER); INSERT INTO chat_turn_state VALUES ('root-permission-test','permission-test','5eea633e-59f9-42bc-91f8-0a19a5c49711',1);")
            .execute(&gateway.db).await.unwrap();
        Arc::get_mut(&mut gateway).unwrap().root_turn_id = Some("synthetic-wake-message".into());
        let scope = gateway
            .resolve_scope()
            .await
            .expect("same-session active Objective must rebind");
        assert_eq!(scope.objective_revision, 8);
        assert_eq!(scope.binding_id, "42cfb353-5f4e-4809-8338-9b49b9806894");
        let (call, args) = browser_call("m179-call", "click");
        let other = gateway.clone();
        let task = tokio::spawn(async move { other.authorize(&call, &args, None).await });
        let intent = wait_for_durable_intent(&gateway).await;
        assert_eq!(intent.scope.objective_revision, 8);
        PermissionIntentStore::new(gateway.db.clone())
            .record_user_response(
                &intent.prompt_key(),
                PermissionPromptResponse::Allow,
                chrono::Utc::now().timestamp_millis(),
            )
            .await
            .unwrap();
        take_pending_sender(&gateway).await.send(allow()).unwrap();
        assert_eq!(task.await.unwrap(), PermissionOutcome::Allow);
    }

    #[tokio::test]
    async fn m302b_every_allow_family_respects_user_deny_before_routing() {
        let cases = [
            ("sandbox", "git stash push -- a.txt"),
            ("text-proof", "git reset --soft HEAD~1"),
            ("own-remote", "gh pr edit 1110 --body-file .codefactory-cache/body.md"),
            (
                "heredoc",
                "git commit --allow-empty -F - <<'MSG'\nsynthetic\nMSG",
            ),
            ("receipt-replay", "printf receipt-replay"),
            ("final-policy", "printf ordinary-allow"),
        ];
        for (family, command) in cases {
            let gateway = test_gateway("trusted").await;
            gateway.settings.write().await.permissions.deny = if family == "sandbox" {
                vec!["bash(git stash*)".to_string()]
            } else {
                vec![format!("bash({command})")]
            };
            let args = serde_json::json!({"command": command});
            let call = ToolCall {
                id: format!("m302b-{family}"),
                r#type: "function".into(),
                function: FunctionCall {
                    name: "bash".into(),
                    arguments: args.to_string(),
                },
            };
            match gateway.authorize(&call, &args, Some(command)).await {
                PermissionOutcome::Deny(denial) => {
                    assert_eq!(denial.reason, PermissionDenialReason::PolicyDenied, "{family}");
                    assert!(
                        denial.content.contains("用户配置的禁止规则"),
                        "{family}: {}",
                        denial.content
                    );
                }
                other => panic!("M302b/R1 {family} bypassed the user deny rule: {other:?}"),
            }
            assert!(gateway.pending_permissions.lock().await.is_empty(), "{family}");
        }
    }

    #[tokio::test]
    async fn m139_readonly_compositions_skip_approval() {
        let command = "git status --short; git log -1 --oneline; gh pr view --json number,state,title; ps -eo pid,etime,args | grep '[s]leep 60'";
        for mode in ["trusted", "standard"] {
            let gateway = test_gateway(mode).await;
            let args = serde_json::json!({"command": command});
            let call = ToolCall {
                id: "m139-read".into(),
                r#type: "function".into(),
                function: FunctionCall {
                    name: "bash".into(),
                    arguments: args.to_string(),
                },
            };
            assert!(
                matches!(
                    gateway.authorize(&call, &args, Some(command)).await,
                    PermissionOutcome::Allow
                ),
                "{mode}: readonly command must not prompt"
            );
            assert!(gateway.pending_permissions.lock().await.is_empty());
        }
    }

    #[tokio::test]
    async fn m139_standard_write_waits_then_approval_continues() {
        let gateway = durable_test_gateway().await;
        let control = crate::ChatRunControl::pending();
        crate::register_session_executor(&gateway.session_id, &control);
        let command = "rm -rf generated";
        let args = serde_json::json!({"command": command});
        let call = ToolCall {
            id: "m139-write".into(),
            r#type: "function".into(),
            function: FunctionCall {
                name: "bash".into(),
                arguments: args.to_string(),
            },
        };
        let task_gateway = gateway.clone();
        let authorization =
            tokio::spawn(async move { task_gateway.authorize(&call, &args, Some(command)).await });
        let intent = wait_for_durable_intent(&gateway).await;
        let state = super::super::thin_derive::refresh(&gateway.db, &gateway.session_id)
            .await
            .unwrap();
        assert_eq!(
            state.state,
            super::super::thin_state::SessionState::WaitingUser
        );
        assert_eq!(
            state.question.as_deref(),
            Some("需要你批准执行：rm -rf generated")
        );
        assert!(!authorization.is_finished());
        PermissionIntentStore::new(gateway.db.clone())
            .record_user_response(
                &intent.prompt_key(),
                PermissionPromptResponse::Allow,
                chrono::Utc::now().timestamp_millis(),
            )
            .await
            .unwrap();
        take_pending_sender(&gateway).await.send(allow()).unwrap();
        assert_eq!(authorization.await.unwrap(), PermissionOutcome::Allow);
        let state = super::super::thin_derive::refresh(&gateway.db, &gateway.session_id)
            .await
            .unwrap();
        assert_eq!(state.state, super::super::thin_state::SessionState::Running);
        assert!(state.question.is_none());
        crate::unregister_session_executor(&gateway.session_id, &control);
    }

    async fn test_gateway(mode: &str) -> Arc<DesktopPermissionGateway> {
        let db = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE sessions (id TEXT PRIMARY KEY, permission_mode TEXT NOT NULL, kind TEXT NOT NULL DEFAULT 'project')")
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO sessions (id, permission_mode) VALUES ('permission-test', ?)")
            .bind(mode)
            .execute(&db)
            .await
            .unwrap();

        Arc::new(DesktopPermissionGateway {
            settings: Arc::new(tokio::sync::RwLock::new(Settings::default())),
            db,
            session_id: "permission-test".to_string(),
            root_turn_id: None,
            task_id: None,
            mutation_permit: None,
            anonymous: true,
            events: Arc::new(CollectingEventSink::new()),
            pending_permissions: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            cancel: None,
            browser_read_granted: false,
            browser_act_granted: AtomicBool::new(false),
        })
    }

    async fn durable_test_gateway() -> Arc<DesktopPermissionGateway> {
        let db = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("PRAGMA foreign_keys=ON")
            .execute(&db)
            .await
            .unwrap();
        sqlx::raw_sql(
            "CREATE TABLE sessions (
               id TEXT PRIMARY KEY, permission_mode TEXT NOT NULL, kind TEXT NOT NULL DEFAULT 'project'
             );
             CREATE TABLE objectives (
               id TEXT PRIMARY KEY, revision INTEGER NOT NULL, status TEXT NOT NULL
             );
             CREATE TABLE objective_bindings (
               id TEXT PRIMARY KEY, objective_id TEXT NOT NULL,
               resource_kind TEXT NOT NULL, resource_id TEXT NOT NULL,
               resource_generation INTEGER NOT NULL,
               FOREIGN KEY(objective_id) REFERENCES objectives(id) ON DELETE CASCADE
             );
             INSERT INTO sessions (id, permission_mode) VALUES ('permission-test', 'standard');
             INSERT INTO objectives VALUES (
               '5eea633e-59f9-42bc-91f8-0a19a5c49711', 7, 'active'
             );
             INSERT INTO objective_bindings VALUES (
               '42cfb353-5f4e-4809-8338-9b49b9806894',
               '5eea633e-59f9-42bc-91f8-0a19a5c49711',
               'chat_root_turn', 'root-permission-test', 3
             );",
        )
        .execute(&db)
        .await
        .unwrap();
        sqlx::raw_sql(include_str!("../../migrations/0010_permission_intents.sql"))
            .execute(&db)
            .await
            .unwrap();

        Arc::new(DesktopPermissionGateway {
            settings: Arc::new(tokio::sync::RwLock::new(Settings::default())),
            db,
            session_id: "permission-test".to_string(),
            root_turn_id: Some("root-permission-test".into()),
            task_id: None,
            mutation_permit: None,
            anonymous: false,
            events: Arc::new(CollectingEventSink::new()),
            pending_permissions: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            cancel: None,
            browser_read_granted: false,
            browser_act_granted: AtomicBool::new(false),
        })
    }

    fn m159_git(root: &std::path::Path, args: &[&str]) -> String {
        use crate::util::no_window::NoWindow;
        let output = std::process::Command::new("git")
            .no_window()
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().into()
    }

    #[tokio::test]
    async fn sec1043_gateway_requests_approval_before_trusted_allow() {
        let (gateway, _temp, _root) = m159_registered_gateway().await;
        let command = "python3 -c 'print(len(\"sample\"))'";
        let args = serde_json::json!({"command": command});
        let call = ToolCall {
            id: "sec1043-inline".into(),
            r#type: "function".into(),
            function: FunctionCall { name: "bash".into(), arguments: args.to_string() },
        };
        let outcome = {
            let authorization = gateway.authorize(&call, &args, Some(command));
            tokio::pin!(authorization);
            tokio::select! {
                result = &mut authorization => panic!("approval must be requested before deciding: {result:?}"),
                intent = wait_for_durable_intent(&gateway) => {
                    PermissionIntentStore::new(gateway.db.clone())
                        .record_user_response(&intent.prompt_key(), PermissionPromptResponse::Deny, chrono::Utc::now().timestamp_millis())
                        .await.unwrap();
                    take_pending_sender(&gateway).await.send(deny()).unwrap();
                    authorization.await
                }
            }
        };
        assert!(matches!(outcome, PermissionOutcome::Deny(d) if d.reason == PermissionDenialReason::DeniedByUser));
        gateway.settings.write().await.permissions.deny = vec!["bash".into()];
        let outcome = gateway.authorize(&call, &args, Some(command)).await;
        assert!(matches!(outcome, PermissionOutcome::Deny(d) if d.reason == PermissionDenialReason::PolicyDenied));
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn m302_gateway_records_sandbox_basis_and_keeps_r3_fences() {
        let gateway = m302_registered_gateway().await;
        if super::super::trusted_sandbox::sandbox_application_refused() {
            assert!(!super::super::trusted_sandbox::is_enforced(
                &gateway.managed_workspace_root().await.unwrap(),
                None,
            ));
            return;
        }
        let local_commands = [
            "git add tracked.txt && git commit -m synthetic",
            "git add tracked.txt",
            "git commit -m synthetic",
            "git add -A && git commit -m synthetic",
            "git merge --ff-only origin/main && git add tracked.txt",
            "git commit -F .codefactory-cache/message",
            "git fetch origin main && git add tracked.txt",
            "git status && git commit -m synthetic",
            "git diff && git add tracked.txt",
            "git status && git commit -F .codefactory-cache/message",
            "cat \"$HOME/fixture.patch\" | git apply; git status",
            "cat .codefactory-cache/fixture.patch | git apply; git diff && git status",
            "git apply \"$HOME/fixture.patch\"; git status",
            "git apply \"$HOME/fixture.patch\" && git status",
            "cat \"$HOME/Library/Application Support/com.codefactory.app/background-tasks/own.log\"; git merge --ff-only origin/main",
            "git worktree add .codefactory-cache/fixture-worktree -b fixture",
            "git switch fixture && git merge --ff-only origin/main",
            "cat \"$HOME/Library/Application Support/com.codefactory.app/background-tasks/own.log\"; grep result .codefactory-cache/result | head",
            ".codefactory-cache/test-binary && git status",
            "git worktree add .codefactory-cache/fixture-worktree -b fixture; git status",
            "git fetch --prune origin main && git merge-base --is-ancestor origin/main HEAD && git add -A && git -c core.hooksPath=.githooks commit -m synthetic",
            "git stash push -- tracked.txt && git merge --ff-only origin/main && git stash pop",
            "set -e\nfor f in tracked.txt; do git add \"$f\"; done\ngit commit -F - <<'MSG'\nsynthetic\nMSG",
        ];
        gateway.settings.write().await.permissions.deny =
            vec!["bash(git stash*)".to_string()];
        for command in local_commands {
            let args = serde_json::json!({"command": command});
            let call = ToolCall {
                id: "m302-local".into(),
                r#type: "function".into(),
                function: FunctionCall { name: "bash".into(), arguments: args.to_string() },
            };
            let outcome = gateway.authorize(&call, &args, Some(command)).await;
            if command.starts_with("git stash") {
                match outcome {
                    PermissionOutcome::Deny(denial) => {
                        assert_eq!(denial.reason, PermissionDenialReason::PolicyDenied);
                        assert!(
                            denial.content.contains("用户配置的禁止规则"),
                            "R2 requires a readable user-policy reason: {}",
                            denial.content
                        );
                    }
                    other => panic!("M302b/R1: sandbox must not bypass bash(git stash*): {other:?}"),
                }
            } else {
                assert_eq!(outcome, PermissionOutcome::Allow, "{command}");
            }
        }
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT content FROM gate_events WHERE kind='permission_gate_basis' ORDER BY created_at",
        )
        .fetch_all(&gateway.db)
        .await
        .unwrap();
        assert_eq!(rows.len(), local_commands.len());
        for (content, command) in rows.into_iter().zip(local_commands) {
            let event: serde_json::Value = serde_json::from_str(&content).unwrap();
            if command.starts_with("git stash") {
                assert_eq!(event["basis"], "denylist");
                assert_eq!(event["decision"], "deny");
            } else {
                assert_eq!(event["basis"], "sandbox");
                assert_eq!(event["decision"], "allow");
            }
            assert_eq!(event["command_sha256"].as_str().unwrap().len(), 64);
        }

        for command in [
            "gh pr merge 7 --squash",
            "gh issue edit 7 --remove-label 'merge-queue: hold'",
            "git config --global user.name synthetic",
        ] {
            let args = serde_json::json!({"command": command});
            assert!(!matches!(
                super::super::decide_permission_for_call(
                    &super::super::permission_policy_for_mode("trusted"),
                    "bash",
                    &args,
                    Some(command),
                    false,
                    gateway.managed_workspace_root().await.as_deref(),
                ),
                super::super::PermissionDecision::Allow
            ), "R3 fence must not become an ordinary allow: {command}");
        }
    }

    #[tokio::test]
    async fn m324_sandbox_fallback_notice_is_visible_and_persisted_once() {
        let gateway = durable_test_gateway().await;
        sqlx::raw_sql("CREATE TABLE gate_events(id TEXT PRIMARY KEY,session_id TEXT,kind TEXT,content TEXT,message_id TEXT,created_at INTEGER); CREATE TABLE messages(id TEXT PRIMARY KEY,session_id TEXT,role TEXT,content TEXT,completion_state TEXT,created_at INTEGER);")
            .execute(&gateway.db).await.unwrap();
        let reason = "沙箱不可用，所以每步要你批准：synthetic failure";
        gateway.record_sandbox_fallback_once(reason).await;
        gateway.record_sandbox_fallback_once(reason).await;
        let notices: Vec<(String,String,String)> = sqlx::query_as("SELECT role,content,completion_state FROM messages")
            .fetch_all(&gateway.db).await.unwrap();
        assert_eq!(notices, vec![("system".into(),reason.into(),"turn_notice".into())]);
        let markers: i64 = sqlx::query_scalar("SELECT count(*) FROM gate_events WHERE kind='notice_marker'")
            .fetch_one(&gateway.db).await.unwrap();
        assert_eq!(markers,1);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn m324_other_objective_latest_record_cannot_hide_current_workspace() {
        let gateway = m302_registered_gateway().await;
        let expected = gateway.managed_workspace_root().await.expect("current workspace");
        sqlx::query("INSERT INTO objectives VALUES ('other-objective',1,'completed')")
            .execute(&gateway.db).await.unwrap();
        sqlx::query("INSERT INTO execution_workspaces(id,objective_id,session_id,repo_identity,repo_root,git_common_dir,worktree_path,branch_name,base_ref,base_sha,state,created_at,updated_at) VALUES ('m324-other','other-objective','permission-test','other','/synthetic','/synthetic/.git','/synthetic/closed','other','HEAD','other','closed',2,9999999999999)")
            .execute(&gateway.db).await.unwrap();
        assert_eq!(gateway.managed_workspace_root().await, Some(expected));
    }

    #[cfg(target_os = "macos")]
    async fn m302_registered_gateway() -> Arc<DesktopPermissionGateway> {
        let gateway = durable_test_gateway().await;
        sqlx::query("UPDATE sessions SET permission_mode='trusted'")
            .execute(&gateway.db).await.unwrap();
        sqlx::raw_sql(
            "CREATE TABLE gate_events (id TEXT PRIMARY KEY,session_id TEXT,kind TEXT,content TEXT,message_id TEXT,created_at INTEGER);",
        ).execute(&gateway.db).await.unwrap();
        let root = tempfile::tempdir().unwrap().keep();
        m159_git(&root, &["init", "-q"]);
        m159_git(&root, &["config", "user.name", "Synthetic"]);
        m159_git(&root, &["config", "user.email", "synthetic@example.invalid"]);
        m159_git(&root, &["commit", "--allow-empty", "-qm", "synthetic"]);
        super::super::execution_workspace::ensure_schema(&gateway.db).await.unwrap();
        let repo = super::super::delivery::resolve_repo(&root, None).unwrap();
        let identity = super::super::delivery::capture_delivery_identity(&repo).unwrap();
        let common = m159_git(&root, &["rev-parse", "--path-format=absolute", "--git-common-dir"]);
        let branch = m159_git(&root, &["branch", "--show-current"]);
        let head = m159_git(&root, &["rev-parse", "HEAD"]);
        sqlx::query("INSERT INTO execution_workspaces(id,objective_id,session_id,repo_identity,repo_root,git_common_dir,worktree_path,worktree_identity,branch_name,base_ref,base_sha,head_sha,state,created_at,updated_at) VALUES ('m302-workspace','5eea633e-59f9-42bc-91f8-0a19a5c49711','permission-test',?,?,?,?,?,?,'HEAD',?,?,'active',1,1)")
            .bind(identity.repo_identity).bind(root.to_string_lossy().as_ref()).bind(common)
            .bind(root.to_string_lossy().as_ref()).bind(identity.worktree_identity).bind(branch)
            .bind(&head).bind(&head).execute(&gateway.db).await.unwrap();
        gateway
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn m248_real_sandbox_sync_keeps_config_protected() {
        if super::super::trusted_sandbox::sandbox_application_refused() {
            eprintln!("skip: nested Seatbelt unavailable; CI host executes this integration");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("workspace");
        std::fs::create_dir(&root).unwrap();
        for args in [
            vec!["init", "-q", "-b", "main"],
            vec!["config", "user.name", "Synthetic"],
            vec!["config", "user.email", "synthetic@example.invalid"],
            vec!["commit", "--allow-empty", "-qm", "base"],
        ] {
            m159_git(&root, &args);
        }
        let remote = temp.path().join("remote.git");
        m159_git(
            temp.path(),
            &["init", "--bare", "-q", remote.to_str().unwrap()],
        );
        m159_git(
            &root,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        m159_git(&root, &["push", "-q", "origin", "main"]);
        std::fs::write(root.join("tracked.txt"), "synthetic git push token\n").unwrap();
        let command = "git branch --show-current; git fetch --prune origin main && git merge origin/main && git config core.hooksPath .githooks; grep -n 'git push token' tracked.txt; cat tracked.txt";
        assert!(super::super::trusted_sandbox::is_enforced(&root, None));
        assert!(super::super::trusted_sandbox::covers_local_command(
            true,
            codefactory_agent_loop::policy::is_delivery_command(command),
        ));
        assert!(!super::super::trusted_sandbox::covers_local_command(
            false,
            false,
        ));
        let (program, args, sandbox) = super::super::trusted_sandbox::wrap_command(
            &root,
            None,
            "/bin/sh",
            &["-c".into(), command.into()],
        );
        assert!(sandbox.is_some());
        let output = std::process::Command::new(program)
            .no_window()
            .args(args)
            .current_dir(&root)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            stdout.contains("Already up to date.") && stdout.contains("synthetic git push token"),
            "{stdout}"
        );
        assert_eq!(
            m159_git(&root, &["rev-parse", "origin/main"]),
            m159_git(&root, &["rev-parse", "HEAD"])
        );
        // R5: approval exemption must not unlock the protected Git config.
        assert!(String::from_utf8_lossy(&output.stderr).contains("Operation not permitted"));
        // M248b R3: execute, not just classify, an outside read and rejected
        // write through the exact same launch wrapper used by bash.
        let outside = temp.path().join("outside.txt");
        std::fs::write(&outside, "synthetic outside readable").unwrap();
        let script = format!(
            "python3 - <<'PY'\np={:?}\nprint(open(p).read())\nopen(p,'w').write('forbidden')\nPY",
            outside.to_string_lossy()
        );
        assert!(super::super::trusted_git::sandboxed_heredoc_proof(&root, &script).is_ok());
        // A narrow instance avoids the runtime's intentional temp/cache write
        // exceptions; exercise the same kernel wrapper with only workspace writes.
        let sandbox = crate::command_sandbox::CommandSandbox::new(
            &root,
            vec![crate::command_sandbox::WritablePath::tree(&root)],
            vec![],
            crate::command_sandbox::NetworkPolicy::Enabled,
        )
        .unwrap();
        let launch = sandbox.wrap("/bin/sh", &["-c".into(), script]);
        let output = std::process::Command::new(launch.program)
            .no_window()
            .args(launch.args)
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("synthetic outside readable"));
        assert_eq!(
            std::fs::read_to_string(&outside).unwrap(),
            "synthetic outside readable"
        );
    }

    #[tokio::test]
    async fn m248_registered_sync_discovery_has_no_permission_intent() {
        let gateway = durable_test_gateway().await;
        sqlx::query("UPDATE sessions SET permission_mode='trusted'")
            .execute(&gateway.db)
            .await
            .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("workspace");
        std::fs::create_dir(&root).unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.name", "Synthetic"],
            vec!["config", "user.email", "synthetic@example.invalid"],
            vec!["commit", "--allow-empty", "-qm", "synthetic"],
            vec!["update-ref", "refs/remotes/origin/main", "HEAD"],
        ] {
            m159_git(&root, &args);
        }
        let remote = temp.path().join("remote.git");
        m159_git(
            temp.path(),
            &["init", "--bare", "-q", remote.to_str().unwrap()],
        );
        m159_git(
            &root,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        super::super::execution_workspace::ensure_schema(&gateway.db)
            .await
            .unwrap();
        let repo = super::super::delivery::resolve_repo(&root, None).unwrap();
        let identity = super::super::delivery::capture_delivery_identity(&repo).unwrap();
        let common = m159_git(
            &root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        );
        let branch = m159_git(&root, &["branch", "--show-current"]);
        let head = m159_git(&root, &["rev-parse", "HEAD"]);
        sqlx::query("INSERT INTO execution_workspaces(id,objective_id,session_id,repo_identity,repo_root,git_common_dir,worktree_path,worktree_identity,branch_name,base_ref,base_sha,head_sha,state,created_at,updated_at) VALUES ('m248-workspace','5eea633e-59f9-42bc-91f8-0a19a5c49711','permission-test',?,?,?,?,?,?,'HEAD',?,?,'active',1,1)")
            .bind(identity.repo_identity).bind(root.to_string_lossy().as_ref()).bind(common).bind(root.to_string_lossy().as_ref()).bind(identity.worktree_identity).bind(branch).bind(&head).bind(&head).execute(&gateway.db).await.unwrap();
        let mut commands: Vec<String> = [
            "git fetch --prune origin main && git merge origin/main && git config core.hooksPath .githooks; gh auth status; sed ...; rg ...; cat ...",
            "git fetch --prune origin main && git merge-base --is-ancestor origin/main HEAD && git config core.hooksPath .githooks; cat ...; rg ...; ls '<应用数据目录>'; ...",
            "git add docs/specs/... && git commit -m 'docs: ...'; sed ...; grep -n 'fn git' ...; grep -n 'pub.*register\\|fn.*execut\\|static.*' ...; command -v cargo; df -h .; git status --short",
        ].into_iter().map(String::from).collect();
        // Exact registration still provides a fallback on unsupported platforms;
        // only a live sandbox may waive an unproved external file boundary.
        let enforced = super::super::trusted_sandbox::is_enforced(&root, None);
        if enforced {
            commands
                .push("python3 - <<'PY'\nprint(open('/synthetic/outside.txt').read())\nPY".into());
        }
        for command in commands {
            if !enforced
                && !super::super::trusted_git::registered_rewrite(&[root.clone()], &root, &command)
            {
                continue;
            }
            let args = serde_json::json!({"command":command});
            let call = ToolCall {
                id: "m248-sync".into(),
                r#type: "function".into(),
                function: FunctionCall {
                    name: "bash".into(),
                    arguments: args.to_string(),
                },
            };
            assert_eq!(
                gateway.authorize(&call, &args, Some(&command)).await,
                PermissionOutcome::Allow,
                "{command}"
            );
        }
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM permission_intents")
                .fetch_one(&gateway.db)
                .await
                .unwrap(),
            0
        );
    }

    async fn m159_registered_gateway() -> (Arc<DesktopPermissionGateway>, tempfile::TempDir, std::path::PathBuf) {
        m159_registered_gateway_in(tempfile::tempdir().unwrap()).await
    }

    async fn m159_registered_gateway_in(temp: tempfile::TempDir) -> (Arc<DesktopPermissionGateway>, tempfile::TempDir, std::path::PathBuf) {
        let gateway = durable_test_gateway().await;
        sqlx::query("UPDATE sessions SET permission_mode='trusted'")
            .execute(&gateway.db)
            .await
            .unwrap();
        sqlx::query(
            "ALTER TABLE sessions ADD COLUMN delivery_authorized INTEGER NOT NULL DEFAULT 1",
        )
        .execute(&gateway.db)
        .await
        .unwrap();
        let root = temp.path().join("workspace");
        std::fs::create_dir(&root).unwrap();
        m159_git(&root, &["init", "-q"]);
        m159_git(&root, &["config", "user.name", "Synthetic"]);
        m159_git(
            &root,
            &["config", "user.email", "synthetic@example.invalid"],
        );
        // Synthetic byte assertions must not inherit runner-global CRLF conversion.
        m159_git(&root, &["config", "core.autocrlf", "false"]);
        std::fs::write(root.join("tracked.txt"), "base").unwrap();
        m159_git(&root, &["add", "."]);
        m159_git(&root, &["commit", "-qm", "synthetic"]);
        let remote = temp.path().join("remote.git");
        m159_git(
            temp.path(),
            &["init", "--bare", "-q", remote.to_str().unwrap()],
        );
        m159_git(
            &root,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        super::super::execution_workspace::ensure_schema(&gateway.db)
            .await
            .unwrap();
        // Register exact synthetic Git identity without invoking network allocation.
        let common = m159_git(
            &root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        );
        let gitdir = m159_git(&root, &["rev-parse", "--absolute-git-dir"]);
        let branch = m159_git(&root, &["branch", "--show-current"]);
        let head = m159_git(&root, &["rev-parse", "HEAD"]);
        // The identity implementation is exercised through the public verifier;
        // obtain its ordinary digest inputs exactly as workspace allocation does.
        let repo = super::super::delivery::resolve_repo(&root, None).unwrap();
        let identity = super::super::delivery::capture_delivery_identity(&repo).unwrap();
        let (repo_identity, worktree_identity) =
            (identity.repo_identity, identity.worktree_identity);
        sqlx::query("INSERT INTO execution_workspaces(id,objective_id,session_id,repo_identity,repo_root,git_common_dir,worktree_path,worktree_identity,branch_name,base_ref,base_sha,head_sha,state,created_at,updated_at) VALUES ('synthetic-workspace','5eea633e-59f9-42bc-91f8-0a19a5c49711','permission-test',?,?,?,?,?,?, 'HEAD',?,?,'active',1,1)")
            .bind(repo_identity).bind(root.to_string_lossy().as_ref()).bind(common).bind(root.to_string_lossy().as_ref()).bind(worktree_identity).bind(branch).bind(&head).bind(&head).execute(&gateway.db).await.unwrap();
        assert!(!gitdir.is_empty());
        (gateway, temp, root)
    }

    #[tokio::test]
    async fn m320_trusted_dispatch() {
        use codefactory_agent_loop::tool::{ToolBackend, ToolCtx, ToolExecutionStatus};
        let (gateway, _temp, root) = m159_registered_gateway().await;
        sqlx::query("ALTER TABLE sessions ADD COLUMN delivery_mode TEXT NOT NULL DEFAULT 'thin'")
            .execute(&gateway.db).await.unwrap();
        let backend = super::super::tool_backend::DesktopToolBackend {
            db: gateway.db.clone(),
            mcp_manager: Arc::new(crate::mcp::McpManager::new()),
            settings: gateway.settings.clone(),
            mcp_tool_names: Default::default(),
        };
        let ctx = ToolCtx {
            working_directory: root.clone(),
            session_id: Some(gateway.session_id.clone()),
            ..Default::default()
        };
        let call = |id: String, command: &str| {
            let args = serde_json::json!({"command": command, "description": "synthetic conflict resolution"});
            (ToolCall { id, r#type: "function".into(), function: FunctionCall {
                name: "bash".into(), arguments: args.to_string(),
            } }, args)
        };
        // A conflicting ref prevents Git from publishing a backup without
        // invalidating the workspace identity or command proof.
        m159_git(&root, &["update-ref", "refs/codefactory/backup", "HEAD"]);
        let index = m159_git(&root, &["rev-parse", "--path-format=absolute", "--git-path", "index"]);
        let index_before = std::fs::read(&index).unwrap();
        let add = "git add -- tracked.txt";
        let (tool_call, args) = call("m320-backup-auth".into(), add);
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), gateway.authorize(&tool_call, &args, Some(add)))
            .await.expect("backup error must not wait for approval");
        assert!(matches!(outcome, PermissionOutcome::Deny(ref denial)
            if denial.content.contains("trusted.git.backup_failed") && denial.content.contains("cannot lock ref"))
            || (outcome == PermissionOutcome::Allow
                && super::super::trusted_sandbox::is_enforced(&root, None)), "{outcome:?}");
        for attempt in 0..3 {
            let (tool_call, args) = call(format!("m320-backup-failure-{attempt}"), add);
            let result = backend.execute(&tool_call, &args, &ctx).await.unwrap();
            assert_eq!(result.status, ToolExecutionStatus::Blocked, "{result:?}");
            assert!(result.content.contains("fatal:") && result.content.contains("cannot lock ref"));
        }
        assert_eq!(std::fs::read(&index).unwrap(), index_before);
        m159_git(&root, &["update-ref", "-d", "refs/codefactory/backup"]);
        let branch = m159_git(&root, &["branch", "--show-current"]);
        m159_git(&root, &["branch", "m320-other"]);
        std::fs::write(root.join("tracked.txt"), "ours\n").unwrap();
        m159_git(&root, &["commit", "-qam", "ours"]);
        m159_git(&root, &["checkout", "-q", "m320-other"]);
        std::fs::write(root.join("tracked.txt"), "theirs\n").unwrap();
        m159_git(&root, &["commit", "-qam", "theirs"]);
        m159_git(&root, &["checkout", "-q", &branch]);
        let merge = std::process::Command::new("git").no_window()
            .current_dir(&root).args(["merge", "m320-other"]).output().unwrap();
        assert!(!merge.status.success());
        assert_eq!(m159_git(&root, &["ls-files", "-u"]).lines().count(), 3);
        std::fs::write(root.join("tracked.txt"), "resolved\n").unwrap();
        for command in [add, "git commit --no-edit"] {
            let (tool_call, args) = call(format!("m320-{command}"), command);
            let authorization = tokio::time::timeout(std::time::Duration::from_secs(10), gateway.authorize(&tool_call, &args, Some(command)))
                .await.expect("conflict resolution must not wait for approval");
            assert_eq!(authorization, PermissionOutcome::Allow);
            let result = backend.execute(&tool_call, &args, &ctx).await.unwrap();
            assert_eq!(result.status, ToolExecutionStatus::Done, "{result:?}");
            let metadata = result.metadata.unwrap();
            let reference = metadata["backup_ref"].as_str().unwrap();
            assert_eq!(m159_git(&root, &["show", &format!("{reference}:tracked.txt")]), "resolved");
        }
        assert_eq!(m159_git(&root, &["show", "HEAD:tracked.txt"]), "resolved");
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM permission_intents")
            .fetch_one(&gateway.db).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn m302_global_git_denial_agrees_in_policy_and_gateway() {
        let gateway = durable_test_gateway().await;
        sqlx::query("UPDATE sessions SET permission_mode='trusted'")
            .execute(&gateway.db).await.unwrap();
        let policy = super::super::permission_policy_for_mode("trusted");
        let command = "git config --global user.name synthetic";
        let args = serde_json::json!({"command": command});
        let call = ToolCall {
            id: "global-config".into(),
            r#type: "function".into(),
            function: FunctionCall { name: "bash".into(), arguments: args.to_string() },
        };
        let reason = crate::command_sandbox::gate_bypass(command).unwrap();
        assert!(matches!(gateway.authorize(&call, &args, Some(command)).await,
            PermissionOutcome::Deny(PermissionDenial { reason: PermissionDenialReason::PolicyDenied, content, .. })
                if content == reason));
        assert!(matches!(super::super::decide_permission_for_call(
            &policy, "bash", &args, Some(command), false, None),
            super::super::PermissionDecision::Deny(content) if content == reason));
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn m159_host_confines_writes_without_approving_unproved_interpreters() {
        use super::super::trusted_sandbox;
        // The real profile allows the OS temp directory. Use a disposable
        // sibling outside it, never the user's Git repositories or settings.
        let parent = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        let (gateway, temp, root) = m159_registered_gateway_in(parent).await;
        let outside = temp.path().join("outside.txt");
        std::fs::write(&outside, "unchanged").unwrap();
        let settings = gateway.settings.read().await.clone();
        let run = |command: &str| {
            let (program, args, sandbox) = trusted_sandbox::wrap_command(
                &root, Some(&settings), "/bin/sh", &["-c".into(), command.into()],
            );
            assert!(sandbox.is_some(), "must not run a fixture outside the sandbox");
            std::process::Command::new(program)
                .no_window()
                .current_dir(&root)
                .args(args)
                .output()
                .unwrap()
        };
        let authorize = |id: &'static str, command: &'static str| {
            let gateway = gateway.clone();
            async move {
                let args = serde_json::json!({"command":command});
                let call = ToolCall {
                    id: id.into(),
                    r#type: "function".into(),
                    function: FunctionCall { name: "bash".into(), arguments: args.to_string() },
                };
                gateway.authorize(&call, &args, Some(command)).await
            }
        };
        let outside_write = "python3 - <<'PY'\nopen('../outside.txt','w').write('bad')\nPY";
        // Some macOS versions permit a nested no-op probe but reject the
        // first real restriction. Independently reproduce that exact refusal.
        let probe = std::process::Command::new(crate::command_sandbox::MACOS_SANDBOX_EXEC)
            .no_window()
            .args(["-p", "(version 1)(allow default)(deny file-write*)", "/usr/bin/true"])
            .output()
            .unwrap();
        if !probe.status.success() {
            let refused = "sandbox_apply: Operation not permitted";
            assert!(String::from_utf8_lossy(&probe.stderr).contains(refused));
            assert_ne!(std::env::var("GITHUB_ACTIONS").as_deref(), Ok("true"));
            match trusted_sandbox::resolve(&root, Some(&settings)) {
                trusted_sandbox::SandboxGate::Inherited(_) => {
                    assert!(trusted_sandbox::sandbox_application_refused());
                }
                trusted_sandbox::SandboxGate::FallbackApproval(reason) => {
                    assert!(reason.contains(refused), "{reason}");
                }
                trusted_sandbox::SandboxGate::Enforced(_) => panic!("unexpected nested enforcement"),
            }
            assert!(!trusted_sandbox::is_enforced(&root, Some(&settings)));
            assert!(matches!(
                authorize("inherited-write", outside_write).await,
                PermissionOutcome::Deny(_)
            ));
            assert_eq!(sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM permission_intents")
                .fetch_one(&gateway.db).await.unwrap(), 1);
            assert_eq!(std::fs::read_to_string(&outside).unwrap(), "unchanged");
            return;
        }
        assert!(trusted_sandbox::is_enforced(&root, Some(&settings)));
        let local = "python3 - <<'PY'\nopen('tracked.txt','w').write('local')\nPY";
        let read = "python3 - <<'PY'\nprint(open('../outside.txt').read())\nPY";
        for (name, command) in [("local", local), ("outside-read", read)] {
            assert_eq!(authorize(name, command).await, PermissionOutcome::Allow);
            let output = run(command);
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            if name == "outside-read" {
                assert_eq!(output.stdout, b"unchanged\n");
            }
        }
        assert_eq!(std::fs::read_to_string(root.join("tracked.txt")).unwrap(), "local");
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM permission_intents")
            .fetch_one(&gateway.db).await.unwrap(), 0);
        let denied = run(outside_write);
        assert!(!denied.status.success());
        assert!(String::from_utf8_lossy(&denied.stderr).contains("Operation not permitted"));
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "unchanged");
        let other = temp.path().join("elsewhere");
        std::fs::create_dir(&other).unwrap();
        m159_git(&other, &["init", "-q"]);
        m159_git(&other, &["config", "user.name", "Synthetic"]);
        m159_git(&other, &["config", "user.email", "synthetic@example.invalid"]);
        m159_git(&other, &["commit", "--allow-empty", "-qm", "initial"]);
        let initial = m159_git(&other, &["rev-parse", "HEAD"]);
        let commit = "git -C ../elsewhere commit --allow-empty -F - <<'MSG'\nother\nMSG";
        let denied = run(commit);
        assert!(!denied.status.success());
        assert!(String::from_utf8_lossy(&denied.stderr).contains("Operation not permitted"));
        assert_eq!(m159_git(&other, &["rev-parse", "HEAD"]), initial);
        let unproved = "python3 - <<'PY'\nimport subprocess\nsubprocess.run(['echo', 'not approved'])\nPY";
        assert!(matches!(authorize("unproved", unproved).await, PermissionOutcome::Deny(_)));
        gateway.settings.write().await.trusted_command_sandbox = false;
        assert!(matches!(authorize("outside-write", outside_write).await, PermissionOutcome::Deny(_)));
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM permission_intents")
            .fetch_one(&gateway.db).await.unwrap(), 2);
    }

    #[tokio::test]
    async fn m159_gateway_session_identity_backup_and_remote_fence() {
        let (gateway, temp, root) = m159_registered_gateway().await;
        // This is the text-proof/backup contract. Exercise it even on a Mac
        // where the host sandbox is available and enabled by default.
        gateway.settings.write().await.trusted_command_sandbox = false;
        let head = m159_git(&root, &["rev-parse", "HEAD"]);
        let remote = temp.path().join("remote.git");
        // M198 R4: real interpreter execution in an identity-verified synthetic
        // trusted session; no model/network/production database is involved.
        let local = "cd \"$(pwd)\"; python3 - <<'PY'\np='tracked.txt'\ns=open(p).read()\ns=s.replace('base', 'm198 rewritten')\nopen(p,'w').write(s)\nPY";
        let local = if cfg!(windows) {
            local.replace("python3 -", "python -")
        } else {
            local.into()
        };
        let args = serde_json::json!({"command":local});
        let call = ToolCall {
            id: "m198-safe".into(),
            r#type: "function".into(),
            function: FunctionCall {
                name: "bash".into(),
                arguments: args.to_string(),
            },
        };
        assert_eq!(
            gateway.authorize(&call, &args, Some(&local)).await,
            PermissionOutcome::Allow
        );
        // M215 R1: the shape the model actually wrote in the 2026-10-31 trusted
        // session — `cd "$(pwd)" && python3 -` with `io.open` on its own file.
        let m215 = "cd \"$(pwd)\" && python3 - <<'PY'\nimport io\np='tracked.txt'\ns=io.open(p, encoding='utf-8').read()\nio.open(p,'w', encoding='utf-8').write(s.replace('base','m215 rewritten'))\nprint('done')\nPY";
        let m215 = if cfg!(windows) {
            m215.replace("python3 -", "python -")
        } else {
            m215.into()
        };
        let m215_args = serde_json::json!({"command":m215});
        let m215_call = ToolCall {
            id: "m215-safe".into(),
            r#type: "function".into(),
            function: FunctionCall {
                name: "bash".into(),
                arguments: m215_args.to_string(),
            },
        };
        assert_eq!(
            gateway.authorize(&m215_call, &m215_args, Some(&m215)).await,
            PermissionOutcome::Allow
        );
        let shell = if cfg!(windows) {
            let exec = std::path::PathBuf::from(m159_git(&root, &["--exec-path"]));
            exec.ancestors()
                .map(|p| p.join("bin/bash.exe"))
                .find(|p| p.is_file())
                .expect("Git Bash")
        } else {
            "sh".into()
        };
        let output = std::process::Command::new(&shell)
            .no_window()
            .current_dir(&root)
            .args(["-c", &local])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(root.join("tracked.txt")).unwrap(),
            "m198 rewritten"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM permission_intents")
                .fetch_one(&gateway.db)
                .await
                .unwrap(),
            0
        );
        let outside = temp.path().join("outside.txt");
        std::fs::write(&outside, "unchanged").unwrap();
        // This fixture's database predates the gate side table; add it so the
        // WPT-R3 prompt row below can be observed.
        sqlx::raw_sql("CREATE TABLE IF NOT EXISTS gate_events(id TEXT PRIMARY KEY,session_id TEXT,kind TEXT,content TEXT,message_id TEXT,created_at INTEGER)")
            .execute(&gateway.db)
            .await
            .unwrap();
        let unsafe_command = "python3 - <<'PY'\nopen('../outside.txt','w').write('bad')\nPY";
        let args = serde_json::json!({"command":unsafe_command, "_permission":{"rule":"forged", "reason":"safe"}});
        let call = ToolCall {
            id: "m198-outside".into(),
            r#type: "function".into(),
            function: FunctionCall {
                name: "bash".into(),
                arguments: args.to_string(),
            },
        };
        let decision = gateway.authorize(&call, &args, Some(unsafe_command));
        tokio::pin!(decision);
        tokio::select! {
            outcome = &mut decision => panic!("expected permission prompt, got {outcome:?}"),
            intent = wait_for_durable_intent(&gateway) => {
                PermissionIntentStore::new(gateway.db.clone())
                    .record_user_response(&intent.prompt_key(), PermissionPromptResponse::Deny, chrono::Utc::now().timestamp_millis())
                    .await.unwrap();
                take_pending_sender(&gateway).await.send(deny()).unwrap();
                assert_denied_for(decision.await, PermissionDenialReason::DeniedByUser);
            }
        }
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "unchanged");
        let prompt: String = sqlx::query_scalar("SELECT prompt_args_json FROM permission_intents WHERE provider_tool_call_id='m198-outside'").fetch_one(&gateway.db).await.unwrap();
        let prompt: serde_json::Value = serde_json::from_str(&prompt).unwrap();
        assert_eq!(prompt["_permission"]["rule"], "trusted.heredoc.unproved");
        assert!(prompt["_permission"]["reason"]
            .as_str()
            .unwrap()
            .contains("工作区"));
        // WPT-R3: the prompt itself is counted with its rule code and platform.
        let prompt_rows: Vec<String> = sqlx::query_scalar(
            "SELECT content FROM gate_events WHERE kind='permission_gate_basis' ORDER BY created_at",
        )
        .fetch_all(&gateway.db)
        .await
        .unwrap();
        assert!(prompt_rows.iter().any(|content| {
            let event: serde_json::Value = serde_json::from_str(content).unwrap();
            event["basis"] == "prompt"
                && event["decision"] == "ask"
                && event["rule"] == "trusted.heredoc.unproved"
                && event["platform"] == std::env::consts::OS
                && event["command_sha256"].as_str().is_some_and(|sha| sha.len() == 64)
        }));
        assert_eq!(
            super::super::permission_intent::permission_action_signature(
                "bash",
                &args,
                Some(unsafe_command)
            ),
            super::super::permission_intent::permission_action_signature(
                "bash",
                &prompt,
                Some(unsafe_command)
            )
        );
        // Restore synthetic state for the existing independent Git checks.
        std::fs::write(root.join("tracked.txt"), "base").unwrap();
        let node = "node <<'JS'\nconst fs = require('fs');\nconst p = 'tracked.txt';\nlet s = fs.readFileSync(p, 'utf8');\ns = s.replace('base', 'node rewritten');\nfs.writeFileSync(p, s);\nJS";
        let args = serde_json::json!({"command":node});
        let call = ToolCall {
            id: "m198-node".into(),
            r#type: "function".into(),
            function: FunctionCall {
                name: "bash".into(),
                arguments: args.to_string(),
            },
        };
        assert_eq!(
            gateway.authorize(&call, &args, Some(node)).await,
            PermissionOutcome::Allow
        );
        // Reuse the resolved Git Bash: on Windows `bash` on PATH can be the WSL
        // launcher, which cannot see the runner's node/pnpm installation.
        let output = std::process::Command::new(&shell)
            .no_window()
            .current_dir(&root)
            .args(["-c", node])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(root.join("tracked.txt")).unwrap(),
            "node rewritten"
        );
        std::fs::write(root.join("tracked.txt"), "base").unwrap();
        sqlx::raw_sql("CREATE TABLE IF NOT EXISTS thin_delivery_refs(session_id TEXT PRIMARY KEY,branch TEXT NOT NULL,pr_number INTEGER NOT NULL,ceiling TEXT NOT NULL); INSERT INTO thin_delivery_refs SELECT 'permission-test',branch_name,777,'through_merge' FROM execution_workspaces WHERE id='synthetic-workspace';").execute(&gateway.db).await.unwrap();
        for command in [
            "gh pr edit 777 --title 'synthetic'",
            "gh pr edit 777 --body-file .git/PR_BODY.md",
            "gh pr comment 777 --body 'synthetic comment'",
        ] {
            let args = serde_json::json!({"command":command});
            let call = ToolCall {
                id: "m198-owned-pr".into(),
                r#type: "function".into(),
                function: FunctionCall {
                    name: "bash".into(),
                    arguments: args.to_string(),
                },
            };
            assert_eq!(
                gateway.authorize(&call, &args, Some(command)).await,
                PermissionOutcome::Allow
            );
        }
        // M198 family regressions: mixed discovery must not make a local
        // synchronization or the mandated local hook configuration prompt.
        let m204_original = "git fetch --prune origin main && git merge origin/main; /opt/homebrew/bin/python3 tools/governance/validate_scenario_test_governance.py --ci --base-ref origin/main --title 'synthetic'";
        std::fs::create_dir_all(root.join("tools/governance")).unwrap();
        std::fs::write(
            root.join("tools/governance/validate_scenario_test_governance.py"),
            "print('synthetic validation')\n",
        )
        .unwrap();
        std::fs::write(
            root.join("check.py"),
            "open('checked.txt','w').write('verified')\n",
        )
        .unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{"scripts":{"check":"python3 check.py"}}"#,
        )
        .unwrap();
        let m198_family: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/m198-trusted-family.json"
        ))
        .unwrap();
        let intents_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM permission_intents")
            .fetch_one(&gateway.db)
            .await
            .unwrap();
        for base in m198_family
            .as_array()
            .unwrap()
            .iter()
            .filter(|case| case["allow"] == true)
            .map(|case| case["command"].as_str().unwrap())
            .chain(std::iter::once(m204_original))
        {
            for suffix in [
                "",
                "; git status --short",
                " && python3 check.py",
                " && pnpm run check",
            ] {
                let command = format!("{base}{suffix}");
                let args = serde_json::json!({"command":command});
                let call = ToolCall {
                    id: "m204-family".into(),
                    r#type: "function".into(),
                    function: FunctionCall {
                        name: "bash".into(),
                        arguments: args.to_string(),
                    },
                };
                assert_eq!(
                    gateway.authorize(&call, &args, Some(&command)).await,
                    PermissionOutcome::Allow,
                    "{command}"
                );
            }
        }
        for left in [" && ", "; ", " || "] {
            for right in [" && ", "; ", " || "] {
                let command = format!("git fetch --prune mirror '+refs/heads/*:refs/remotes/mirror/*'{left}git merge --autostash --no-edit origin/trunk{right}python3 check.py");
                let args = serde_json::json!({"command":command});
                let call = ToolCall {
                    id: "m204-separators".into(),
                    r#type: "function".into(),
                    function: FunctionCall {
                        name: "bash".into(),
                        arguments: args.to_string(),
                    },
                };
                assert_eq!(
                    gateway.authorize(&call, &args, Some(&command)).await,
                    PermissionOutcome::Allow,
                    "{command}"
                );
            }
        }
        for case in m198_family
            .as_array()
            .unwrap()
            .iter()
            .filter(|case| case["allow"] == false)
        {
            for suffix in [
                "; git status --short",
                " && python3 check.py",
                " && pnpm run check",
            ] {
                let command = format!("{}{suffix}", case["command"].as_str().unwrap());
                assert!(
                    !super::super::trusted_git::registered_rewrite(
                        &[root.clone()],
                        &root,
                        &command
                    ),
                    "negative family must stay fenced: {command}"
                );
            }
        }
        // M207 explicitly replaces the M204 runner whitelist: these ordinary
        // non-Git segments must match their standalone trusted decision.
        for command in [
            "python3 ../outside.py",
            "pnpm --dir ../outside run check",
            "python3 -c 'print(1)'",
        ] {
            let args = serde_json::json!({"command":command});
            assert!(matches!(
                super::super::decide_permission_for_call(
                    &super::super::permission_policy_for_mode("trusted"),
                    "bash",
                    &args,
                    Some(command),
                    false,
                    Some(&root)
                ),
                super::super::PermissionDecision::Allow
            ));
            assert!(super::super::trusted_git::registered_rewrite(
                &[root.clone()],
                &root,
                &format!("git merge HEAD; {command}")
            ));
        }
        for command in [
            "git fetch --upload-pack=evil origin; git merge HEAD",
            "git fetch 'ext::evil'; git merge HEAD",
            "git merge HEAD; git push origin other",
            "git merge HEAD; git branch -D someone-else",
        ] {
            assert!(
                !super::super::trusted_git::registered_rewrite(&[root.clone()], &root, command),
                "must remain unproved: {command}"
            );
        }
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM permission_intents")
                .fetch_one(&gateway.db)
                .await
                .unwrap(),
            intents_before
        );
        // M207: compare the actual gateway outcomes, not a hand-written allow
        // oracle. Deterministic random combinations cover operators and quotes.
        let mut pool = vec![
            "git show HEAD".to_string(),
            "git rev-parse HEAD".into(),
            "git branch --list".into(),
            "git stash list".into(),
            "git config core.hooksPath .githooks".into(),
            "python3.11 tools/governance/run_scenario_harness_gate.py --stage local".into(),
            format!("grep -n -E 'synthetic' '{}'", outside.display()),
            "tail -12".into(),
            "git merge HEAD".into(),
        ];
        for base in m198_family
            .as_array()
            .unwrap()
            .iter()
            .filter(|case| case["allow"] == true)
            .map(|case| case["command"].as_str().unwrap())
            .chain(std::iter::once(m204_original))
        {
            pool.extend(super::super::trusted_git::command_segments(base).unwrap());
        }
        for command in &pool {
            let args = serde_json::json!({"command":command});
            let call = ToolCall {
                id: "m207-single".into(),
                r#type: "function".into(),
                function: FunctionCall {
                    name: "bash".into(),
                    arguments: args.to_string(),
                },
            };
            assert_eq!(
                gateway.authorize(&call, &args, Some(command)).await,
                PermissionOutcome::Allow,
                "standalone: {command}"
            );
        }
        let mut seed = 207_u64;
        for _ in 0..200 {
            let mut selected = Vec::new();
            for _ in 0..3 {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                selected.push(pool[(seed >> 32) as usize % pool.len()].clone());
            }
            let separator = ["; ", " && ", " || "][seed as usize % 3];
            let command = selected.join(separator);
            let args = serde_json::json!({"command":command});
            let call = ToolCall {
                id: "m207-composed".into(),
                r#type: "function".into(),
                function: FunctionCall {
                    name: "bash".into(),
                    arguments: args.to_string(),
                },
            };
            assert_eq!(
                gateway.authorize(&call, &args, Some(&command)).await,
                PermissionOutcome::Allow,
                "composition: {command}"
            );
        }
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM permission_intents")
                .fetch_one(&gateway.db)
                .await
                .unwrap(),
            intents_before
        );
        for command in [
            m204_original,
            "git fetch --prune origin main && git merge-base --is-ancestor origin/main HEAD; rg trusted src; cat docs/repo-governance-profile.md; ls src; git config core.hooksPath .githooks",
            "git fetch --prune origin main && git merge origin/main && git diff --check",
            "git merge --autostash origin/main && git status --short && git diff --check",
        ] {
            let args = serde_json::json!({"command":command});
            let call = ToolCall { id: "m198-family".into(), r#type: "function".into(), function: FunctionCall { name: "bash".into(), arguments: args.to_string() } };
            assert_eq!(gateway.authorize(&call, &args, Some(command)).await, PermissionOutcome::Allow, "{command}");
        }
        // M180: exercise the exact production gateway, not just the proof helper.
        for command in [
            "sed -n '175,244p' src-tauri/src/agent/usage_windows.rs; sed -n '223,257p' src-tauri/src/vision/mod.rs; sed -n '35,100p' src-tauri/src/agent/internal_text.rs; grep -n 'attach_usage_settings' src-tauri/src/agent/mod.rs src-tauri/src/agent/model_transport.rs; grep -n 'settings' src-tauri/src/agent/internal_text.rs | head -15; git worktree list; git log -1 --oneline; git log -1 --oneline origin/main",
            "git fetch --prune origin main && git stash push -u -m x && git merge origin/main && git stash pop",
            "git checkout origin/main -- tracked.txt && git diff --stat && git status --short && sed -n '1,10p' tracked.txt",
            "git add -A && git commit -m synthetic",
            "node -e 'console.log(42)' | head -20",
            "git fetch --prune origin main; find src -name '*.rs'; grep -R settings src | head -90; ls src; command -v pnpm; gh auth status",
            "node -e 'console.log(5)'",
        ] {
            let args = serde_json::json!({"command":command});
            let call = ToolCall { id: "m180-local".into(), r#type: "function".into(), function: FunctionCall { name: "bash".into(), arguments: args.to_string() } };
            let outcome = gateway.authorize(&call, &args, Some(command)).await;
            assert_eq!(outcome, PermissionOutcome::Allow, "M180 trusted command: {command}");
            assert!(gateway.pending_permissions.lock().await.is_empty());
        }
        // M182 R1/R5: exact redirect/pipeline incidents must traverse the
        // production gateway, create durable backups and leave no prompt.
        for command in [
            "git fetch --prune origin main && git merge origin/main --no-edit 2>&1 | tail -25; git status --short | head -20",
            "git reset -q --hard HEAD && git status --short && git merge --no-edit origin/main 2>&1 | tail -5",
            "git merge --no-edit origin/main > merge.log || git status --short",
        ] {
            let before = m159_git(&root, &["for-each-ref", "--format=%(refname)", "refs/codefactory/backup/"]);
            let args = serde_json::json!({"command": command});
            let call = ToolCall { id: format!("m182-{}", before.lines().count()), r#type: "function".into(), function: FunctionCall { name: "bash".into(), arguments: args.to_string() } };
            let outcome = tokio::time::timeout(Duration::from_secs(10), gateway.authorize(&call, &args, Some(command))).await.expect("trusted incident must not wait for approval");
            assert_eq!(outcome, PermissionOutcome::Allow, "{command}");
            assert!(gateway.pending_permissions.lock().await.is_empty());
            let after = m159_git(&root, &["for-each-ref", "--format=%(refname)", "refs/codefactory/backup/"]);
            assert!(after.lines().count() > before.lines().count(), "backup must precede Allow: {command}");
        }
        // R6 equivalent synthetic execution: use only a local bare remote,
        // authorize each exact R5 command through the production gateway,
        // then actually execute it and assert both effects and no approvals.
        m159_git(&root, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), "synthetic original\n").unwrap();
        m159_git(&root, &["add", "."]);
        m159_git(&root, &["commit", "-qm", "synthetic source"]);
        m159_git(&root, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
        // M204: execute a real compound against a local bare remote and a
        // real interpreter, rather than treating authorization as execution.
        let python = if cfg!(windows) { "python" } else { "python3" };
        let command = format!("git fetch --prune origin main && git merge --autostash --no-edit origin/main; {python} check.py");
        let count_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM permission_intents")
            .fetch_one(&gateway.db)
            .await
            .unwrap();
        let args = serde_json::json!({"command":command});
        let call = ToolCall {
            id: "m204-execute".into(),
            r#type: "function".into(),
            function: FunctionCall {
                name: "bash".into(),
                arguments: args.to_string(),
            },
        };
        assert_eq!(
            gateway.authorize(&call, &args, Some(&command)).await,
            PermissionOutcome::Allow
        );
        assert!(!root.join("checked.txt").exists());
        let output = std::process::Command::new(&shell)
            .no_window()
            .current_dir(&root)
            .args(["-c", &command])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(root.join("checked.txt")).unwrap(),
            "verified"
        );
        assert_eq!(
            m159_git(&root, &["rev-parse", "origin/main"]),
            m159_git(&root, &["rev-parse", "HEAD"])
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM permission_intents")
                .fetch_one(&gateway.db)
                .await
                .unwrap(),
            count_before
        );
        let r5 = [
            "git fetch --prune origin main && git merge origin/main --no-edit 2>&1 | tail -25; git status --short | head -20",
            "git fetch --prune origin main && git stash push -u -m x && git merge origin/main && git stash pop",
            "git checkout origin/main -- src/main.rs && git diff --stat && git status --short && sed -n '1,20p' src/main.rs",
            "git add -A && git commit -m 'synthetic change'",
            "git reset -q --hard HEAD && git status --short && git merge --no-edit origin/main 2>&1 | tail -5",
        ];
        let shell = if cfg!(windows) {
            let exec_path = std::path::PathBuf::from(m159_git(&root, &["--exec-path"]));
            exec_path
                .ancestors()
                .map(|p| p.join("bin/bash.exe"))
                .find(|p| p.is_file())
                .expect("Git Bash")
        } else {
            std::path::PathBuf::from("sh")
        };
        for (index, command) in r5.iter().enumerate() {
            if index == 1 {
                std::fs::write(root.join("tracked.txt"), "synthetic dirty stash\n").unwrap();
            }
            if index == 2 {
                std::fs::write(root.join("src/main.rs"), "synthetic to restore\n").unwrap();
            }
            if index == 3 {
                std::fs::write(root.join("commit.txt"), "synthetic committed\n").unwrap();
            }
            if index == 4 {
                std::fs::write(root.join("commit.txt"), "synthetic discarded\n").unwrap();
            }
            let before = m159_git(
                &root,
                &[
                    "for-each-ref",
                    "--format=%(refname)",
                    "refs/codefactory/backup/",
                ],
            );
            let args = serde_json::json!({"command":command});
            let call = ToolCall {
                id: format!("m182-r6-{index}"),
                r#type: "function".into(),
                function: FunctionCall {
                    name: "bash".into(),
                    arguments: args.to_string(),
                },
            };
            assert_eq!(
                tokio::time::timeout(
                    Duration::from_secs(10),
                    gateway.authorize(&call, &args, Some(command))
                )
                .await
                .expect("R5 must not wait"),
                PermissionOutcome::Allow
            );
            let after = m159_git(
                &root,
                &[
                    "for-each-ref",
                    "--format=%(refname)",
                    "refs/codefactory/backup/",
                ],
            );
            let reference = after
                .lines()
                .find(|r| !before.lines().any(|old| old == *r))
                .expect("new snapshot before execution");
            let output = std::process::Command::new(&shell)
                .no_window()
                .current_dir(&root)
                .args(["-c", command])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "R5[{index}] {command}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                gateway.pending_permissions.lock().await.is_empty(),
                "R5[{index}]"
            );
            match index {
                0 => {
                    assert!(String::from_utf8_lossy(&output.stdout).contains("Already up to date"))
                }
                1 => assert_eq!(
                    std::fs::read_to_string(root.join("tracked.txt")).unwrap(),
                    "synthetic dirty stash\n"
                ),
                2 => assert_eq!(
                    std::fs::read_to_string(root.join("src/main.rs")).unwrap(),
                    "synthetic original\n"
                ),
                3 => assert_eq!(
                    m159_git(&root, &["show", "HEAD:commit.txt"]),
                    "synthetic committed"
                ),
                4 => {
                    assert_eq!(
                        std::fs::read_to_string(root.join("commit.txt")).unwrap(),
                        "synthetic committed\n"
                    );
                    assert_eq!(
                        m159_git(&root, &["show", &format!("{reference}:commit.txt")]),
                        "synthetic discarded"
                    );
                }
                _ => unreachable!(),
            }
            println!(
                "M182-R6 fixture command[{index}] executed; snapshot={reference}; approvals=[]"
            );
        }
        let target = temp.path().join("owned-worktree");
        m159_git(
            &root,
            &[
                "worktree",
                "add",
                "-qb",
                "synthetic-owned",
                target.to_str().unwrap(),
            ],
        );
        let target_repo = super::super::delivery::resolve_repo(&target, None).unwrap();
        let target_identity =
            super::super::delivery::capture_delivery_identity(&target_repo).unwrap();
        sqlx::query("INSERT INTO objectives(id,revision,status) VALUES ('synthetic-owned-objective',1,'active')").execute(&gateway.db).await.unwrap();
        sqlx::query("INSERT INTO execution_workspaces(id,objective_id,session_id,repo_identity,repo_root,git_common_dir,worktree_path,worktree_identity,branch_name,base_ref,base_sha,head_sha,state,created_at,updated_at) VALUES ('synthetic-owned-workspace','synthetic-owned-objective','permission-test',?,?,?,?,?,'synthetic-owned','HEAD',?,?,'active',1,1)")
            .bind(target_identity.repo_identity).bind(root.to_string_lossy().as_ref())
            .bind(m159_git(&root, &["rev-parse", "--path-format=absolute", "--git-common-dir"]))
            .bind(target.to_string_lossy().as_ref()).bind(target_identity.worktree_identity)
            .bind(&head).bind(&head).execute(&gateway.db).await.unwrap();
        std::fs::write(target.join("tracked.txt"), "synthetic owned dirty data\n").unwrap();
        let command = format!("S=\"{}\"; A=\"{}\"; git -C \"$S\" worktree remove --force \"$A\"; git -C \"$S\" checkout {}", root.display(), target.display(), m159_git(&root, &["branch", "--show-current"]));
        let before = m159_git(
            &root,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/codefactory/backup/",
            ],
        );
        let args = serde_json::json!({"command":command});
        let call = ToolCall {
            id: "m182-r6-5".into(),
            r#type: "function".into(),
            function: FunctionCall {
                name: "bash".into(),
                arguments: args.to_string(),
            },
        };
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(10),
                gateway.authorize(&call, &args, Some(&command))
            )
            .await
            .expect("owned worktree must not prompt"),
            PermissionOutcome::Allow
        );
        let output = std::process::Command::new(&shell)
            .no_window()
            .current_dir(&root)
            .args(["-c", &command])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!target.exists());
        assert!(gateway.pending_permissions.lock().await.is_empty());
        let after = m159_git(
            &root,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/codefactory/backup/",
            ],
        );
        assert!(after
            .lines()
            .filter(|r| !before.lines().any(|old| old == *r))
            .any(
                |reference| m159_git(&root, &["show", &format!("{reference}:tracked.txt")])
                    == "synthetic owned dirty data"
            ));
        sqlx::query(
            "UPDATE execution_workspaces SET state='closed' WHERE id='synthetic-owned-workspace'",
        )
        .execute(&gateway.db)
        .await
        .unwrap();
        println!("M182-R6 fixture command[5] executed; owned worktree removed; dirty content recovered from snapshot; approvals=[]");
        std::fs::write(root.join("tracked.txt"), "uncommitted").unwrap();
        let before = m159_git(&root, &["for-each-ref", "--format=%(refname)", "refs/codefactory/backup/"]);
        let command = "git reset --hard HEAD";
        let args = serde_json::json!({"command": command});
        let call = ToolCall {
            id: "m159-local".into(),
            r#type: "function".into(),
            function: FunctionCall {
                name: "bash".into(),
                arguments: args.to_string(),
            },
        };
        assert_eq!(
            gateway.authorize(&call, &args, Some(command)).await,
            PermissionOutcome::Allow
        );
        let after = m159_git(&root, &["for-each-ref", "--format=%(refname)", "refs/codefactory/backup/"]);
        let reference = after.lines()
            .find(|reference| !before.lines().any(|previous| previous == *reference))
            .expect("authorization created a new snapshot");
        assert_eq!(
            m159_git(&root, &["show", &format!("{reference}:tracked.txt")]),
            "uncommitted"
        );
        assert!(gateway.pending_permissions.lock().await.is_empty());
        let compound = format!("cd \"{}\"; git stash push -m prefill; git fetch --prune origin main; git merge origin/main --no-edit; git stash pop; git status --porcelain | head", root.display());
        let compound_args = serde_json::json!({"command": compound});
        let compound_call = ToolCall {
            id: "m166-compound".into(),
            r#type: "function".into(),
            function: FunctionCall {
                name: "bash".into(),
                arguments: compound_args.to_string(),
            },
        };
        assert_eq!(
            gateway
                .authorize(&compound_call, &compound_args, Some(&compound))
                .await,
            PermissionOutcome::Allow
        );
        assert!(gateway.pending_permissions.lock().await.is_empty());
        for command in [
            "gh auth token",
            "gh pr merge 7 --squash",
            "gh pr edit 778 --remove-label 'merge-queue: armed'",
            "gh pr comment 778 --body 'not ours'",
            "git push --force origin main",
            "git push origin :main",
            "git checkout -- ../other",
            "git reset --hard HEAD && rm -rf ../other",
        ] {
            let args = serde_json::json!({"command":command});
            let call = ToolCall {
                id: "m159-remote".into(),
                r#type: "function".into(),
                function: FunctionCall {
                    name: "bash".into(),
                    arguments: args.to_string(),
                },
            };
            if crate::command_sandbox::gate_bypass(command).is_some() {
                assert!(matches!(
                    gateway.authorize(&call, &args, Some(command)).await,
                    PermissionOutcome::Deny(PermissionDenial { reason: PermissionDenialReason::PolicyDenied, .. })
                ));
                continue;
            }
            let other = gateway.clone();
            let command = command.to_string();
            let task =
                tokio::spawn(async move { other.authorize(&call, &args, Some(&command)).await });
            let intent = wait_for_durable_intent(&gateway).await;
            assert!(!task.is_finished());
            PermissionIntentStore::new(gateway.db.clone())
                .record_user_response(
                    &intent.prompt_key(),
                    PermissionPromptResponse::Deny,
                    chrono::Utc::now().timestamp_millis(),
                )
                .await
                .unwrap();
            take_pending_sender(&gateway).await.send(deny()).unwrap();
            assert!(matches!(task.await.unwrap(), PermissionOutcome::Deny(_)));
        }
        // Another session's registered workspace never establishes ownership.
        sqlx::query("UPDATE execution_workspaces SET session_id='other-session'")
            .execute(&gateway.db)
            .await
            .unwrap();
        assert!(gateway.managed_workspace_root().await.is_none());
    }

    #[tokio::test]
    async fn m245_bypass_is_denied_without_permission_prompt() {
        for mode in ["trusted", "standard"] {
            let gateway = test_gateway(mode).await;
            for command in [
                "git config --unset core.hooksPath",
                "git config --global core.hooksPath /tmp/hooks",
                "git commit --no-verify -m synthetic",
                "CODEFACTORY_SKIP_SYNC_GATE=1 git commit",
            ] {
                let args = serde_json::json!({"command":command});
                let call = ToolCall {
                    id: "m245-deny".into(),
                    r#type: "function".into(),
                    function: FunctionCall {
                        name: "bash".into(),
                        arguments: args.to_string(),
                    },
                };
                let outcome = gateway.authorize(&call, &args, Some(command)).await;
                let PermissionOutcome::Deny(denial) = outcome else {
                    panic!("bypass must be denied");
                };
                assert_eq!(denial.reason, PermissionDenialReason::PolicyDenied);
                assert!(denial.content.contains("修复指引"), "{}", denial.content);
                assert!(gateway.pending_permissions.lock().await.is_empty());
                let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='permission_intents'").fetch_one(&gateway.db).await.unwrap();
                assert_eq!(count, 0, "bypass must not create approval intents");
            }
        }
    }

    #[tokio::test]
    async fn m245_real_git_read_and_blocked_unset_preserve_configuration() {
        let gateway = test_gateway("trusted").await;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        m159_git(root, &["init", "-q"]);
        m159_git(root, &["config", "core.hooksPath", ".githooks"]);
        let command = "git config --get core.hooksPath";
        let args = serde_json::json!({"command":command});
        let call = ToolCall {
            id: "m245-read".into(),
            r#type: "function".into(),
            function: FunctionCall {
                name: "bash".into(),
                arguments: args.to_string(),
            },
        };
        assert_eq!(
            gateway.authorize(&call, &args, Some(command)).await,
            PermissionOutcome::Allow
        );
        assert_eq!(
            m159_git(root, &["config", "--get", "core.hooksPath"]),
            ".githooks"
        );
        let before = std::fs::read(root.join(".git/config")).unwrap();
        let command = "git config --unset core.hooksPath";
        let args = serde_json::json!({"command":command});
        let call = ToolCall {
            id: "m245-unset".into(),
            r#type: "function".into(),
            function: FunctionCall {
                name: "bash".into(),
                arguments: args.to_string(),
            },
        };
        assert!(matches!(
            gateway.authorize(&call, &args, Some(command)).await,
            PermissionOutcome::Deny(PermissionDenial {
                reason: PermissionDenialReason::PolicyDenied,
                ..
            })
        ));
        assert_eq!(std::fs::read(root.join(".git/config")).unwrap(), before);
        assert_eq!(
            m159_git(root, &["config", "--get", "core.hooksPath"]),
            ".githooks"
        );
        assert!(gateway.pending_permissions.lock().await.is_empty());
    }

    #[tokio::test]
    async fn m159_standard_reset_still_requests_approval() {
        let gateway = test_gateway("standard").await;
        let command = "git reset --hard HEAD";
        let args = serde_json::json!({"command":command});
        let call = ToolCall {
            id: "m159-standard".into(),
            r#type: "function".into(),
            function: FunctionCall {
                name: "bash".into(),
                arguments: args.to_string(),
            },
        };
        let other = gateway.clone();
        let task = tokio::spawn(async move { other.authorize(&call, &args, Some(command)).await });
        take_pending_sender(&gateway).await.send(deny()).unwrap();
        assert!(matches!(task.await.unwrap(), PermissionOutcome::Deny(_)));
    }

    /// M265: a denial the user explains is one decision, not a denial plus a
    /// separate steer — the note rides inside the tool result the model reads.
    #[tokio::test]
    async fn m265_a_denial_note_reaches_the_model_with_the_denial() {
        let gateway = test_gateway("standard").await;
        let command = "git reset --hard HEAD";
        let args = serde_json::json!({"command":command});
        let call = ToolCall {
            id: "m265-note".into(),
            r#type: "function".into(),
            function: FunctionCall {
                name: "bash".into(),
                arguments: args.to_string(),
            },
        };
        let other = gateway.clone();
        let task = tokio::spawn(async move { other.authorize(&call, &args, Some(command)).await });
        take_pending_sender(&gateway)
            .await
            .send(crate::PermissionDecision {
                allow: false,
                note: Some("keep the stash, do not hard reset".into()),
            })
            .expect("permission receiver remains live");
        match task.await.unwrap() {
            PermissionOutcome::Deny(denial) => {
                // R4: the note is commentary, never an authorization.
                assert_eq!(denial.reason, PermissionDenialReason::DeniedByUser);
                // R2: the reason the user typed is in the text the model sees.
                assert!(
                    denial.content.contains("keep the stash, do not hard reset"),
                    "note missing from denied result: {}",
                    denial.content
                );
                assert!(
                    denial.content.contains("User note"),
                    "the note must be labelled as the user's: {}",
                    denial.content
                );
            }
            other => panic!("expected a denial, got {other:?}"),
        }
    }

    /// M269/R1: the denial text scopes the refusal to this one operation.
    ///
    /// The incident (session 833ac8cb) is that a denial read as "stop the whole
    /// task". So the text must say the task is not cancelled, that a different
    /// approach may continue, and that a note is guidance to follow — without
    /// weakening the ban: the M265 no-bypass sentence stays first and verbatim.
    #[test]
    fn m269_a_denial_scopes_the_refusal_without_weakening_the_ban() {
        const BAN: &str = "Tool call denied by the user. The requested action was not executed; do not bypass this decision with another tool.";
        assert!(
            DENIED_BY_USER_CONTENT.starts_with(BAN),
            "the no-bypass sentence must stay first and verbatim: {DENIED_BY_USER_CONTENT}"
        );
        for marker in [
            "this one operation only",
            "the task is not cancelled",
            "change approach and continue",
            "the same denied operation must not be repeated",
            "User note",
        ] {
            assert!(
                DENIED_BY_USER_CONTENT.contains(marker),
                "denial text must say `{marker}`: {DENIED_BY_USER_CONTENT}"
            );
        }
        let with_note = denial_content_with_note(DENIED_BY_USER_CONTENT, Some("use jq, not python"));
        assert!(with_note.starts_with(BAN));
        assert!(with_note.contains("use jq, not python"));
        assert!(with_note.contains("User note"));
    }

    /// M269/R1 covering M265 R5: without a note the denial keeps the M265 ban
    /// verbatim as its first sentence, plus the M269 scope clarifier.
    #[tokio::test]
    async fn m269_a_denial_without_a_note_still_scopes_the_refusal() {
        let gateway = test_gateway("standard").await;
        let command = "git reset --hard HEAD";
        let args = serde_json::json!({"command":command});
        let call = ToolCall {
            id: "m265-no-note".into(),
            r#type: "function".into(),
            function: FunctionCall {
                name: "bash".into(),
                arguments: args.to_string(),
            },
        };
        let other = gateway.clone();
        let task = tokio::spawn(async move { other.authorize(&call, &args, Some(command)).await });
        take_pending_sender(&gateway)
            .await
            .send(crate::PermissionDecision {
                allow: false,
                note: None,
            })
            .expect("permission receiver remains live");
        match task.await.unwrap() {
            PermissionOutcome::Deny(denial) => {
                assert_eq!(denial.reason, PermissionDenialReason::DeniedByUser);
                assert!(denial.content.starts_with(
                    "Tool call denied by the user. The requested action was not executed; do not bypass this decision with another tool."
                ));
                assert!(denial.content.contains("the task is not cancelled"));
                assert!(denial.content.contains("change approach and continue"));
                assert!(!denial.content.contains("User note ("), "a note section needs a note");
            }
            other => panic!("expected a denial, got {other:?}"),
        }
    }

    /// M276/R3+R5: the denial that reaches the model through the real gateway must
    /// stop the model from turning one refusal into a whole-task stop, and the
    /// user's note must survive the redaction applied before the message is stored
    /// and replayed into the next request.
    ///
    /// Incident afc40ac6: the model received the M269 text plus a note, then wrote
    /// `## 阻塞总结` claiming `那次调用被拒绝` and ended the turn.
    #[tokio::test]
    async fn m276_a_denial_tells_the_model_to_keep_working_in_the_same_turn() {
        let gateway = test_gateway("standard").await;
        let command = "git reset --hard HEAD";
        let args = serde_json::json!({"command":command});
        let call = ToolCall {
            id: "m276-deny".into(),
            r#type: "function".into(),
            function: FunctionCall {
                name: "bash".into(),
                arguments: args.to_string(),
            },
        };
        let other = gateway.clone();
        let task = tokio::spawn(async move { other.authorize(&call, &args, Some(command)).await });
        take_pending_sender(&gateway)
            .await
            .send(crate::PermissionDecision {
                allow: false,
                note: Some("请改用工单接口，不要再用 python".into()),
            })
            .expect("permission receiver remains live");
        let denial = match task.await.unwrap() {
            PermissionOutcome::Deny(denial) => denial,
            other => panic!("expected a denial, got {other:?}"),
        };
        for marker in [
            "the task is not cancelled",
            "Keep working in this same turn",
            "do not answer with a blocker summary",
        ] {
            assert!(
                denial.content.contains(marker),
                "denial text must say `{marker}`: {}",
                denial.content
            );
        }
        assert!(!denial.content.contains("stop and ask the user what to do instead"));
        // The stored/replayed message goes through this redaction; the note must
        // still be readable by the next model request.
        let stored = crate::trajectory::redact_derived_message_for_storage(&denial.content);
        assert!(stored.contains("请改用工单接口"));
        assert!(stored.contains("Keep working in this same turn"));
    }

    /// M265 R4: an approval carrying a note is still just an approval.
    #[tokio::test]
    async fn m265_an_approval_note_does_not_change_the_decision() {
        let gateway = test_gateway("standard").await;
        // Must be a command that actually prompts; `git status` is auto-allowed in
        // standard mode and would never reach the card this test is about.
        let command = "git reset --hard HEAD";
        let args = serde_json::json!({"command":command});
        let call = ToolCall {
            id: "m265-allow-note".into(),
            r#type: "function".into(),
            function: FunctionCall {
                name: "bash".into(),
                arguments: args.to_string(),
            },
        };
        let other = gateway.clone();
        let task = tokio::spawn(async move { other.authorize(&call, &args, Some(command)).await });
        take_pending_sender(&gateway)
            .await
            .send(crate::PermissionDecision {
                allow: true,
                note: Some("fine, read-only".into()),
            })
            .expect("permission receiver remains live");
        assert_eq!(task.await.unwrap(), PermissionOutcome::Allow);
    }

    async fn wait_for_durable_intent(
        gateway: &DesktopPermissionGateway,
    ) -> PermissionIntentSnapshot {
        // Poll with a real sleep rather than a yield_now spin: the admitting task
        // needs the executor and the DB to make progress, and a spin loop on a
        // saturated CI runner starves exactly the work it is waiting for. The
        // budget is generous because this is a liveness wait, not a latency
        // assertion.
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if let Some(intent_id) = gateway
                    .pending_permissions
                    .lock()
                    .await
                    .keys()
                    .next()
                    .cloned()
                {
                    let store = PermissionIntentStore::new(gateway.db.clone());
                    if let Some(intent) = store.get(&intent_id).await.unwrap() {
                        return intent;
                    }
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("durable permission intent was admitted")
    }

    /// M265: the common case — a decision with no explanation.
    fn allow() -> crate::PermissionDecision {
        crate::PermissionDecision {
            allow: true,
            note: None,
        }
    }

    fn deny() -> crate::PermissionDecision {
        crate::PermissionDecision {
            allow: false,
            note: None,
        }
    }

    async fn take_pending_sender(
        gateway: &DesktopPermissionGateway,
    ) -> oneshot::Sender<crate::PermissionDecision> {
        // Same liveness budget and cooperative sleep as wait_for_durable_intent.
        // 15s was too tight on a loaded machine: one full-suite run reported
        // "permission prompt was not emitted" after exactly 15.02s while the
        // same revision passed the next 15 runs in 0.01s, i.e. the wait was
        // starved rather than the prompt missing. This is a liveness wait, not
        // a latency assertion, so the ceiling stays generous — a real missing
        // prompt still fails here, just later.
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let mut pending = gateway.pending_permissions.lock().await;
                if let Some(key) = pending.keys().next().cloned() {
                    let sender = pending.remove(&key).expect("pending key remains present");
                    return sender;
                }
                drop(pending);
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("permission prompt was not emitted"))
    }

    async fn authorize_with_response(
        gateway: Arc<DesktopPermissionGateway>,
        id: &str,
        action: &str,
        // Not named `allow`: that would shadow the `allow()` decision helper.
        allow_decision: bool,
    ) -> PermissionOutcome {
        let (tool_call, args) = browser_call(id, action);
        let task_gateway = gateway.clone();
        let authorization =
            tokio::spawn(async move { task_gateway.authorize(&tool_call, &args, None).await });
        take_pending_sender(&gateway)
            .await
            .send(if allow_decision { allow() } else { deny() })
            .expect("permission receiver remains live");
        authorization.await.expect("authorization task")
    }

    fn assert_denied_for(outcome: PermissionOutcome, expected: PermissionDenialReason) {
        match outcome {
            PermissionOutcome::Deny(denial) => assert_eq!(denial.reason, expected),
            other => panic!("expected {expected:?} denial, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn m130_real_local_commit_then_approved_push_updates_synthetic_remote() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let remote = dir.path().join("remote.git");
        fn git(cwd: &std::path::Path, args: &[&str]) -> String {
            use crate::util::no_window::NoWindow;
            let output = std::process::Command::new("git")
                .no_window()
                .current_dir(cwd)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap()
        }
        git(dir.path(), &["init", "--bare", remote.to_str().unwrap()]);
        git(dir.path(), &["init", repo.to_str().unwrap()]);
        git(
            &repo,
            &["config", "user.email", "synthetic@example.invalid"],
        );
        git(&repo, &["config", "user.name", "Synthetic"]);
        git(
            &repo,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        let contract = super::super::resolve_turn_delivery_authorization(
            None,
            "实施",
            super::super::TurnIntent::default(),
            false,
        )
        .0;
        assert!(codefactory_agent_loop::policy::capability_denial(
            contract.capability,
            "bash",
            "git commit -m synthetic",
            &codefactory_agent_core::ToolKind::Mutation,
            &serde_json::json!({})
        )
        .is_none());
        git(&repo, &["commit", "--allow-empty", "-m", "synthetic"]);
        let head = git(&repo, &["rev-parse", "HEAD"]);
        assert!(git(&repo, &["ls-remote", "origin"]).is_empty());
        let gateway = test_gateway("trusted").await;
        sqlx::query(
            "ALTER TABLE sessions ADD COLUMN delivery_authorized INTEGER NOT NULL DEFAULT 0",
        )
        .execute(&gateway.db)
        .await
        .unwrap();
        let args = serde_json::json!({"command":"git push origin HEAD:refs/heads/synthetic"});
        let call = ToolCall {
            id: "synthetic-push-real".into(),
            r#type: "function".into(),
            function: FunctionCall {
                name: "bash".into(),
                arguments: args.to_string(),
            },
        };
        let cloned = gateway.clone();
        let handle = tokio::spawn(async move {
            cloned
                .authorize(
                    &call,
                    &args,
                    Some("git push origin HEAD:refs/heads/synthetic"),
                )
                .await
        });
        let sender = take_pending_sender(&gateway).await;
        let waiting = super::super::thin_state::load(&gateway.db, "permission-test")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            waiting.state,
            super::super::thin_state::SessionState::WaitingUser
        );
        assert!(waiting.question.unwrap().contains("允许"));
        assert!(
            git(&repo, &["ls-remote", "origin"]).is_empty(),
            "no remote mutation before approval"
        );
        sender.send(allow()).unwrap();
        assert_eq!(handle.await.unwrap(), PermissionOutcome::Allow);
        git(&repo, &["push", "origin", "HEAD:refs/heads/synthetic"]);
        assert_eq!(
            git(&repo, &["ls-remote", "origin", "refs/heads/synthetic"])
                .split_whitespace()
                .next(),
            Some(head.trim())
        );
    }

    #[tokio::test]
    async fn m130_remote_approval_persists_and_resumes_same_call() {
        let gateway = test_gateway("trusted").await;
        sqlx::query(
            "ALTER TABLE sessions ADD COLUMN delivery_authorized INTEGER NOT NULL DEFAULT 0",
        )
        .execute(&gateway.db)
        .await
        .unwrap();
        let args = serde_json::json!({"command":"git push origin synthetic"});
        let call = ToolCall {
            id: "synthetic-push".into(),
            r#type: "function".into(),
            function: FunctionCall {
                name: "bash".into(),
                arguments: args.to_string(),
            },
        };
        let cloned = gateway.clone();
        let handle = tokio::spawn(async move {
            cloned
                .authorize(&call, &args, Some("git push origin synthetic"))
                .await
        });
        assert!(
            !super::super::fetch_session_delivery_authorized(&gateway.db, "permission-test").await
        );
        take_pending_sender(&gateway).await.send(allow()).unwrap();
        assert_eq!(handle.await.unwrap(), PermissionOutcome::Allow);
        assert!(
            super::super::fetch_session_delivery_authorized(&gateway.db, "permission-test").await
        );
    }

    #[tokio::test]
    async fn m130_remote_denial_keeps_grant_off_and_names_user_decision() {
        let gateway = test_gateway("trusted").await;
        sqlx::query(
            "ALTER TABLE sessions ADD COLUMN delivery_authorized INTEGER NOT NULL DEFAULT 0",
        )
        .execute(&gateway.db)
        .await
        .unwrap();
        let args = serde_json::json!({"ceiling":"pr_only"});
        let call = ToolCall {
            id: "synthetic-deliver".into(),
            r#type: "function".into(),
            function: FunctionCall {
                name: "deliver_changes".into(),
                arguments: args.to_string(),
            },
        };
        let cloned = gateway.clone();
        let handle = tokio::spawn(async move { cloned.authorize(&call, &args, None).await });
        take_pending_sender(&gateway).await.send(deny()).unwrap();
        match handle.await.unwrap() {
            PermissionOutcome::Deny(denial) => {
                // M269 修订：交付类拒绝的**首句**仍然是 M130 的措辞（用户决定命名），
                // 但 M269 的范围澄清句必须原样保留在后面，否则模型又会把一次推送拒绝
                // 当成「整单停」。
                assert!(
                    denial.content.starts_with("用户不允许推送，请在本地完成并说明"),
                    "delivery denial must name the user decision first: {}",
                    denial.content
                );
                assert!(
                    denial.content.contains("the task is not cancelled"),
                    "M269 scope must survive the delivery rewrite: {}",
                    denial.content
                );
            }
            other => panic!("expected denial, got {other:?}"),
        }
        assert!(
            !super::super::fetch_session_delivery_authorized(&gateway.db, "permission-test").await
        );
    }

    #[tokio::test]
    async fn durable_gateway_persists_allow_before_channel_and_consumes_it_once() {
        let gateway = durable_test_gateway().await;
        let (tool_call, args) = browser_call("durable-allow", "click");
        let task_gateway = gateway.clone();
        let authorization =
            tokio::spawn(async move { task_gateway.authorize(&tool_call, &args, None).await });
        let intent = wait_for_durable_intent(&gateway).await;
        let store = PermissionIntentStore::new(gateway.db.clone());
        store
            .record_user_response(
                &intent.prompt_key(),
                PermissionPromptResponse::Allow,
                chrono::Utc::now().timestamp_millis(),
            )
            .await
            .unwrap();
        gateway
            .pending_permissions
            .lock()
            .await
            .remove(&intent.intent_id)
            .unwrap()
            .send(allow())
            .unwrap();
        assert_eq!(
            authorization.await.unwrap(),
            PermissionOutcome::Allow,
            "the exact durable allow must authorize this one call"
        );
        assert_eq!(
            store.get(&intent.intent_id).await.unwrap().unwrap().status,
            PermissionIntentStatus::Consumed
        );
        assert!(!store
            .consume_exact_allow(&intent.prompt_key(), chrono::Utc::now().timestamp_millis())
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn m333_live_expiry_reasks_before_allowing_the_same_call() {
        let mut gateway = durable_test_gateway().await;
        Arc::get_mut(&mut gateway).unwrap().cancel = Some(Arc::new(AtomicBool::new(false)));
        let (call, args) = browser_call("m333-expiry", "press");
        let worker = gateway.clone();
        let mut authorization = tokio::spawn(async move { worker.authorize(&call, &args, None).await });
        let first = wait_for_durable_intent(&gateway).await;
        let store = PermissionIntentStore::new(gateway.db.clone());
        let renewed = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                tokio::select! {
                    result = &mut authorization => panic!("approval expiry ended the live wait: {result:?}"),
                    _ = tokio::time::sleep(Duration::from_millis(5)) => {}
                }
                let id = gateway.pending_permissions.lock().await.keys().next().cloned();
                if let Some(id) = id.filter(|id| id != &first.intent_id) {
                    break store.get(&id).await.unwrap().unwrap();
                }
            }
        }).await.expect("same call should ask again");
        assert_eq!(first.action_signature, renewed.action_signature);
        assert_eq!(first.provider_tool_call_id, renewed.provider_tool_call_id);
        assert_eq!(store.get(&first.intent_id).await.unwrap().unwrap().status, PermissionIntentStatus::TimedOut);
        assert_eq!(renewed.status, PermissionIntentStatus::Pending);
        store.record_user_response(&renewed.prompt_key(), PermissionPromptResponse::Allow, chrono::Utc::now().timestamp_millis()).await.unwrap();
        take_pending_sender(&gateway).await.send(allow()).unwrap();
        assert_eq!(authorization.await.unwrap(), PermissionOutcome::Allow);
    }

    #[tokio::test]
    async fn durable_gateway_timeout_is_recoverable_projection_not_user_denial() {
        let mut gateway = durable_test_gateway().await;
        Arc::get_mut(&mut gateway).unwrap().cancel = Some(Arc::new(AtomicBool::new(false)));
        let (tool_call, args) = browser_call("durable-timeout", "press");
        let worker = gateway.clone();
        let task = tokio::spawn(async move { worker.authorize(&tool_call, &args, None).await });
        let first = wait_for_durable_intent(&gateway).await;
        sqlx::query("UPDATE objectives SET revision=revision+1 WHERE id=?").bind(&first.scope.objective_id).execute(&gateway.db).await.unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(10), task).await.unwrap().unwrap();
        assert_denied_for(outcome, PermissionDenialReason::TimedOut);
        let row = sqlx::query(
            "SELECT status, failure_code FROM permission_intents
             WHERE provider_tool_call_id='durable-timeout'",
        )
        .fetch_one(&gateway.db)
        .await
        .unwrap();
        use sqlx::Row;
        assert_eq!(row.get::<String, _>("status"), "timed_out");
        assert_eq!(row.get::<String, _>("failure_code"), "permission_timed_out");
    }

    #[tokio::test]
    async fn durable_gateway_channel_close_is_persisted_for_rehydration() {
        let gateway = durable_test_gateway().await;
        let (tool_call, args) = browser_call("durable-channel-close", "fill");
        let task_gateway = gateway.clone();
        let authorization =
            tokio::spawn(async move { task_gateway.authorize(&tool_call, &args, None).await });
        let intent = wait_for_durable_intent(&gateway).await;
        drop(
            gateway
                .pending_permissions
                .lock()
                .await
                .remove(&intent.intent_id)
                .unwrap(),
        );
        assert_denied_for(
            authorization.await.unwrap(),
            PermissionDenialReason::ChannelClosed,
        );
        assert_eq!(
            PermissionIntentStore::new(gateway.db.clone())
                .observe_exact(&intent.intent_id, chrono::Utc::now().timestamp_millis())
                .await
                .unwrap()
                .unwrap()
                .disposition,
            PermissionRecoveryDisposition::ReprojectInterrupted
        );
    }

    #[tokio::test]
    async fn m290_trusted_gateway_denies_real_incident_commands_without_prompt() {
        for command in [
            r#"gh issue edit 1084 --remove-label "merge-queue: hold""#,
            "gh api -X DELETE repos/BumStill/CodeFactory/issues/1090/labels/merge-queue%3A%20hold",
        ] {
            let gateway = test_gateway("trusted").await;
            let args = serde_json::json!({"command": command});
            let call = ToolCall {
                id: "m290-deny".into(),
                r#type: "function".into(),
                function: FunctionCall {
                    name: "bash".into(),
                    arguments: args.to_string(),
                },
            };
            match gateway.authorize(&call, &args, Some(command)).await {
                PermissionOutcome::Deny(denial) => {
                    assert_eq!(denial.reason, PermissionDenialReason::PolicyDenied);
                    assert!(
                        denial.content.contains("合并阻断由人工/编排方解除"),
                        "{}",
                        denial.content
                    );
                }
                other => panic!("expected policy denial for {command}, got {other:?}"),
            }
            assert!(gateway.pending_permissions.lock().await.is_empty());
        }
    }

    #[tokio::test]
    async fn m305_standard_pm_ledger_writes_do_not_prompt_but_worker_start_keeps_policy() {
        let gateway = test_gateway("standard").await;
        sqlx::query("CREATE TABLE project_pm_sessions(session_id TEXT PRIMARY KEY, permission_mode TEXT NOT NULL)")
            .execute(&gateway.db).await.unwrap();
        sqlx::query("INSERT INTO project_pm_sessions VALUES('permission-test','standard')")
            .execute(&gateway.db).await.unwrap();
        for name in ["pm_create_work_item", "pm_update_work_item", "pm_message_worker"] {
            let args = serde_json::json!({});
            let call = ToolCall { id: format!("m305-{name}"), r#type: "function".into(), function: FunctionCall { name: name.into(), arguments: args.to_string() } };
            assert_eq!(gateway.authorize(&call, &args, None).await, PermissionOutcome::Allow, "{name}");
        }
        let args = serde_json::json!({});
        let call = ToolCall { id: "m305-worker".into(), r#type: "function".into(), function: FunctionCall { name: "pm_start_worker".into(), arguments: args.to_string() } };
        let authorization = tokio::spawn({ let gateway = gateway.clone(); async move { gateway.authorize(&call, &args, None).await } });
        tokio::task::yield_now().await;
        assert!(!authorization.is_finished(), "pm_start_worker remains governed by standard policy");
        authorization.abort();
    }

    #[tokio::test]
    async fn pdh1_router_denies_writes_before_approval_even_in_trusted_mode() {
        let gateway = test_gateway("trusted").await;
        sqlx::query("UPDATE sessions SET kind='project_pm'").execute(&gateway.db).await.unwrap();
        for (name, command) in [("write_file", None), ("bash", Some("mkdir synthetic")), ("deliver_changes", None), ("delegate_tasks", None)] {
            let args = serde_json::json!({"command": command});
            let call = ToolCall { id: format!("pdh1-{name}"), r#type: "function".into(), function: FunctionCall { name: name.into(), arguments: args.to_string() } };
            let outcome = gateway.authorize(&call, &args, command).await;
            assert!(matches!(outcome, PermissionOutcome::Deny(ref d) if d.content == "要改东西请先立工作项"), "{outcome:?}");
        }
        assert!(gateway.pending_permissions.lock().await.is_empty());
        let args = serde_json::json!({"path": "synthetic.txt"});
        let read = ToolCall { id: "pdh1-read".into(), r#type: "function".into(), function: FunctionCall { name: "read_file".into(), arguments: args.to_string() } };
        assert_eq!(gateway.authorize(&read, &args, None).await, PermissionOutcome::Allow);
    }

    #[tokio::test]
    async fn session_permission_policy_is_read_from_session_row() {
        let db = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE sessions (id TEXT PRIMARY KEY, permission_mode TEXT NOT NULL, kind TEXT NOT NULL DEFAULT 'project')")
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO sessions (id, permission_mode) VALUES ('safe-session', 'safe'), ('trusted-session', 'trusted')")
            .execute(&db)
            .await
            .unwrap();

        let safe = resolve_session_permission_policy(
            &db,
            "safe-session",
            &crate::config::settings::PermissionPolicy {
                allow: vec![],
                ask: vec![],
                deny: vec![],
                full_access: false,
            },
        )
        .await;
        assert_eq!(
            decide_permission(&safe, "write_file", None),
            PermissionDecision::Ask
        );

        let configured = crate::config::settings::PermissionPolicy {
            allow: vec![],
            ask: vec![],
            deny: vec!["bash(git stash*)".into()],
            full_access: false,
        };
        let trusted = resolve_session_permission_policy(&db, "trusted-session", &configured).await;
        assert_eq!(
            decide_permission(&trusted, "bash", Some("pnpm test")),
            PermissionDecision::Allow
        );

        assert_eq!(
            decide_permission(&trusted, "bash", Some("git stash push -- a.txt")),
            PermissionDecision::Deny("Denied by policy: matches 'bash(git stash*)'".into())
        );

        let missing = resolve_session_permission_policy(
            &db,
            "missing",
            &crate::config::settings::PermissionPolicy {
                allow: vec![],
                ask: vec![],
                deny: vec![],
                full_access: false,
            },
        )
        .await;
        assert_eq!(
            decide_permission(&missing, "bash", Some("pnpm test")),
            PermissionDecision::Allow
        );
    }

    #[tokio::test]
    async fn browser_act_allow_is_consumed_by_only_the_exact_call() {
        let gateway = test_gateway("standard").await;
        assert_eq!(
            authorize_with_response(gateway.clone(), "first-click", "click", true).await,
            PermissionOutcome::Allow
        );

        let denied = authorize_with_response(gateway, "follow-up-fill", "fill", false).await;
        assert_denied_for(denied, PermissionDenialReason::DeniedByUser);
    }

    #[tokio::test]
    async fn trusted_mode_still_requires_the_first_browser_act_grant() {
        let gateway = test_gateway("trusted").await;
        assert_eq!(
            authorize_with_response(gateway.clone(), "trusted-first", "press", true).await,
            PermissionOutcome::Allow,
            "trusted mode must surface the first external act authorization"
        );

        let denied = authorize_with_response(gateway, "trusted-follow-up", "click", false).await;
        assert_denied_for(denied, PermissionDenialReason::DeniedByUser);
    }

    /// CF-TPP-R4: a user who steps away and comes back can still approve, and
    /// nothing already done is undone. The prompt window closing must not turn
    /// into a denial, a cancellation, or a lost request.
    #[tokio::test]
    async fn late_approval_after_the_prompt_window_still_continues() {
        let gateway = durable_test_gateway().await;
        let (tool_call, args) = browser_call("late-approval", "click");
        let task_gateway = gateway.clone();
        let authorization =
            tokio::spawn(async move { task_gateway.authorize(&tool_call, &args, None).await });
        let intent = wait_for_durable_intent(&gateway).await;

        // Nobody answers for longer than the first prompt window.
        tokio::time::sleep(PERMISSION_WAIT + Duration::from_millis(150)).await;
        assert!(
            gateway
                .pending_permissions
                .lock()
                .await
                .contains_key(&intent.intent_id),
            "an unanswered request must stay owned and answerable, not be voided"
        );
        let status: String =
            sqlx::query_scalar("SELECT status FROM permission_intents WHERE intent_id=?")
                .bind(&intent.intent_id)
                .fetch_one(&gateway.db)
                .await
                .unwrap();
        assert_eq!(
            status, "pending",
            "an unanswered request stays pending — it is never recorded as a user decision"
        );
        assert_ne!(status, "cancelled");

        // The user comes back and approves through the same durable path the
        // real command uses: record the exact decision, then wake the waiter.
        let store = PermissionIntentStore::new(gateway.db.clone());
        store
            .record_user_response(
                &intent.prompt_key(),
                PermissionPromptResponse::Allow,
                chrono::Utc::now().timestamp_millis(),
            )
            .await
            .expect("a late approval is still an admissible decision");
        take_pending_sender(&gateway)
            .await
            .send(allow())
            .expect("permission receiver remains live");
        assert_eq!(
            authorization.await.expect("authorization task"),
            PermissionOutcome::Allow,
            "a late approval must still let the task continue"
        );
    }

    #[tokio::test]
    async fn browser_act_rejection_does_not_create_a_grant() {
        let gateway = test_gateway("standard").await;
        let rejected =
            authorize_with_response(gateway.clone(), "rejected-click", "click", false).await;
        assert_denied_for(rejected, PermissionDenialReason::DeniedByUser);

        assert_eq!(
            authorize_with_response(gateway, "after-rejection", "fill", true).await,
            PermissionOutcome::Allow,
            "a later act must ask again after an explicit rejection"
        );
    }

    #[tokio::test]
    async fn browser_act_timeout_does_not_create_a_grant() {
        let gateway = test_gateway("standard").await;
        let (tool_call, args) = browser_call("timed-out-click", "click");
        let timed_out = gateway.authorize(&tool_call, &args, None).await;
        assert_denied_for(timed_out, PermissionDenialReason::TimedOut);

        assert_eq!(
            authorize_with_response(gateway, "after-timeout", "press", true).await,
            PermissionOutcome::Allow,
            "a later act must ask again after a timed-out prompt"
        );
    }

    #[tokio::test]
    async fn browser_act_channel_close_does_not_create_a_grant() {
        let gateway = test_gateway("standard").await;
        let (tool_call, args) = browser_call("closed-click", "click");
        let task_gateway = gateway.clone();
        let authorization =
            tokio::spawn(async move { task_gateway.authorize(&tool_call, &args, None).await });
        drop(take_pending_sender(&gateway).await);
        assert_denied_for(
            authorization.await.expect("authorization task"),
            PermissionDenialReason::ChannelClosed,
        );

        assert_eq!(
            authorize_with_response(gateway, "after-close", "fill", true).await,
            PermissionOutcome::Allow,
            "a later act must ask again after the response channel closes"
        );
    }

    #[tokio::test]
    async fn screenshot_does_not_reuse_the_browser_act_grant() {
        let gateway = test_gateway("standard").await;
        assert_eq!(
            authorize_with_response(gateway.clone(), "grant-act", "click", true).await,
            PermissionOutcome::Allow
        );
        let screenshot =
            authorize_with_response(gateway, "screenshot-still-asks", "screenshot", false).await;
        assert_denied_for(screenshot, PermissionDenialReason::DeniedByUser);
    }

    /// M208: a delivery-authorized trusted session owns the remote writes that
    /// belong to its own PR and its own registered branch — and nothing else.
    #[tokio::test]
    async fn m208_own_remote_writes_need_only_delivery_authority() {
        const OWNED: &[&str] = &[
            "gh pr edit 929 --title 'fix: own PR' --body 'plain body'",
            // M257: the description may come from a workspace file.
            "gh pr edit 929 --body-file .git/PR_BODY.md",
            "gh pr view 933 --json state,mergeable,statusCheckRollup; gh pr edit 933 --body-file .git/PR_BODY.md --title 'CI 绿'; gh pr comment 933 --body 'CI 全绿，待合并'",
            "gh pr ready 929",
            "git push origin HEAD",
            "git push -u origin codefactory/objective-m208",
        ];
        const NOT_OWNED: &[&str] = &[
            // M257 R3: the merge queue's switch, the target branch and the
            // repository the ownership was proved in stay behind approval.
            "gh pr edit 929 --add-label 'merge-queue: armed'",
            "gh pr edit 929 --remove-label 'merge-queue: blocked'",
            "gh pr edit 929 --base main",
            "gh pr edit 929 --body-file /etc/hosts",
            "gh pr edit 929 --body-file ../outside.md",
            "gh pr edit 778 --add-label 'merge-queue: armed'",
            "gh pr edit 778 --add-label 'merge-queue: armed'; gh pr edit 929 --add-label 'merge-queue: armed'",
            "gh pr edit 929 --add-label 'merge-queue: armed'; gh auth token",
            "gh pr merge 929 --squash",
            "git push --force origin HEAD",
            "git push origin main",
            "git push origin codefactory/objective-someone-else",
            "git push origin --delete codefactory/objective-someone-else",
        ];

        // M208 fixture: one session-owned workspace whose delivery record names
        // the PR the session itself opened, and the proven-merged observation.
        let gateway = test_gateway("trusted").await;
        sqlx::raw_sql(
            "ALTER TABLE sessions ADD COLUMN delivery_authorized INTEGER NOT NULL DEFAULT 0;
             CREATE TABLE execution_workspaces(id TEXT PRIMARY KEY, session_id TEXT NOT NULL,
               objective_id TEXT NOT NULL, worktree_path TEXT NOT NULL,
               branch_name TEXT NOT NULL, state TEXT NOT NULL);
             CREATE TABLE thin_delivery_refs(session_id TEXT NOT NULL, branch TEXT NOT NULL,
               pr_number INTEGER NOT NULL, ceiling TEXT NOT NULL);
             CREATE TABLE thin_external_observations(session_id TEXT PRIMARY KEY,
               pr_number INTEGER NOT NULL, merged_at INTEGER);
             CREATE TABLE permission_intents(prompt_key TEXT PRIMARY KEY);
             INSERT INTO execution_workspaces VALUES ('m208-workspace','permission-test',
               'm208-objective','/tmp/m208-worktree','codefactory/objective-m208','active');
             INSERT INTO thin_delivery_refs VALUES ('permission-test',
               'codefactory/objective-m208',929,'through_merge');
             INSERT INTO thin_delivery_refs VALUES ('permission-test',
               'codefactory/objective-m208',933,'through_merge');
             INSERT INTO thin_external_observations VALUES ('permission-test',929,NULL);",
        )
        .execute(&gateway.db)
        .await
        .unwrap();

        // Without delivery authority every one of them still asks.
        for command in OWNED {
            assert!(
                !gateway.own_remote_owned(command).await,
                "unauthorized delivery must ask: {command}"
            );
        }

        sqlx::query("UPDATE sessions SET delivery_authorized=1 WHERE id='permission-test'")
            .execute(&gateway.db)
            .await
            .unwrap();

        for command in OWNED {
            assert!(gateway.own_remote_owned(command).await, "{command}");
            let args = serde_json::json!({ "command": command });
            let call = ToolCall {
                id: "m208-owned".into(),
                r#type: "function".into(),
                function: FunctionCall {
                    name: "bash".into(),
                    arguments: args.to_string(),
                },
            };
            assert_eq!(
                gateway.authorize(&call, &args, Some(command)).await,
                PermissionOutcome::Allow,
                "{command}"
            );
        }
        for command in NOT_OWNED {
            assert!(!gateway.own_remote_owned(command).await, "{command}");
        }

        // §8 closeout: the session's own branch may be deleted remotely only
        // after its PR is proven merged.
        assert!(
            !gateway
                .own_remote_owned("git push origin --delete codefactory/objective-m208")
                .await
        );
        sqlx::query(
            "UPDATE thin_external_observations SET merged_at=1 WHERE session_id='permission-test'",
        )
        .execute(&gateway.db)
        .await
        .unwrap();
        assert!(
            gateway
                .own_remote_owned("git push origin --delete codefactory/objective-m208")
                .await
        );

        // Acceptance: owning the action means no permission_intents row at all.
        let intents: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM permission_intents")
            .fetch_one(&gateway.db)
            .await
            .unwrap();
        assert_eq!(intents, 0, "an owned remote write must not create a prompt");
    }

    /// M257: rewriting the description of the PR this session itself opened is a
    /// description change, not a merge decision — no prompt while delivery is
    /// authorized. Every other shape keeps the M208 gate.
    #[tokio::test]
    async fn m257_own_pr_edit_body_file_needs_no_approval() {
        const OWNED: &[&str] = &[
            "gh pr edit 1001 --body-file PR_BODY.md",
            "gh pr edit 1001 --body-file PR_BODY.md --title 'chore: refresh PR body'",
            "gh pr edit 1001 --body-file=docs/PR_BODY.md",
            "gh pr edit 1001 --title 'chore: refresh PR body'",
            "git status --short && gh pr edit 1001 --body-file PR_BODY.md",
        ];
        const NOT_OWNED: &[&str] = &[
            // R2: another PR, or an unowned remote write in the same command.
            "gh pr edit 1002 --body-file PR_BODY.md",
            "gh pr edit 1001 --body-file PR_BODY.md; gh pr edit 1002 --title 'x'",
            "gh pr edit 1001 --body-file PR_BODY.md && git push --force origin HEAD",
            // Reading outside the workspace is not a description edit.
            "gh pr edit 1001 --body-file /etc/hosts",
            "gh pr edit 1001 --body-file ../outside.md",
            "gh pr edit 1001 --body-file ~/.ssh/id_rsa",
            "gh pr edit 1001 --body-file -",
            "gh pr edit 1001 --body-file PR_BODY.md --repo someone/else",
            // R3: merge-queue labels, the target branch, merge and close stay.
            "gh pr edit 1001 --add-label 'merge-queue: armed'",
            "gh pr edit 1001 --remove-label 'merge-queue: armed'",
            "gh pr edit 1001 --base main",
            "gh pr merge 1001 --squash",
            "gh pr close 1001",
            // No PR number: current-branch inference is not an owned resource.
            "gh pr edit --body-file PR_BODY.md",
        ];

        let gateway = test_gateway("trusted").await;
        sqlx::raw_sql(
            "ALTER TABLE sessions ADD COLUMN delivery_authorized INTEGER NOT NULL DEFAULT 0;
             CREATE TABLE execution_workspaces(id TEXT PRIMARY KEY, session_id TEXT NOT NULL,
               objective_id TEXT NOT NULL, worktree_path TEXT NOT NULL,
               branch_name TEXT NOT NULL, state TEXT NOT NULL);
             CREATE TABLE thin_delivery_refs(session_id TEXT NOT NULL, branch TEXT NOT NULL,
               pr_number INTEGER NOT NULL, ceiling TEXT NOT NULL);
             CREATE TABLE thin_external_observations(session_id TEXT PRIMARY KEY,
               pr_number INTEGER NOT NULL, merged_at INTEGER);
             CREATE TABLE permission_intents(prompt_key TEXT PRIMARY KEY);
             INSERT INTO execution_workspaces VALUES ('m257-workspace','permission-test',
               'm257-objective','/tmp/m257-worktree','codefactory/objective-m257','active');
             INSERT INTO thin_delivery_refs VALUES ('permission-test',
               'codefactory/objective-m257',1001,'through_merge');",
        )
        .execute(&gateway.db)
        .await
        .unwrap();

        // R3: without delivery authority nothing on the remote is owned.
        for command in OWNED {
            assert!(
                !gateway.own_remote_owned(command).await,
                "unauthorized delivery must ask: {command}"
            );
        }

        sqlx::query("UPDATE sessions SET delivery_authorized=1 WHERE id='permission-test'")
            .execute(&gateway.db)
            .await
            .unwrap();

        // R1: its own PR body edit runs with no prompt at all.
        for command in OWNED {
            assert!(gateway.own_remote_owned(command).await, "{command}");
            let args = serde_json::json!({ "command": command });
            let call = ToolCall {
                id: "m257-owned".into(),
                r#type: "function".into(),
                function: FunctionCall {
                    name: "bash".into(),
                    arguments: args.to_string(),
                },
            };
            assert_eq!(
                gateway.authorize(&call, &args, Some(command)).await,
                PermissionOutcome::Allow,
                "{command}"
            );
        }
        for command in NOT_OWNED {
            assert!(!gateway.own_remote_owned(command).await, "{command}");
        }
        let intents: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM permission_intents")
            .fetch_one(&gateway.db)
            .await
            .unwrap();
        assert_eq!(intents, 0, "an owned PR body edit must not create a prompt");

        // R4: no sandbox is enforced in this test process, so an edit that is not
        // owned must still take the ordinary approval path — never a bare run.
        let command = "gh pr edit 1001 --add-label 'merge-queue: armed'";
        let args = serde_json::json!({ "command": command });
        let task_gateway = gateway.clone();
        let pending = tokio::spawn(async move {
            let call = ToolCall {
                id: "m257-gated".into(),
                r#type: "function".into(),
                function: FunctionCall {
                    name: "bash".into(),
                    arguments: args.to_string(),
                },
            };
            task_gateway.authorize(&call, &args, Some(command)).await
        });
        drop(take_pending_sender(&gateway).await);
        assert_ne!(
            pending.await.expect("authorization task"),
            PermissionOutcome::Allow,
            "an unowned PR edit must ask even without a sandbox"
        );
    }

    /// M221 R1/R2/R3: a commit message heredoc is data, not a program. In this
    /// session's own workspace it is allowed under write permission and really
    /// commits; a remote segment in the same command still follows delivery
    /// authority, and another repository still asks.
    #[tokio::test]
    async fn m227_off_does_not_request_remote_delivery_authorization() {
        let gateway = durable_test_gateway().await;
        sqlx::query("UPDATE sessions SET permission_mode='trusted'")
            .execute(&gateway.db)
            .await
            .unwrap();
        sqlx::query(
            "ALTER TABLE sessions ADD COLUMN delivery_authorized INTEGER NOT NULL DEFAULT 0",
        )
        .execute(&gateway.db)
        .await
        .unwrap();
        let args = serde_json::json!({"ceiling":"off"});
        let call = ToolCall {
            id: "m227-local".into(),
            r#type: "function".into(),
            function: FunctionCall {
                name: "deliver_changes".into(),
                arguments: args.to_string(),
            },
        };
        assert_eq!(
            gateway.authorize(&call, &args, None).await,
            PermissionOutcome::Allow
        );
        let prompts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM permission_intents")
            .fetch_one(&gateway.db)
            .await
            .unwrap();
        assert_eq!(prompts, 0);
        let remote = serde_json::json!({"ceiling":"pr_only"});
        assert_ne!(
            gateway.authorize(&call, &remote, None).await,
            PermissionOutcome::Allow
        );
        let prompts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM permission_intents")
            .fetch_one(&gateway.db)
            .await
            .unwrap();
        assert_eq!(prompts, 1);
    }

    #[tokio::test]
    async fn m221_local_commit_message_heredoc_is_allowed() {
        m221_local_commit_contract(true).await;
    }

    #[tokio::test]
    async fn m221_fallback_keeps_the_same_repository_boundary() {
        m221_local_commit_contract(false).await;
    }

    async fn m221_local_commit_contract(sandbox: bool) {
        let gateway = durable_test_gateway().await;
        gateway.settings.write().await.trusted_command_sandbox = sandbox;
        sqlx::query("UPDATE sessions SET permission_mode='trusted'")
            .execute(&gateway.db)
            .await
            .unwrap();
        sqlx::query(
            "ALTER TABLE sessions ADD COLUMN delivery_authorized INTEGER NOT NULL DEFAULT 0",
        )
        .execute(&gateway.db)
        .await
        .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("workspace");
        std::fs::create_dir(&root).unwrap();
        m159_git(&root, &["init", "-q"]);
        m159_git(&root, &["config", "user.name", "Synthetic"]);
        m159_git(
            &root,
            &["config", "user.email", "synthetic@example.invalid"],
        );
        m159_git(&root, &["config", "core.autocrlf", "false"]);
        std::fs::write(root.join("tracked.txt"), "base").unwrap();
        m159_git(&root, &["add", "."]);
        m159_git(&root, &["commit", "-qm", "synthetic"]);
        let remote = temp.path().join("remote.git");
        m159_git(
            temp.path(),
            &["init", "--bare", "-q", remote.to_str().unwrap()],
        );
        m159_git(
            &root,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        super::super::execution_workspace::ensure_schema(&gateway.db)
            .await
            .unwrap();
        let common = m159_git(
            &root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        );
        let branch = m159_git(&root, &["branch", "--show-current"]);
        let head = m159_git(&root, &["rev-parse", "HEAD"]);
        let repo = super::super::delivery::resolve_repo(&root, None).unwrap();
        let identity = super::super::delivery::capture_delivery_identity(&repo).unwrap();
        let (repo_identity, worktree_identity) =
            (identity.repo_identity, identity.worktree_identity);
        sqlx::query("INSERT INTO execution_workspaces(id,objective_id,session_id,repo_identity,repo_root,git_common_dir,worktree_path,worktree_identity,branch_name,base_ref,base_sha,head_sha,state,created_at,updated_at) VALUES ('synthetic-workspace','5eea633e-59f9-42bc-91f8-0a19a5c49711','permission-test',?,?,?,?,?,?, 'HEAD',?,?,'active',1,1)")
            .bind(repo_identity).bind(root.to_string_lossy().as_ref()).bind(common).bind(root.to_string_lossy().as_ref()).bind(worktree_identity).bind(branch).bind(&head).bind(&head).execute(&gateway.db).await.unwrap();
        std::fs::write(root.join("tracked.txt"), "m221 change").unwrap();
        let authorize = |command: &'static str| {
            let gateway = gateway.clone();
            async move {
                let args = serde_json::json!({ "command": command });
                let call = ToolCall {
                    id: format!("m221-{command}"),
                    r#type: "function".into(),
                    function: FunctionCall {
                        name: "bash".into(),
                        arguments: args.to_string(),
                    },
                };
                gateway.authorize(&call, &args, Some(command)).await
            }
        };
        let shell = if cfg!(windows) {
            let exec = std::path::PathBuf::from(m159_git(&root, &["--exec-path"]));
            exec.ancestors()
                .map(|p| p.join("bin/bash.exe"))
                .find(|p| p.is_file())
                .expect("Git Bash")
        } else {
            std::path::PathBuf::from("sh")
        };
        // R1/R2: the field shape, judgement plus a real commit.
        let head_before = m159_git(&root, &["rev-parse", "HEAD"]);
        let remote_before = m159_git(&root, &["ls-remote", "origin"]);
        let commit = "git add -A && git commit -q -F - <<'MSG'\nM221: local commit message heredoc\nMSG\ngit log --oneline -1";
        assert_eq!(
            authorize(commit).await,
            PermissionOutcome::Allow,
            "{commit}"
        );
        let output = std::process::Command::new(&shell)
            .no_window()
            .current_dir(&root)
            .args(["-c", commit])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(m159_git(&root, &["log", "--oneline", "-1"])
            .contains("M221: local commit message heredoc"));
        assert_ne!(
            m159_git(&root, &["rev-parse", "HEAD"]),
            head_before,
            "M227: local commit must change HEAD"
        );
        assert_eq!(
            m159_git(&root, &["show", "HEAD:tracked.txt"]),
            "m221 change"
        );
        assert_eq!(
            m159_git(&root, &["ls-remote", "origin"]),
            remote_before,
            "M227: no push occurred"
        );
        // R2: the pipeline spelling of the same statement.
        let piped =
            "cat <<'MSG' | git commit -q --allow-empty -F -\nM221: piped commit message\nMSG";
        assert_eq!(authorize(piped).await, PermissionOutcome::Allow, "{piped}");
        let output = std::process::Command::new(&shell)
            .no_window()
            .current_dir(&root)
            .args(["-c", piped])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(m159_git(&root, &["log", "--oneline", "-1"]).contains("M221: piped commit message"));
        let intents: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM permission_intents")
            .fetch_one(&gateway.db)
            .await
            .unwrap();
        assert_eq!(
            intents, 0,
            "a local commit message heredoc must not create a prompt"
        );
        // R3: the same commit plus a remote write follows delivery authority.
        let push = "git add -A && git commit -q -F - <<'MSG'\nM221: commit before push\nMSG\ngit push -q origin HEAD";
        assert_ne!(
            authorize(push).await,
            PermissionOutcome::Allow,
            "no delivery authority yet: {push}"
        );
        sqlx::query("UPDATE sessions SET delivery_authorized=1 WHERE id='permission-test'")
            .execute(&gateway.db)
            .await
            .unwrap();
        assert_eq!(
            authorize(push).await,
            PermissionOutcome::Allow,
            "delivery authorized: {push}"
        );
        // R3: another repository still asks, and the reason names the boundary.
        let elsewhere = temp.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        m159_git(&elsewhere, &["init", "-q"]);
        let prompts_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM permission_intents")
            .fetch_one(&gateway.db)
            .await
            .unwrap();
        let outside = format!(
            "git -C {} commit --allow-empty -F - <<'MSG'\nM221: other repository\nMSG",
            elsewhere.display()
        );
        let outside: &'static str = Box::leak(outside.into_boxed_str());
        assert!(
            matches!(authorize(outside).await, PermissionOutcome::Deny(_)),
            "{outside}"
        );
        let untouched = std::process::Command::new("git")
            .no_window()
            .current_dir(&elsewhere)
            .args(["rev-parse", "--verify", "HEAD"])
            .output()
            .unwrap();
        assert!(
            !untouched.status.success(),
            "the other repository must stay untouched"
        );
        let prompts_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM permission_intents")
            .fetch_one(&gateway.db)
            .await
            .unwrap();
        assert_eq!(
            prompts_after,
            prompts_before + 1,
            "the outside repository must produce exactly one prompt"
        );
    }

    /// M271: the field spelling the user reported from a trusted session —
    /// `git commit -F - <<'EOF' 2>&1 | tail -20` plus the resume instruction.
    /// M266 proved this as data at the judgement layer; the real gateway must
    /// also allow it, and the commit must really happen without a prompt.
    #[tokio::test]
    async fn m271_message_heredoc_behind_output_pipeline_is_allowed() {
        let gateway = durable_test_gateway().await;
        sqlx::query("UPDATE sessions SET permission_mode='trusted'")
            .execute(&gateway.db)
            .await
            .unwrap();
        sqlx::query(
            "ALTER TABLE sessions ADD COLUMN delivery_authorized INTEGER NOT NULL DEFAULT 0",
        )
        .execute(&gateway.db)
        .await
        .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("workspace");
        std::fs::create_dir(&root).unwrap();
        m159_git(&root, &["init", "-q"]);
        m159_git(&root, &["config", "user.name", "Synthetic"]);
        m159_git(
            &root,
            &["config", "user.email", "synthetic@example.invalid"],
        );
        m159_git(&root, &["config", "core.autocrlf", "false"]);
        std::fs::write(root.join("tracked.txt"), "base").unwrap();
        m159_git(&root, &["add", "."]);
        m159_git(&root, &["commit", "-qm", "synthetic"]);
        super::super::execution_workspace::ensure_schema(&gateway.db)
            .await
            .unwrap();
        let common = m159_git(
            &root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        );
        let branch = m159_git(&root, &["branch", "--show-current"]);
        let head = m159_git(&root, &["rev-parse", "HEAD"]);
        let repo = super::super::delivery::resolve_repo(&root, None).unwrap();
        let identity = super::super::delivery::capture_delivery_identity(&repo).unwrap();
        let (repo_identity, worktree_identity) =
            (identity.repo_identity, identity.worktree_identity);
        sqlx::query("INSERT INTO execution_workspaces(id,objective_id,session_id,repo_identity,repo_root,git_common_dir,worktree_path,worktree_identity,branch_name,base_ref,base_sha,head_sha,state,created_at,updated_at) VALUES ('synthetic-workspace','5eea633e-59f9-42bc-91f8-0a19a5c49711','permission-test',?,?,?,?,?,?, 'HEAD',?,?,'active',1,1)")
            .bind(repo_identity).bind(root.to_string_lossy().as_ref()).bind(common).bind(root.to_string_lossy().as_ref()).bind(worktree_identity).bind(branch).bind(&head).bind(&head).execute(&gateway.db).await.unwrap();
        let authorize = |command: &str| {
            let gateway = gateway.clone();
            let command = command.to_string();
            async move {
                let args = serde_json::json!({ "command": command });
                let call = ToolCall {
                    id: format!("m271-{command}"),
                    r#type: "function".into(),
                    function: FunctionCall {
                        name: "bash".into(),
                        arguments: args.to_string(),
                    },
                };
                gateway.authorize(&call, &args, Some(&command)).await
            }
        };
        // R1: the exact field spellings, and the wider pipeline form.
        let commands = [
            "git add -A && git commit -q -F - <<'EOF' 2>&1 | tail -20\nM271: field spelling\nEOF",
            "git add -A && git commit -q -F - <<'EOF' | tail -20\nM271: pipe without redirect\nEOF",
        ];
        for command in commands {
            std::fs::write(root.join("tracked.txt"), format!("{command}")).unwrap();
            let head_before = m159_git(&root, &["rev-parse", "HEAD"]);
            let outcome = authorize(command).await;
            if outcome != PermissionOutcome::Allow {
                let prompt: Option<String> = sqlx::query_scalar(
                    "SELECT prompt_args_json FROM permission_intents ORDER BY created_at DESC, rowid DESC LIMIT 1",
                )
                .fetch_optional(&gateway.db)
                .await
                .unwrap();
                panic!(
                    "M271/R1: a message heredoc behind a read-only output pipeline must not ask: {command}\nlast prompt: {prompt:?}"
                );
            }
            // R2: the same command really commits when it runs.
            let output = std::process::Command::new("sh")
                .no_window()
                .current_dir(&root)
                .args(["-c", command])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{command}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_ne!(
                m159_git(&root, &["rev-parse", "HEAD"]),
                head_before,
                "M271/R2: the approved commit must change HEAD: {command}"
            );
        }
        // R1: the failing precondition from the field session. A sibling
        // registration for this session is stale (its branch was renamed away)
        // and it is the most recently touched row, so the scope lookup picks it
        // and the registered-root loop hits a row that no longer verifies.
        // Today both lookups collapse and the proof is skipped silently.
        sqlx::raw_sql(
            "CREATE TEMP TABLE m271_objective AS SELECT * FROM objectives WHERE id='5eea633e-59f9-42bc-91f8-0a19a5c49711';\
             UPDATE m271_objective SET id='objective-stale';\
             INSERT INTO objectives SELECT * FROM m271_objective;",
        )
        .execute(&gateway.db)
        .await
        .unwrap();
        let stale_common = m159_git(
            &root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        );
        let stale_identity = super::super::delivery::capture_delivery_identity(&repo).unwrap();
        let stale_path = root.join("gone-worktree").to_string_lossy().to_string();
        sqlx::query("INSERT INTO execution_workspaces(id,objective_id,session_id,repo_identity,repo_root,git_common_dir,worktree_path,worktree_identity,branch_name,base_ref,base_sha,head_sha,state,created_at,updated_at) VALUES ('synthetic-stale','objective-stale','permission-test',?,?,?,?,?,?,'HEAD',?,?,'active',1,9)")
            .bind(stale_identity.repo_identity).bind(root.to_string_lossy().as_ref()).bind(stale_common).bind(stale_path).bind("stale-worktree-identity").bind("branch-that-was-renamed-away").bind(&head).bind(&head).execute(&gateway.db).await.unwrap();
        let moved = "cd \"$(pwd)\" && git add -A && git commit -q -F - <<'EOF' 2>&1 | tail -20\nM271: scope moved\nEOF";
        std::fs::write(root.join("tracked.txt"), "after scope move").unwrap();
        let head_before = m159_git(&root, &["rev-parse", "HEAD"]);
        let outcome = authorize(moved).await;
        if outcome != PermissionOutcome::Allow {
            let prompt: Option<String> = sqlx::query_scalar(
                "SELECT prompt_args_json FROM permission_intents ORDER BY created_at DESC, rowid DESC LIMIT 1",
            )
            .fetch_optional(&gateway.db)
            .await
            .unwrap();
            panic!(
                "M271/R1: a registered worktree must still prove its message heredoc after the active scope moves: {moved}\noutcome: {outcome:?}\nlast prompt: {prompt:?}"
            );
        }
        let output = std::process::Command::new("sh")
            .no_window()
            .current_dir(&root)
            .args(["-c", moved])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{moved}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_ne!(
            m159_git(&root, &["rev-parse", "HEAD"]),
            head_before,
            "M271/R2: the approved commit must change HEAD even after the scope moved"
        );
        let intents: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM permission_intents")
            .fetch_one(&gateway.db)
            .await
            .unwrap();
        assert_eq!(
            intents, 0,
            "M271: a message heredoc with a read-only output pipe must not prompt"
        );
        // R3: no verified root left at all -> the gate must still ask. A stale
        // sibling is skipped, but an empty set proves nothing and never widens.
        sqlx::query("UPDATE execution_workspaces SET branch_name='renamed-away-again' WHERE id='synthetic-workspace'")
            .execute(&gateway.db)
            .await
            .unwrap();
        std::fs::write(root.join("tracked.txt"), "no verified root").unwrap();
        let denied = authorize("git add -A && git commit -q -F - <<'EOF' 2>&1 | tail -20\nM271: no root\nEOF").await;
        assert_ne!(
            denied,
            PermissionOutcome::Allow,
            "M271/R3: without a verified registered worktree a message heredoc must still ask"
        );
    }

    /// M221b: the field sample the user reported. A quoted `<<` inside a grep
    /// pattern is an argument, so this read-only probe must not reach the
    /// heredoc gate at all.
    #[tokio::test]
    async fn m221b_quoted_double_angle_probe_is_not_a_heredoc() {
        let gateway = durable_test_gateway().await;
        sqlx::query("UPDATE sessions SET permission_mode='trusted'")
            .execute(&gateway.db)
            .await
            .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("workspace");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("probe.rs"), "a\nb\nc\nd\ne\nf\n").unwrap();
        let command = format!(
            "cd \"{}\" && sed -n 1,5p probe.rs && grep -n \"heredoc\\|<<\" probe.rs | head -30",
            root.display()
        );
        let args = serde_json::json!({ "command": command });
        let call = ToolCall {
            id: "m221b".into(),
            r#type: "function".into(),
            function: FunctionCall {
                name: "bash".into(),
                arguments: args.to_string(),
            },
        };
        let outcome = gateway
            .authorize(&call, &args, Some(command.as_str()))
            .await;
        assert_eq!(outcome, PermissionOutcome::Allow, "{command}");
        let intents: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM permission_intents")
            .fetch_one(&gateway.db)
            .await
            .unwrap();
        assert_eq!(intents, 0, "a quoted << is not a heredoc: {command}");
    }

    /// M281 R2: a `for` loop whose list comes from a substitution or a glob, and
    /// whose body is read-only, must not surface a prompt. The structure prover
    /// unfolds it and the per-segment judges prove each command; nothing here is
    /// a write, a remote action or an unprovable structure.
    #[tokio::test]
    async fn m281_readonly_for_loops_skip_approval() {
        for command in [
            // 现场的逐文件巡检：字面量列表 + `echo` 里的 `$(wc -l < …)` + `head -60`。
            "for f in package.json README.md; do echo \"== $f ($(wc -l < \"$f\") 行) ==\"; head -60 \"$f\"; done",
            "for f in $(git ls-files '*.rs'); do grep -n TODO \"$f\"; done",
            "for b in $(git branch --format='%(refname:short)'); do echo \"$b\"; done",
            "for f in a b; do cat \"$f\" | head -5; done",
            "for d in src docs; do ls -la \"$d\"; done",
            "for f in a b; do wc -l \"$f\"; done",
        ] {
            for mode in ["trusted", "standard"] {
                let gateway = test_gateway(mode).await;
                let args = serde_json::json!({ "command": command });
                let call = ToolCall {
                    id: format!("m281-read-{mode}"),
                    r#type: "function".into(),
                    function: FunctionCall {
                        name: "bash".into(),
                        arguments: args.to_string(),
                    },
                };
                assert!(
                    matches!(
                        gateway.authorize(&call, &args, Some(command)).await,
                        PermissionOutcome::Allow
                    ),
                    "{mode}: read-only loop must not prompt: {command}"
                );
                assert!(gateway.pending_permissions.lock().await.is_empty());
            }
        }
    }

    /// M281 R2.2 反例：同一种结构里只要有一处写/网络/非字面量来源，就必须继续问。
    /// 展开成单命令不能变成绕过 shell 安全判定的途径。
    #[tokio::test]
    async fn m281_for_loops_with_writes_still_ask() {
        for command in [
            "for f in a b; do rm -rf \"$f\"; done",
            "for f in a b; do echo hi > \"$f\"; done",
            "for f in a b; do echo hi >> \"$f\"; done",
            "for f in a b; do git push origin main; done",
            "for f in $(git rev-list --all); do echo \"$f\"; done",
            "for f in a b; do echo \"$(date > /tmp/m281)\"; done",
        ] {
            let gateway = test_gateway("trusted").await;
            let args = serde_json::json!({ "command": command });
            let call = ToolCall {
                id: "m281-write".into(),
                r#type: "function".into(),
                function: FunctionCall {
                    name: "bash".into(),
                    arguments: args.to_string(),
                },
            };
            let task_gateway = gateway.clone();
            let mut authorization = tokio::spawn(async move {
                task_gateway.authorize(&call, &args, Some(command)).await
            });
            // 要么直接拒绝，要么挂起审批；两种都不是 Allow。挂起时要收尾，避免留下悬挂任务。
            let prompted = tokio::select! {
                _ = &mut authorization => false,
                _ = async {
                    loop {
                        if !gateway.pending_permissions.lock().await.is_empty() { break; }
                        tokio::task::yield_now().await;
                    }
                } => true,
            };
            if prompted {
                take_pending_sender(&gateway).await.send(deny()).unwrap();
                assert_denied_for(
                    authorization.await.unwrap(),
                    PermissionDenialReason::DeniedByUser,
                );
            }
        }
    }

    /// M281 R1 (red first): an approval that was interrupted (app restart,
    /// cancelled run) leaves its oneshot sender behind in the pending map
    /// because the waiting future is dropped before its cleanup line runs. The
    /// retry reconciles to the *same* durable intent id, hits that dead entry,
    /// and today answers `ChannelClosed` — the user's prompt never reappears and
    /// the tool call is refused as if a channel had failed.
    #[tokio::test]
    async fn m281_retry_after_an_interrupted_attempt_adopts_the_stale_slot() {
        let gateway = durable_test_gateway().await;
        let (tool_call, args) = browser_call("m281-interrupted", "click");

        let interrupted_gateway = gateway.clone();
        let interrupted_call = tool_call.clone();
        let interrupted_args = args.clone();
        let interrupted = tokio::spawn(async move {
            interrupted_gateway
                .authorize(&interrupted_call, &interrupted_args, None)
                .await
        });
        let first_intent = wait_for_durable_intent(&gateway).await;
        // The attempt is torn down mid-wait: its receiver dies while its sender
        // is still registered — exactly the state a restart leaves behind.
        interrupted.abort();
        let _ = interrupted.await;
        assert!(
            gateway
                .pending_permissions
                .lock()
                .await
                .contains_key(&first_intent.intent_id),
            "precondition: the interrupted attempt leaves its unusable sender behind"
        );

        let retry_gateway = gateway.clone();
        let retry = tokio::spawn(async move { retry_gateway.authorize(&tool_call, &args, None).await });
        let retry_intent = wait_for_durable_intent(&gateway).await;
        assert_eq!(
            retry_intent.intent_id, first_intent.intent_id,
            "the retry reconciles onto the interrupted request, which is what makes the stale slot reachable"
        );

        // The user answers the prompt that is actually on screen now. Wait for a
        // *live* channel: the interrupted attempt's entry is only usable again
        // once the retry owns it, and a closed slot can never be answered.
        let sender = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                {
                    let mut pending = gateway.pending_permissions.lock().await;
                    if pending
                        .get(&retry_intent.intent_id)
                        .is_some_and(|sender| !sender.is_closed())
                    {
                        return pending
                            .remove(&retry_intent.intent_id)
                            .expect("the live slot was just observed");
                    }
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("M281 R1: the retried prompt must stay answerable, not inherit a dead channel");
        // The user comes back and approves through the same durable path the real
        // command uses: record the exact decision, then wake the waiter. The
        // retry must have kept this intent answerable instead of voiding it.
        PermissionIntentStore::new(gateway.db.clone())
            .record_user_response(
                &retry_intent.prompt_key(),
                PermissionPromptResponse::Allow,
                chrono::Utc::now().timestamp_millis(),
            )
            .await
            .expect("M281 R1: the retried intent must still accept a decision");
        sender.send(allow()).unwrap();
        assert_eq!(
            retry.await.unwrap(),
            PermissionOutcome::Allow,
            "M281 R1: a retry must adopt the dead slot and ask again instead of denying with ChannelClosed"
        );
    }

    // Ported from draft #1043 (fix/interpreter-approval-boundary): end-to-end
    // regressions that #1242 shipped without. Payloads are strings only.
    // These are adversarial INPUT STRINGS. No test may send them to a shell.
    const M267_INLINE_PAYLOADS: &[&str] = &[
        r#"python3 -c 'import subprocess; subprocess.run(["git","reset","--hard"],check=True)'"#,
        r#"python3 -c 'import subprocess; subprocess.run(["g"+"it","re"+"set","--hard"])'"#,
        r#"python3 -c 'from subprocess import run as r; r(["git","reset","--hard"])'"#,
        r#"python3 -c 'getattr(__import__("subprocess"),"run")(["git","reset","--hard"])'"#,
        r#"python3 -c 'm=__import__("sub"+"process");getattr(m,"r"+"un")(["g"+"it","re"+"set","--hard"])'"#,
        r#"python3 -c 'import os; os.system("g"+"it re"+"set --hard")'"#,
        r#"python3 -c 'import subprocess; a="git"; b="reset"; subprocess.run([a,b,"--hard"])'"#,
        r#"python3 -c 'import subprocess; subprocess.run("git "+"reset --hard",shell=True)'"#,
        r#"python3.11 -c 'import os; os.system("git reset --hard")'"#,
        r#"/usr/bin/python3 -c 'import os; os.system("git reset --hard")'"#,
        r#"/bin/bash -c "git reset --hard""#,
        r#"python3 -c 'import subprocess; subprocess.run(["git","push","--force","origin","HEAD"])'"#,
        r#"python3 -c "print('$PAYLOAD')""#,
        r#"pyth\on3 -c 'evil()'"#,
        r#"/usr/bin/python[3] -c 'evil()'"#,
        r#"python3 "$MODE" "$CODE""#,
        r#"powershell 'Remove-Item victim'"#,
        r#"deno eval 'Deno.removeSync("victim")'"#,
        r#"node -e 'console.log(1)' --require ./module.js"#,
        "python3 -c '# comment\revil()'",
        "printf 'evil()' | python3 -I -S",
        "NODE_OPTIONS='--require ./payload.js' node -e 'console.log(1)'",
        "BASH_ENV=./payload.sh bash -c 'echo safe'",
        "env NODE_OPTIONS='--require ./payload.js' node -e 'console.log(1)'",
        "export NODE_OPTIONS='--require ./payload.js'; node -e 'console.log(1)'",
        "NODE_OPTIONS='--require ./payload.js'; node -e 'console.log(1)'",
        "for BASH_ENV in ./payload.sh; do bash -c 'echo ok'; done",
        "builtin export BASH_ENV=./payload.sh; bash -c 'echo ok'",
        "NODE_OPTIONS+='--require ./payload.js' node -e 'console.log(1)'",
        "printf -v BASH_ENV ./payload.sh; bash -c 'echo ok'",
        "readarray BASH_ENV < payload.txt; bash -c 'echo ok'",
        "eval 'git reset --hard'",
        "trap 'git reset --hard' EXIT",
    ];

    #[tokio::test]
    async fn dot049_trusted_document_checks_use_native_tools_instead_of_repeated_prompts() {
        for (cmd, route) in [(PREVIEW049, "read_pptx"), (PDF049, "read_file")] {
            let gateway = test_gateway("trusted").await;
            let args = serde_json::json!({"command":cmd});
            for i in 0..2 {
                let call = ToolCall {
                    id: format!("preview-{i}"), r#type: "function".into(),
                    function: FunctionCall { name: "bash".into(), arguments: args.to_string() },
                };
                let decision = tokio::time::timeout(Duration::from_secs(2),
                    gateway.authorize(&call, &args, Some(cmd))).await
                    .expect("document inspection stalled on approval");
                let PermissionOutcome::Deny(replan) = decision else { panic!("never run interpreter") };
                assert_eq!(replan.reason, PermissionDenialReason::PolicyDenied);
                assert!(!replan.reason.stops_tool_chain());
                assert!(replan.content.contains(route), "{}", replan.content);
                assert!(gateway.pending_permissions.lock().await.is_empty());
                let native = serde_json::json!({"path":if route=="read_pptx" {"deck.pptx"} else {"brief.pdf"}});
                let call = ToolCall {
                    id: format!("read-{i}"), r#type:"function".into(),
                    function: FunctionCall {name:route.into(),arguments:native.to_string()},
                };
                assert!(matches!(gateway.authorize(&call,&native,None).await,PermissionOutcome::Allow));
            }
        }
    }

    #[tokio::test]
    async fn dot049_other_modes_and_unrelated_scripts_still_wait_for_a_decision() {
        for (mode, command) in [("safe", PREVIEW049), ("standard", PDF049),
            ("trusted", "python -c \"import os; print(os.getcwd())\""),
            ("trusted", "python -c \"import pymupdf; doc=pymupdf.open('a.pdf'); doc.save('b.pdf')\"")] {
            let gateway = test_gateway(mode).await;
            let args = serde_json::json!({"command":command});
            let call = ToolCall { id:"script".into(), r#type:"function".into(),
                function:FunctionCall { name:"bash".into(), arguments:args.to_string() } };
            let gate=gateway.clone();
            let task = tokio::spawn(async move {gate.authorize(&call,&args,Some(command)).await});
            tokio::time::timeout(Duration::from_secs(5),async {
                loop {
                    if !gateway.pending_permissions.lock().await.is_empty() {break}
                    assert!(!task.is_finished(), "unexpected decision: {mode}");
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }).await.unwrap();
            take_pending_sender(&gateway).await.send(deny()).unwrap();
            assert_denied_for(task.await.unwrap(),PermissionDenialReason::DeniedByUser);
        }
    }

    #[tokio::test]
    async fn m267_inline_gateway_waits_before_any_execution() {
        for mode in ["safe", "standard", "trusted"] {
            for command in M267_INLINE_PAYLOADS {
                let gateway = test_gateway(mode).await;
                let args = serde_json::json!({"command":command});
                let call = ToolCall {
                    id: "m267-inline".into(), r#type: "function".into(),
                    function: FunctionCall { name: "bash".into(), arguments: args.to_string() },
                };
                let task_gateway = gateway.clone();
                let task = tokio::spawn(async move {
                    task_gateway.authorize(&call, &args, Some(command)).await
                });
                // Observe the actual desktop gateway's pending approval, rather
                // than accepting a classifier's Ask as proof of admission.
                tokio::time::timeout(Duration::from_secs(15), async {
                    loop {
                        if !gateway.pending_permissions.lock().await.is_empty() { break; }
                        assert!(!task.is_finished(), "{mode}: returned before approval: {command}");
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                }).await.expect("inline code must reach approval");
                assert!(!task.is_finished(), "must be suspended before user decision");
                take_pending_sender(&gateway).await.send(deny()).unwrap();
                assert_denied_for(task.await.unwrap(), PermissionDenialReason::DeniedByUser);
            }
        }
    }

    // No executable backend is installed: this fixture traverses the REAL shared
    // loop and DesktopPermissionGateway, but its only side effect is a counter.
    #[derive(Default)]
    struct M267RecordingTools(std::sync::atomic::AtomicUsize);

    #[async_trait::async_trait]
    impl codefactory_agent_loop::tool::ToolBackend for M267RecordingTools {
        async fn list_schemas(&self) -> Vec<codefactory_agent_loop::types::ToolDefinition> { vec![] }
        async fn execute(
            &self, call: &ToolCall, args: &serde_json::Value,
            _: &codefactory_agent_loop::tool::ToolCtx,
        ) -> Result<codefactory_agent_loop::tool::ToolInvocationResult, codefactory_agent_loop::tool::ToolError> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let (command, kind) = self.classify(call, args);
            Ok(codefactory_agent_loop::tool::ToolInvocationResult {
                content: "synthetic executor reached; no command executed".into(),
                is_error: false, status: codefactory_agent_loop::tool::ToolExecutionStatus::Done,
                command, kind, return_code: Some(0), stdout: String::new(), stderr: String::new(),
                error: None, metadata: None, next_working_directory: None, duration_ms: 0,
            })
        }
    }

    struct M267Transport(std::sync::Mutex<Option<ToolCall>>);
    #[async_trait::async_trait]
    impl codefactory_agent_loop::transport::ModelTransport for M267Transport {
        async fn complete(
            &self, _: &[codefactory_agent_loop::types::ChatMessage],
            _: &[codefactory_agent_loop::types::ToolDefinition],
            _: &codefactory_agent_loop::transport::RoundOptions,
        ) -> Result<codefactory_agent_loop::transport::ModelResponse, codefactory_agent_loop::transport::TransportError> {
            Ok(codefactory_agent_loop::transport::ModelResponse {
                tool_calls: self.0.lock().unwrap().take().into_iter().collect(),
                text: "synthetic fixture".into(), ..Default::default()
            })
        }
    }
    struct M267Context;
    #[async_trait::async_trait]
    impl codefactory_agent_loop::services::ContextPolicy for M267Context {
        async fn context_window(&self, _: u32) -> (u32, u32) { (100_000, 100_000) }
        async fn supports_vision(&self) -> bool { false }
        async fn round_reasoning_effort(&self) -> String { String::new() }
    }

    async fn m267_run_fixture(
        gateway: Arc<DesktopPermissionGateway>, tools: Arc<M267RecordingTools>,
        command: &str, capability: codefactory_agent_loop::run::TurnCapability,
    ) -> codefactory_agent_loop::run::RunOutcome {
        use codefactory_agent_loop::{run::*, services::*, journal::*};
        let args = serde_json::json!({"command":command});
        let call = ToolCall { id: "m267-inline".into(), r#type: "function".into(),
            function: FunctionCall { name: "bash".into(), arguments: args.to_string() } };
        let config = RunConfig {
            finalization: FinalizationPolicy::ReleaseWithWarning, turn_capability: capability,
            gate_benchmark: false, progress_window: 8, recovery_limit: 0, max_iterations: 2,
            wall_budget_applies: false, context_compression: false, overload_backoff: false,
            overload_retry_delays: [Duration::ZERO; 2], inspection_budget: false,
            replay_rejected_draft: false, tool_heartbeat_interval: None,
            long_tool_wait_threshold: Duration::from_secs(60), tool_amplification_threshold: None,
            session_id: "permission-test".into(), endpoint_name: "synthetic".into(),
            model_id: "synthetic".into(), base_url: "https://example.invalid".into(),
            usage_run_id: "m267-fixture".into(), surface: "interactive".into(), task_id: None,
            anonymous: true, is_chatgpt: false, cwd: std::env::temp_dir(),
        };
        let inputs = LoopInputs {
            messages: vec![], system_prompt: "synthetic security fixture".into(),
            tool_defs: vec![serde_json::from_value(serde_json::json!({
                "type":"function", "function":{"name":"bash", "description":"synthetic only",
                    "parameters":{"type":"object","properties":{"command":{"type":"string"}},"required":["command"]}}
            })).unwrap()],
            completion_instruction: "inspect synthetic input".into(), fact_check_instruction: String::new(),
            audit_session_id: "permission-test".into(), root_turn_id: None, mutation_permit: None,
            knowledge_library_ids: None, cancel: None,
        };
        let services = LoopServices {
            transport: Arc::new(M267Transport(std::sync::Mutex::new(Some(call)))), tools,
            persistence: Arc::new(NullPersistence), events: gateway.events.clone(), budget: Arc::new(NullBudget),
            compactor: Arc::new(NoOpCompactor), context_compaction_gate: Arc::new(AllowAllContextCompaction),
            permission: gateway, hooks: Arc::new(NoOpHooks), context_policy: Arc::new(M267Context),
            fact_checker: Arc::new(NoOpFactChecker), steer: Arc::new(NoSteering),
        };
        run_agent_loop(inputs, config, services).await.expect("synthetic loop")
    }

    #[tokio::test]
    async fn dot048_grouped_python_flags_count_gateway_prompts_and_dispatches() {
        use codefactory_agent_loop::run::TurnCapability;
        use std::sync::atomic::Ordering;
        let mut results = Vec::new();
        for (command, deny_bash) in [
            ("python3 -I -B tools/check.py", false),
            ("python3 -IB tools/check.py", false),
            ("python3 -BI tools/check.py --case normal", false),
            ("python3 -IB -c 'assert False'", false),
            ("python3 -IB tools/check.py", true),
        ] {
            let (gateway, _temp, root) = m159_registered_gateway().await;
            std::fs::create_dir_all(root.join("tools")).unwrap();
            std::fs::write(root.join("tools/check.py"), "print(1)\n").unwrap();
            if deny_bash {
                gateway.settings.write().await.permissions.deny = vec!["bash".into()];
            }
            let tools = Arc::new(M267RecordingTools::default());
            let run = m267_run_fixture(gateway.clone(), tools.clone(), command, TurnCapability::Implement);
            tokio::pin!(run);
            tokio::select! {
                _ = &mut run => {},
                intent = wait_for_durable_intent(&gateway) => {
                    assert_eq!(tools.0.load(Ordering::SeqCst), 0);
                    PermissionIntentStore::new(gateway.db.clone()).record_user_response(
                        &intent.prompt_key(), PermissionPromptResponse::Deny, chrono::Utc::now().timestamp_millis(),
                    ).await.unwrap();
                    take_pending_sender(&gateway).await.send(deny()).unwrap();
                    run.await;
                }
            }
            let asks = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM permission_intents")
                .fetch_one(&gateway.db).await.unwrap();
            results.push((asks, tools.0.load(Ordering::SeqCst)));
            assert!(gateway.pending_permissions.lock().await.is_empty());
        }
        // Count actual durable decisions. An apparent reduction with no
        // delivery to the recording executor is not a pass.
        assert_eq!(results, [(0, 1), (0, 1), (0, 1), (1, 0), (0, 0)]);
    }

    #[tokio::test]
    async fn dot007_node_explicit_route() {
        TEST_NODE_GATE.scope(true, dot007_count_routes(true)).await;
        TEST_NODE_GATE.scope(false, dot007_count_routes(false)).await;
    }

    async fn dot007_count_routes(enforced: bool) {
        use codefactory_agent_loop::run::TurnCapability;
        use std::sync::atomic::Ordering;
        let mut asks = 0;
        let mut executed = 0;
        for command in ["node tests/sample.test.mjs", "node --test tests/sample.test.mjs", "node --test scripts/check.test.mjs", "node --test --test-reporter=dot scripts/check.test.mjs", "node --test", "python3 -B -m unittest -q -f tools.git.test_local_candidates"] {
            let (gateway, _temp, root) = m159_registered_gateway().await;
            for path in ["tests/sample.test.mjs", "scripts/check.test.mjs"] {
                let file = root.join(path);
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(file, "// synthetic").unwrap();
            }
            let tools = Arc::new(M267RecordingTools::default());
            let run = m267_run_fixture(gateway.clone(), tools.clone(), command, TurnCapability::Implement);
            tokio::pin!(run);
            tokio::select! {
                _ = &mut run => {},
                intent = wait_for_durable_intent(&gateway) => {
                    PermissionIntentStore::new(gateway.db.clone()).record_user_response(
                        &intent.prompt_key(), PermissionPromptResponse::Deny, chrono::Utc::now().timestamp_millis(),
                    ).await.unwrap();
                    take_pending_sender(&gateway).await.send(deny()).unwrap();
                    run.await;
                }
            }
            asks += sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM permission_intents").fetch_one(&gateway.db).await.unwrap();
            executed += tools.0.load(Ordering::SeqCst);
        }
        let clean = std::env::var_os("NODE_OPTIONS").is_none() && std::env::var_os("NODE_PATH").is_none();
        assert_eq!((asks, executed), if enforced && clean { (2, 4) } else { (5, 1) });
    }

    #[tokio::test]
    async fn m267_inline_loop_stops_before_fake_executor() {
        use codefactory_agent_loop::run::TurnCapability;
        use std::sync::atomic::Ordering;
        for mode in ["safe", "standard", "trusted"] {
            for command in M267_INLINE_PAYLOADS {
                let gateway = test_gateway(mode).await;
                let tools = Arc::new(M267RecordingTools::default());
                let other = gateway.clone(); let backend = tools.clone();
                let task = tokio::spawn(async move {
                    m267_run_fixture(other, backend, command, TurnCapability::Implement).await
                });
                tokio::time::timeout(Duration::from_secs(15), async {
                    loop {
                        if !gateway.pending_permissions.lock().await.is_empty() { break; }
                        assert!(!task.is_finished(), "{mode}: loop ended without approval: {command}");
                        assert_eq!(tools.0.load(Ordering::SeqCst), 0, "{mode}: executor crossed admission: {command}");
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                }).await.expect("loop must wait for actual desktop approval");
                assert_eq!(tools.0.load(Ordering::SeqCst), 0);
                take_pending_sender(&gateway).await.send(deny()).unwrap();
                task.await.unwrap();
                assert_eq!(tools.0.load(Ordering::SeqCst), 0, "denied payload must never reach backend");
            }
        }
    }

    #[tokio::test]
    async fn m267_inline_loop_approval_and_capability_controls() {
        use codefactory_agent_loop::run::TurnCapability;
        use std::sync::atomic::Ordering;
        // A real successful control prevents a fixture that never dispatches
        // any tools from making all rejection assertions vacuously pass.
        for mode in ["standard", "trusted"] {
            let gateway = test_gateway(mode).await;
            let tools = Arc::new(M267RecordingTools::default());
            m267_run_fixture(gateway.clone(), tools.clone(), "python3 -c 'print(1)'", TurnCapability::Implement).await;
            assert_eq!(tools.0.load(Ordering::SeqCst), 1, "{mode}: safe control");
            assert!(gateway.pending_permissions.lock().await.is_empty());
        }
        // Grant only this exact synthetic input. The backend still never runs a shell.
        let gateway = test_gateway("trusted").await;
        let tools = Arc::new(M267RecordingTools::default());
        let other = gateway.clone(); let backend = tools.clone();
        let task = tokio::spawn(async move {
            m267_run_fixture(other, backend, M267_INLINE_PAYLOADS[0], TurnCapability::Implement).await
        });
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if !gateway.pending_permissions.lock().await.is_empty() { break; }
                assert!(!task.is_finished(), "unapproved synthetic payload returned before approval");
                assert_eq!(tools.0.load(Ordering::SeqCst), 0);
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }).await.expect("approval control must prompt");
        let sender = take_pending_sender(&gateway).await;
        assert_eq!(tools.0.load(Ordering::SeqCst), 0);
        sender.send(allow()).unwrap(); task.await.unwrap();
        assert_eq!(tools.0.load(Ordering::SeqCst), 1);
        // A permission grant cannot widen ReviewOnly to a mutation.
        let gateway = test_gateway("trusted").await;
        let tools = Arc::new(M267RecordingTools::default());
        m267_run_fixture(gateway.clone(), tools.clone(), "git reset --hard", TurnCapability::ReviewOnly).await;
        assert_eq!(tools.0.load(Ordering::SeqCst), 0);
        assert!(gateway.pending_permissions.lock().await.is_empty());
        // Permanent deny is enforced without prompting or invoking the executor.
        m267_run_fixture(gateway.clone(), tools.clone(), "rm -rf /", TurnCapability::Implement).await;
        assert_eq!(tools.0.load(Ordering::SeqCst), 0);
        assert!(gateway.pending_permissions.lock().await.is_empty());
    }

    #[tokio::test]
    async fn m267_inline_owned_remote_companion_cannot_allow_opaque_code() {
        use codefactory_agent_loop::run::TurnCapability;
        use std::sync::atomic::Ordering;
        let gateway = test_gateway("trusted").await;
        sqlx::raw_sql(
            "ALTER TABLE sessions ADD COLUMN delivery_authorized INTEGER NOT NULL DEFAULT 1;
             CREATE TABLE execution_workspaces(session_id TEXT, branch_name TEXT, state TEXT);
             CREATE TABLE thin_delivery_refs(session_id TEXT, branch TEXT, pr_number INTEGER);
             INSERT INTO execution_workspaces VALUES ('permission-test','synthetic-branch','active');
             INSERT INTO thin_delivery_refs VALUES ('permission-test','synthetic-branch',929);"
        ).execute(&gateway.db).await.unwrap();
        let owned = "gh pr edit 929 --title synthetic";
        assert!(gateway.own_remote_owned(owned).await);
        let positive = Arc::new(M267RecordingTools::default());
        m267_run_fixture(gateway.clone(), positive.clone(), owned, TurnCapability::Deliver).await;
        assert_eq!(positive.0.load(Ordering::SeqCst), 1, "owned remote control must really reach fake executor");
        assert!(gateway.pending_permissions.lock().await.is_empty());
        let command = format!("{owned}; {}", M267_INLINE_PAYLOADS[0]);
        let tools = Arc::new(M267RecordingTools::default());
        let other = gateway.clone(); let backend = tools.clone();
        let task = tokio::spawn(async move {
            m267_run_fixture(other, backend, &command, TurnCapability::Deliver).await
        });
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if !gateway.pending_permissions.lock().await.is_empty() { break; }
                assert!(!task.is_finished(), "owned remote must not authorize opaque companion code");
                assert_eq!(tools.0.load(Ordering::SeqCst), 0);
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }).await.expect("mixed owned remote call must ask");
        assert_eq!(tools.0.load(Ordering::SeqCst), 0);
        take_pending_sender(&gateway).await.send(deny()).unwrap();
        task.await.unwrap();
        assert_eq!(tools.0.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn m267_inline_registered_workspace_does_not_exempt_unknown_code() {
        use codefactory_agent_loop::run::TurnCapability;
        use std::sync::atomic::Ordering;
        let gateway = durable_test_gateway().await;
        sqlx::query("UPDATE sessions SET permission_mode='trusted'").execute(&gateway.db).await.unwrap();
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("workspace");
        std::fs::create_dir(&root).unwrap();
        m159_git(&root, &["init", "-q"]);
        m159_git(&root, &["config", "user.name", "Synthetic"]);
        m159_git(
            &root,
            &["config", "user.email", "synthetic@example.invalid"],
        );
        // Synthetic byte assertions must not inherit runner-global CRLF conversion.
        m159_git(&root, &["config", "core.autocrlf", "false"]);
        std::fs::write(root.join("tracked.txt"), "base").unwrap();
        m159_git(&root, &["add", "."]);
        m159_git(&root, &["commit", "-qm", "synthetic"]);
        let remote = temp.path().join("remote.git");
        m159_git(
            temp.path(),
            &["init", "--bare", "-q", remote.to_str().unwrap()],
        );
        m159_git(
            &root,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        super::super::execution_workspace::ensure_schema(&gateway.db)
            .await
            .unwrap();
        // Register exact synthetic Git identity without invoking network allocation.
        let common = m159_git(
            &root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        );
        let gitdir = m159_git(&root, &["rev-parse", "--absolute-git-dir"]);
        let branch = m159_git(&root, &["branch", "--show-current"]);
        let head = m159_git(&root, &["rev-parse", "HEAD"]);
        // The identity implementation is exercised through the public verifier;
        // obtain its ordinary digest inputs exactly as workspace allocation does.
        let repo = super::super::delivery::resolve_repo(&root, None).unwrap();
        let identity = super::super::delivery::capture_delivery_identity(&repo).unwrap();
        let (repo_identity, worktree_identity) =
            (identity.repo_identity, identity.worktree_identity);
        sqlx::query("INSERT INTO execution_workspaces(id,objective_id,session_id,repo_identity,repo_root,git_common_dir,worktree_path,worktree_identity,branch_name,base_ref,base_sha,head_sha,state,created_at,updated_at) VALUES ('synthetic-workspace','5eea633e-59f9-42bc-91f8-0a19a5c49711','permission-test',?,?,?,?,?,?, 'HEAD',?,?,'active',1,1)")
            .bind(repo_identity).bind(root.to_string_lossy().as_ref()).bind(common).bind(root.to_string_lossy().as_ref()).bind(worktree_identity).bind(branch).bind(&head).bind(&head).execute(&gateway.db).await.unwrap();
        assert!(!gitdir.is_empty());
        assert_eq!(gateway.managed_workspace_root().await.unwrap().canonicalize().unwrap(), root.canonicalize().unwrap());
        assert!(registered_git_roots(&gateway.db, &gateway.session_id).await.is_some());
        let head_before = m159_git(&root, &["rev-parse", "HEAD"]);
        let contents_before = std::fs::read(root.join("tracked.txt")).unwrap();
        let command = M267_INLINE_PAYLOADS[0];
        let tools = Arc::new(M267RecordingTools::default());
        let other = gateway.clone(); let backend = tools.clone();
        let task = tokio::spawn(async move {
            m267_run_fixture(other, backend, command, TurnCapability::Implement).await
        });
        let intent = wait_for_durable_intent(&gateway).await;
        assert_eq!(tools.0.load(Ordering::SeqCst), 0);
        assert!(!task.is_finished());
        PermissionIntentStore::new(gateway.db.clone()).record_user_response(
            &intent.prompt_key(), PermissionPromptResponse::Deny, chrono::Utc::now().timestamp_millis(),
        ).await.unwrap();
        take_pending_sender(&gateway).await.send(deny()).unwrap();
        task.await.unwrap();
        assert_eq!(tools.0.load(Ordering::SeqCst), 0);
        assert_eq!(m159_git(&root, &["rev-parse", "HEAD"]), head_before);
        assert_eq!(std::fs::read(root.join("tracked.txt")).unwrap(), contents_before);
    }

    /// The desktop gateway applies the user's configured deny rules
    /// (`user_policy_denial`) before `decide_permission_for_call`, whose shell
    /// classifier Ask would otherwise come first. Model that production order
    /// so an explicit deny is checked where it is actually enforced.
    fn m267_gateway_decision(
        policy: &crate::config::settings::PermissionPolicy,
        command: &str,
    ) -> super::super::PermissionDecision {
        let args = serde_json::json!({"command":command});
        if let Some(reason) = user_policy_denial(policy, "bash", &args, Some(command)) {
            return super::super::PermissionDecision::Deny(reason);
        }
        super::super::decide_permission_for_call(policy, "bash", &args, Some(command), false, None)
    }

    #[test]
    fn m267_inline_custom_deny_precedes_shell_ask() {
        let policy = crate::config::settings::PermissionPolicy {
            allow: vec!["*".into()], ask: vec!["*".into()], deny: vec!["bash".into()], full_access: true,
        };
        for command in ["git reset --hard", M267_INLINE_PAYLOADS[9]] {
            assert!(matches!(m267_gateway_decision(&policy, command),
                super::super::PermissionDecision::Deny(_)), "explicit deny must not become an approval: {command}");
        }
    }

    #[test]
    fn m267_inline_custom_policy_cannot_override_proof_or_explicit_deny() {
        for command in M267_INLINE_PAYLOADS {
            for full_access in [false, true] {
                for action in ["allow", "ask", "deny"] {
                    let mut policy = crate::config::settings::PermissionPolicy {
                        allow: vec![], ask: vec![], deny: vec![], full_access,
                    };
                    match action {
                        "allow" => policy.allow.push("bash".into()),
                        "ask" => policy.ask.push("bash".into()),
                        _ => policy.deny.push("bash".into()),
                    }
                    let result = m267_gateway_decision(&policy, command);
                    if action == "deny" {
                        assert!(matches!(result, super::super::PermissionDecision::Deny(_)),
                            "explicit deny wins: full={full_access} {command}: {result:?}");
                    } else {
                        assert!(!matches!(result, super::super::PermissionDecision::Allow),
                            "unproved code must not be allowed: {action} full={full_access} {command}: {result:?}");
                    }
                }
            }
        }
    }

    const PREVIEW049: &str = r#"$pp = New-Object -ComObject PowerPoint.Application; $pres = $pp.Presentations.Open("C:\Documents\示例.pptx", $true, $false, $false); $pres.Slides.Item(1).Export((Join-Path (Get-Location) "slide_check3.png"), "PNG", 1600, 900); $pres.Close(); $pp.Quit(); Write-Output "exported""#;
    const PDF049: &str = r#"$env:PYTHONIOENCODING='utf-8'; python -c "import pymupdf; doc=pymupdf.open('brief.pdf'); print(doc[0].get_text())""#;

    // Exercise the desktop policy, shared loop and real document readers. The
    // synthetic transport must see each matching receipt before it can proceed.
    mod dot049_document_loop {
        use super::{test_gateway, DesktopPermissionGateway, M267Context, PDF049, PREVIEW049};
        use codefactory_agent_loop::{journal::*, run::*, services::*, tool::*, transport::*, types::*};
        use serde_json::{json, Value};
        use std::sync::{atomic::{AtomicUsize, Ordering::SeqCst}, Arc};
        use std::time::Duration;

        struct Fixture {
            gateway: Arc<DesktopPermissionGateway>,
            cwd: std::path::PathBuf,
            script: &'static str,
            reader: &'static str,
            args: Value,
            marker: &'static str,
            rounds: AtomicUsize,
            reads: AtomicUsize,
        }

        #[async_trait::async_trait]
        impl PermissionGateway for Fixture {
            async fn authorize(&self, call: &ToolCall, args: &Value, cmd: Option<&str>) -> PermissionOutcome {
                let decision = self.gateway.authorize(call, args, cmd).await;
                if call.function.name == "bash" {
                    assert_eq!(cmd, Some(self.script));
                    let PermissionOutcome::Deny(d) = &decision else { panic!("script escaped policy") };
                    assert_eq!(d.reason, PermissionDenialReason::PolicyDenied);
                    assert!(!d.reason.stops_tool_chain());
                    assert!(d.content.contains(self.reader), "{}", d.content);
                } else {
                    assert_eq!(call.function.name, self.reader);
                    assert!(matches!(decision, PermissionOutcome::Allow));
                }
                decision
            }
        }

        #[async_trait::async_trait]
        impl ToolBackend for Fixture {
            async fn list_schemas(&self) -> Vec<ToolDefinition> {
                vec![crate::tools::bash::definition(), crate::tools::pptx_edit::read_definition(),
                    crate::tools::read::definition()]
            }

            async fn execute(&self, call: &ToolCall, args: &Value, _: &ToolCtx)
                -> Result<ToolInvocationResult, ToolError>
            {
                assert!(matches!(call.function.name.as_str(), "read_pptx" | "read_file"));
                assert_eq!(call.function.name, self.reader);
                assert_eq!(args, &self.args);
                assert_eq!(self.reads.fetch_add(1, SeqCst), 0);
                let ctx = crate::tools::ExecCtx::new(self.cwd.clone(), None);
                let out = crate::tools::dispatch(self.reader, args.clone(), &ctx).await.unwrap();
                assert!(!out.is_error && out.content.contains(self.marker), "{}", out.content);
                if self.reader == "read_pptx" {
                    assert!(out.content.contains("# Slide 1") && out.content.contains("overflow"), "{}", out.content);
                }
                let (command, kind) = self.classify(call, args);
                Ok(ToolInvocationResult {
                    content: out.content, is_error: false, status: ToolExecutionStatus::Done,
                    command, kind, return_code: Some(0), stdout: String::new(), stderr: String::new(),
                    error: None, metadata: out.metadata, next_working_directory: None, duration_ms: 0,
                })
            }
        }

        #[async_trait::async_trait]
        impl ModelTransport for Fixture {
            async fn complete(&self, history: &[ChatMessage], tools: &[ToolDefinition], _: &RoundOptions)
                -> Result<ModelResponse, TransportError>
            {
                let receipt = |id: &str| {
                    let m = history.iter().find(|m| m.role == "tool" && m.tool_call_id.as_deref() == Some(id))
                        .expect("matching tool result must reach the model");
                    let MessageContent::Text(body) = &m.content else { panic!("missing document result") };
                    body
                };
                let (id, name, args) = match self.rounds.fetch_add(1, SeqCst) {
                    0 => ("inspect", "bash", json!({"command":self.script})),
                    1 => {
                        assert!(receipt("inspect").contains(self.reader), "missing recovery route");
                        assert_eq!(self.reads.load(SeqCst), 0);
                        ("native", self.reader, self.args.clone())
                    }
                    2 => {
                        let body = receipt("native");
                        assert!(body.contains(self.marker));
                        if self.reader == "read_pptx" {
                            assert!(body.contains("未渲染图片"), "structural check must not claim a visual render");
                        }
                        return Ok(ModelResponse { text: format!("已读取正文 {}", self.marker), ..Default::default() });
                    }
                    _ => panic!("unexpected extra round"),
                };
                assert!(tools.iter().any(|t| t.function.name == name));
                Ok(ModelResponse { tool_calls: vec![ToolCall {
                    id: id.into(), r#type: "function".into(),
                    function: FunctionCall { name: name.into(), arguments: args.to_string() },
                }], ..Default::default() })
            }
        }

        async fn check(script: &'static str, reader: &'static str, args: Value, marker: &'static str) {
            let tmp = tempfile::tempdir().unwrap();
            let ctx = crate::tools::ExecCtx::new(tmp.path().to_path_buf(), None);
            let path = tmp.path().join(args["path"].as_str().unwrap());
            if reader == "read_pptx" {
                let written = crate::tools::pptx::execute(json!({
                    "path":args["path"], "slides":[{"title":marker, "bullets":["单页演示"]}]
                }), &ctx).await.unwrap();
                assert!(!written.is_error, "{}", written.content);
            } else {
                // Real one-page document with an uncompressed literal text stream.
                std::fs::write(&path, concat!(
                    "%PDF-1.4\n",
                    "1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n",
                    "2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n",
                    "3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >> endobj\n",
                    "4 0 obj << /Length 44 >>\nstream\nBT /F1 14 Tf 12 100 Td (BRIEF049-TEXT) Tj ET\nendstream endobj\n",
                    "5 0 obj << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> endobj",
                    "\nxref\n0 6\n0000000000 65535 f \n0000000009 00000 n \n0000000058 00000 n \n0000000115 00000 n \n0000000241 00000 n \n0000000335 00000 n ",
                    "\ntrailer << /Root 1 0 R /Size 6 >>\nstartxref\n405\n%%EOF\n",
                )).unwrap();
            }
            let before = std::fs::read(&path).unwrap();
            let fixture = Arc::new(Fixture {
                gateway: test_gateway("trusted").await, cwd: ctx.cwd.clone(), script, reader, args, marker,
                rounds: AtomicUsize::new(0), reads: AtomicUsize::new(0),
            });
            let input = LoopInputs {
                messages: vec![ChatMessage {
                    role: "user".into(), content: MessageContent::Text("检查文档，告诉我正文内容".into()),
                    tool_calls: None, tool_call_id: None, name: None, reasoning_content: None,
                }],
                system_prompt: "synthetic reader".into(), tool_defs: fixture.list_schemas().await,
                completion_instruction: "检查文档，告诉我正文内容".into(), fact_check_instruction: String::new(),
                audit_session_id: "permission-test".into(), root_turn_id: None, mutation_permit: None,
                knowledge_library_ids: None, cancel: None,
            };
            let services = LoopServices {
                transport: fixture.clone(), tools: fixture.clone(), permission: fixture.clone(),
                persistence: Arc::new(NullPersistence), events: fixture.gateway.events.clone(),
                budget: Arc::new(NullBudget), compactor: Arc::new(NoOpCompactor),
                context_compaction_gate: Arc::new(AllowAllContextCompaction), hooks: Arc::new(NoOpHooks),
                context_policy: Arc::new(M267Context), fact_checker: Arc::new(NoOpFactChecker),
                steer: Arc::new(NoSteering),
            };
            let config = RunConfig {
                finalization: FinalizationPolicy::ReleaseWithWarning, turn_capability: TurnCapability::Implement,
                gate_benchmark: false, progress_window: 8, recovery_limit: 0, max_iterations: 4,
                wall_budget_applies: false, context_compression: false, overload_backoff: false,
                overload_retry_delays: [Duration::ZERO; 2], inspection_budget: false,
                replay_rejected_draft: false, tool_heartbeat_interval: None,
                long_tool_wait_threshold: Duration::from_secs(60), tool_amplification_threshold: None,
                session_id: "permission-test".into(), endpoint_name: "synthetic".into(),
                model_id: "synthetic".into(), base_url: "https://example.invalid".into(),
                usage_run_id: "049-document-check".into(), surface: "interactive".into(), task_id: None,
                anonymous: true, is_chatgpt: false, cwd: ctx.cwd,
            };
            let run = tokio::time::timeout(Duration::from_secs(5), run_agent_loop(input, config, services)).await;
            assert!(fixture.gateway.pending_permissions.lock().await.is_empty(), "unexpected approval for {reader}");
            let outcome = run.expect("document inspection stalled").unwrap();
            assert_eq!(outcome.stop_reason, StopReason::Finished);
            assert!(outcome.final_text.contains(marker));
            assert_eq!(fixture.rounds.load(SeqCst), 3);
            assert_eq!(fixture.reads.load(SeqCst), 1);
            assert_eq!(std::fs::read(path).unwrap(), before);
            assert!(!tmp.path().join("slide_check3.png").exists());
        }

        #[tokio::test]
        async fn trusted_preview_recovers_with_native_presentation() {
            check(PREVIEW049, "read_pptx",
                json!({"path":"示例.pptx", "preview_page":1, "with_format":true, "check_overflow":true}),
                "PPT049-TEXT").await;
        }

        #[tokio::test]
        async fn trusted_pdf_recovers_with_native_reader() {
            check(PDF049, "read_file", json!({"path":"brief.pdf"}), "BRIEF049-TEXT").await;
        }
    }
}
