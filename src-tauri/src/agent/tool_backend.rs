// SPDX-License-Identifier: Apache-2.0
//! Desktop tool-execution backend (keystone slice 4.3).
//!
//! The in-process implementation of [`codefactory_agent_loop::tool::ToolBackend`]:
//! it builds a [`crate::tools::ExecCtx`] from the per-call [`ToolCtx`] plus its
//! own long-lived handles and runs the tool MCP-first / native-dispatch, exactly
//! as both provider loop bodies did inline before. Both loops now route through
//! one `execute`, so the duplicated dispatch block lives in a single place.
//!
//! This owns the `AppHandle` privately (under `#[cfg(not(test))]`, mirroring
//! `ExecCtx.app`), so the loop only ever calls it through the trait and the
//! unit-test EXE links no Tauri entrypoints (#166). It is constructed only in
//! `run_openai`/`run_anthropic`, which the test EXE dead-strips.

use codefactory_agent_core::ToolKind;
use codefactory_agent_loop::tool::DispatchFailure;

fn dispatch_db_error(error: sqlx::Error) -> DispatchFailure {
    if matches!(&error, sqlx::Error::Database(db) if db.code().and_then(|c| c.parse::<i32>().ok()).is_some_and(|n| matches!(n & 255, 5 | 6))) {
        DispatchFailure::LocalStoreContended
    } else {
        DispatchFailure::Fatal(ToolError { message: error.to_string() })
    }
}
use codefactory_agent_loop::tool::{
    ToolBackend, ToolCtx, ToolError, ToolExecutionStatus, ToolInvocationResult,
};
use sha2::{Digest, Sha256};
use sqlx::Row;
use std::collections::HashSet;
use std::path::{Component, Path};

use crate::openrouter::types::{ToolCall, ToolDefinition};
#[cfg(test)]
use crate::util::no_window::NoWindow;

enum MutationAdmission {
    Unbound,
    Dispatch {
        receipt_id: Option<String>,
        browser_execution: Option<super::browser_recovery::BrowserExecutionPermit>,
    },
    Replay(ToolInvocationResult),
    Waiting(ToolInvocationResult),
    /// Deterministically refused before any effect: the call is an argument
    /// error (R1) or has no possible observation (R2). Returned to the agent as
    /// an ordinary tool failure — never a `waiting_system` recovery round.
    Refused(ToolInvocationResult),
}

#[derive(Debug, Clone)]
struct BrowserObservationPlan {
    action: super::browser_recovery::BrowserAction,
    session_id: String,
    observer_kind: super::browser_recovery::BrowserObserverKind,
    safe_locator_json: String,
    precondition_digest: Option<String>,
    expected_postcondition_digest: Option<String>,
}

#[derive(Debug, Clone)]
struct FileObservationPlan {
    appends_existing: bool,
    safe_locator_json: String,
    precondition_digest: String,
    expected_postcondition_digest: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ObservationState {
    Applied,
    DefinitelyNotApplied,
    StillUnknown,
    Conflict,
}

impl ObservationState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::DefinitelyNotApplied => "definitely_not_applied",
            Self::StillUnknown => "still_unknown",
            Self::Conflict => "conflict",
        }
    }
}

struct FileObservation {
    state: ObservationState,
    observed_digest: Option<String>,
}

fn canonical_json(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => "null".into(),
        serde_json::Value::Bool(value) => value.to_string(),
        serde_json::Value::Number(value) => value.to_string(),
        serde_json::Value::String(value) => {
            serde_json::to_string(value).unwrap_or_else(|_| "\"\"".into())
        }
        serde_json::Value::Array(values) => format!(
            "[{}]",
            values
                .iter()
                .map(canonical_json)
                .collect::<Vec<_>>()
                .join(",")
        ),
        serde_json::Value::Object(values) => {
            let mut entries = values.iter().collect::<Vec<_>>();
            entries.sort_by(|(left, _), (right, _)| left.cmp(right));
            format!(
                "{{{}}}",
                entries
                    .into_iter()
                    .map(|(key, value)| format!(
                        "{}:{}",
                        serde_json::to_string(key).unwrap_or_else(|_| "\"\"".into()),
                        canonical_json(value)
                    ))
                    .collect::<Vec<_>>()
                    .join(",")
            )
        }
    }
}

fn opaque_digest(parts: &[&str]) -> String {
    let mut digest = Sha256::new();
    for part in parts {
        digest.update(part.as_bytes());
        digest.update([0]);
    }
    format!("sha256:{:x}", digest.finalize())
}

fn bytes_digest(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

fn absent_file_digest() -> String {
    opaque_digest(&["file_content_sha256_v1", "absent"])
}

fn has_safe_relative_components(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && !path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

/// The verdict of building an observation plan for one file-mutating call.
///
/// `Refused` carries an ARGUMENT verdict, not a system fault: replaying the
/// identical call can only produce the identical answer, and the model can fix
/// every one of them from the message alone. Before the M9 fix these cases
/// collapsed into `None` and were then reported by the observation-contract
/// fence as "效果落在本机之外（远端推送、发布、集群写入）" — on 2026-09-30 the
/// agent was told its `edit_file` was a remote push when the real reason was
/// "`old_string` 出现 0 次", so it retried blindly and spent the Objective's
/// recovery budget on a verdict that could never change.
enum FileObservationAdmission {
    Plan(FileObservationPlan),
    Refused(String),
    NotApplicable,
}

async fn prepare_file_observation(
    tool_name: &str,
    args: &serde_json::Value,
    cwd: &Path,
) -> FileObservationAdmission {
    if !matches!(tool_name, "write_file" | "edit_file") {
        return FileObservationAdmission::NotApplicable;
    }
    let Some(requested) = args.get("path").and_then(serde_json::Value::as_str) else {
        return FileObservationAdmission::Refused(format!(
            "`{tool_name}` 缺少字符串参数 `path`，未执行。请补上要写入的工作区相对路径后再调用。"
        ));
    };
    // A parent component can only ever resolve outside the workspace, and when
    // the target does not exist the resolver reports a bare "cannot access"
    // instead — which hides the real reason (the path escapes the workspace)
    // behind a misleading "请先核对路径是否存在".
    if Path::new(requested)
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return FileObservationAdmission::Refused(format!(
            "`{tool_name}` 的目标 `{requested}` 解析后落在工作区之外，未执行。请改用工作区内的相对路径。"
        ));
    }
    let workspace = match cwd.canonicalize() {
        Ok(workspace) => workspace,
        Err(error) => {
            return FileObservationAdmission::Refused(format!(
                "工作目录 `{}` 无法解析（{error}），`{tool_name}` 未执行。请确认工作目录存在后再调用。",
                cwd.display()
            ))
        }
    };
    let resolved = match tool_name {
        "write_file" => crate::tools::workspace_path::resolve_writable(cwd, requested),
        _ => crate::tools::workspace_path::resolve_existing(cwd, requested),
    };
    let resolved = match resolved {
        Ok(resolved) => resolved,
        Err(error) => {
            let hint = if matches!(
                error,
                crate::tools::workspace_path::WorkspacePathError::Outside { .. }
            ) {
                "请改用工作区内的相对路径。"
            } else {
                "请先 read_file 或 glob 核对该路径是否存在，再调用。"
            };
            return FileObservationAdmission::Refused(format!(
                "`{tool_name}` 无法访问 `{requested}`：{}。未执行；{hint}",
                error.message()
            ));
        }
    };
    let Some(resolved) = pin_file_target(&resolved) else {
        return FileObservationAdmission::Refused(format!(
            "`{tool_name}` 无法确认 `{requested}` 的实际位置，未执行。请先核对路径。"
        ));
    };
    let relative = match resolved
        .strip_prefix(&workspace)
        .ok()
        .filter(|relative| has_safe_relative_components(relative))
    {
        Some(relative) => relative,
        None => {
            return FileObservationAdmission::Refused(format!(
                "`{tool_name}` 的目标 `{requested}` 解析后落在工作区之外，未执行。请改用工作区内的相对路径。"
            ))
        }
    };
    let Some(relative) = relative.to_str().map(|relative| relative.replace('\\', "/")) else {
        return FileObservationAdmission::Refused(format!(
            "`{tool_name}` 的目标 `{requested}` 含非 UTF-8 字符，无法在工作区里定位，未执行。"
        ));
    };
    let before = match tokio::fs::read(&resolved).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => {
            return FileObservationAdmission::Refused(format!(
                "`{tool_name}` 无法读取 `{relative}`：{error}。未执行；请先确认该文件可读，再调用。"
            ))
        }
    };
    let before_exists = resolved.exists();
    let precondition_digest = if before_exists {
        bytes_digest(&before)
    } else {
        absent_file_digest()
    };
    let expected = match tool_name {
        "write_file" => match args.get("content").and_then(serde_json::Value::as_str) {
            Some(content) => content.as_bytes().to_vec(),
            None => {
                return FileObservationAdmission::Refused(
                    "`write_file` 缺少字符串参数 `content`，未执行。请补上要写入的内容后再调用。"
                        .to_string(),
                )
            }
        },
        _ => {
            let original = match std::str::from_utf8(&before) {
                Ok(original) => original,
                Err(_) => {
                    return FileObservationAdmission::Refused(format!(
                        "`{relative}` 不是 UTF-8 文本，`edit_file` 无法安全改写，未执行。\
请改用能处理二进制文件的专用工具或脚本，并让改动结果可核对。"
                    ))
                }
            };
            // M263: the batch form carries its changes in `edits` instead of
            // `old_string`/`new_string`, and is planned by the very helper the
            // tool executes, so the expected digest cannot drift from the write.
            // The legacy single-edit wording and no-match tolerance stay as-is.
            match edit_file_expected(&relative, original, args) {
                Ok(expected) => expected,
                Err(message) => return FileObservationAdmission::Refused(message),
            }
        }
    };
    FileObservationAdmission::Plan(FileObservationPlan {
        appends_existing: before_exists && !before.is_empty() && expected.len() > before.len()
            && expected.starts_with(&before),
        safe_locator_json: serde_json::json!({
            "workspace_relative_path": relative,
            "workspace_digest": bytes_digest(workspace.as_os_str().as_encoded_bytes()),
        })
        .to_string(),
        precondition_digest,
        expected_postcondition_digest: bytes_digest(&expected),
    })
}

/// Expected post-edit bytes for `edit_file`, or the refusal message to hand back
/// to the model. The M263 batch form is planned by the same helper the tool
/// executes, so the admission digest and the real write cannot disagree.
fn edit_file_expected(
    relative: &str,
    original: &str,
    args: &serde_json::Value,
) -> std::result::Result<Vec<u8>, String> {
    if args.get("edits").is_some() {
        let plan = crate::tools::edit::plan_from_args(args)
            .map_err(|message| format!("`{relative}` 的 `edit_file` 参数无效：{message}"))?;
        return crate::tools::edit::apply_plan(original, &plan)
            .map(String::into_bytes)
            .map_err(|message| format!("`{relative}`：{message}"));
    }

    let Some(old_string) = args.get("old_string").and_then(serde_json::Value::as_str) else {
        return Err(
            "`edit_file` 缺少字符串参数 `old_string`，未执行。请补上要替换的原文后再调用。\
（同一文件有多处改动时，用 `edits` 数组一次提交。）"
                .to_string(),
        );
    };
    let Some(new_string) = args.get("new_string").and_then(serde_json::Value::as_str) else {
        return Err(
            "`edit_file` 缺少字符串参数 `new_string`，未执行。请补上替换后的内容后再调用。"
                .to_string(),
        );
    };
    let replace_all = args
        .get("replace_all")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    if !replace_all {
        let count = original.matches(old_string).count();
        if count == 0 {
            return Err(format!(
                "`{relative}` 里没有找到 `old_string`（出现 0 次）。\
请先 read_file 核对这段原文，包括缩进和空白，再调用。"
            ));
        }
        if count > 1 {
            return Err(format!(
                "`old_string` 在 `{relative}` 里出现了 {count} 次。\
请加长它使其唯一，或设 `replace_all: true`。"
            ));
        }
    }
    if replace_all {
        Ok(original.replace(old_string, new_string).into_bytes())
    } else {
        Ok(original.replacen(old_string, new_string, 1).into_bytes())
    }
}

// resolve_writable checks existing parents but returns the lexical path for a
// new file. Pin the same physical parent before and after that first write.
fn pin_file_target(path: &Path) -> Option<std::path::PathBuf> {
    let ancestor = path.ancestors().find(|part| part.exists())?;
    let mut target = ancestor.canonicalize().ok()?;
    if ancestor != path {
        target.push(path.strip_prefix(ancestor).ok()?);
    }
    Some(target)
}

fn bound_file_target(
    cwd: &Path,
    args: &serde_json::Value,
    locator: &str,
) -> Result<std::path::PathBuf, ObservationState> {
    use ObservationState::StillUnknown;
    let workspace = cwd.canonicalize().map_err(|_| StillUnknown)?;
    let requested = args["path"].as_str().ok_or(StillUnknown)?;
    let resolved = crate::tools::workspace_path::resolve_writable(cwd, requested)
        .map_err(|_| StillUnknown)?;
    let target = pin_file_target(&resolved).ok_or(StillUnknown)?;
    let locator: serde_json::Value = serde_json::from_str(locator).map_err(|_| StillUnknown)?;
    let relative = Path::new(locator["workspace_relative_path"].as_str().ok_or(StillUnknown)?);
    if !has_safe_relative_components(relative) {
        return Err(StillUnknown);
    }
    // Earlier receipts only stored the relative name. New ones also pin the
    // canonical workspace without storing an absolute path.
    if locator.get("workspace_digest").is_some_and(|digest| {
        digest != &bytes_digest(workspace.as_os_str().as_encoded_bytes())
    }) || target.strip_prefix(&workspace).ok() != Some(relative) {
        return Err(ObservationState::Conflict);
    }
    Ok(target)
}

// An edit's old text is normally gone by the time it is replayed.
async fn file_output_matches(cwd: &Path, args: &serde_json::Value, locator: &str, expected: &str) -> bool {
    let Ok(target) = bound_file_target(cwd, args, locator) else {
        return false;
    };
    tokio::task::spawn_blocking(move || current_digest(&target))
        .await
        .ok()
        .flatten()
        .as_deref()
        == Some(expected)
}

// Recheck the admitted bytes and the live owner after waiting for the file
// lock. The dispatch epoch on a receipt alone is not a current lease.
// None means a native pre-write failure (e.g. the edit no longer applies).
// Always check lease loss first, even if the file was also removed.
pub(crate) async fn recovery_file_refusal(
    ctx: &crate::tools::ExecCtx,
    path: &Path,
    planned: Option<&[u8]>,
) -> crate::errors::Result<Option<crate::tools::ToolOutput>> {
    let Some(permit) = &ctx.mutation_permit else { return Ok(None) };
    let lost = || crate::tools::ToolOutput::waiting("恢复许可已失效，本次未写入。")
        .with_metadata(serde_json::json!({
            "code": "mutation_permit_lost", "system_owned": true, "not_executed": true,
        }));
    let (Some(db), Some(id)) = (&ctx.db, &ctx.outer_receipt_id) else { return Ok(Some(lost())) };
    let contract: Option<(String, String, String)> = sqlx::query_as(
        "SELECT safe_locator_json, precondition_digest, expected_postcondition_digest
         FROM side_effect_observation_contracts
         WHERE receipt_id=? AND objective_id=? AND binding_id=? AND last_dispatch_epoch=?
           AND operation_domain='tool_file' AND observer_kind='file_content_sha256_v1'",
    )
    .bind(id)
    .bind(&permit.objective_id)
    .bind(&permit.binding_id)
    .bind(permit.claim_epoch)
    .fetch_optional(db)
    .await?;
    let Some((locator, before, after)) = contract else { return Ok(Some(lost())) };
    let current = match bound_file_target(&ctx.cwd, &serde_json::json!({"path":path}), &locator) {
        Ok(target) => match tokio::fs::read(target).await {
            Ok(bytes) => Some(bytes_digest(&bytes)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(absent_file_digest()),
            Err(_) => None,
        },
        Err(_) => None,
    };
    let mut tx = db.begin().await?;
    let bound: bool = sqlx::query_scalar(
        "SELECT EXISTS(
            SELECT 1 FROM objectives o JOIN objective_bindings b ON b.objective_id=o.id
            WHERE o.id=?1 AND o.session_id=?2 AND COALESCE(NULLIF(o.resume_cursor,''),o.root_turn_id)=?3
              AND b.id=?4 AND b.domain='chat' AND b.resource_kind='chat_root_turn'
              AND b.resource_id=?3 AND b.resource_generation=?5
              AND NOT EXISTS(SELECT 1 FROM objective_bindings n WHERE n.domain=b.domain
                AND n.resource_kind=b.resource_kind AND n.resource_id=b.resource_id
                AND n.resource_generation>b.resource_generation)
              AND NOT EXISTS(SELECT 1 FROM delivery_stop_fences WHERE session_id=?2)
              AND NOT EXISTS(SELECT 1 FROM chat_session_cancel_intents WHERE session_id=?2 AND status='requested')
              AND NOT EXISTS(SELECT 1 FROM chat_run_controls WHERE session_id=?2 AND root_turn_id=?3
                AND status IN ('cancel_requested','cancelled')))",
    )
    .bind(&permit.objective_id)
    .bind(&ctx.session_id)
    .bind(&ctx.root_turn_id)
    .bind(&permit.binding_id)
    .bind(permit.resource_generation)
    .fetch_one(&mut *tx)
    .await?;
    if !bound || !super::objective::ObjectiveStore::claim_is_current_in(&mut tx, permit)
        .await.unwrap_or(false)
    {
        return Ok(Some(lost()));
    }
    if current.as_ref() != Some(&before) || planned.is_none_or(|bytes| bytes_digest(bytes) != after) {
        return Ok(Some(crate::tools::ToolOutput::err(
            "文件在等待写入时发生变化，已拒绝本次写入。请先读取当前文件再决定下一步。",
        ).with_metadata(serde_json::json!({"code": "tool_receipt_stale", "not_executed": true}))));
    }
    Ok(None)
}

async fn observe_file_contract(
    cwd: &Path,
    safe_locator_json: &str,
    precondition_digest: &str,
    expected_postcondition_digest: &str,
) -> FileObservation {
    let relative = serde_json::from_str::<serde_json::Value>(safe_locator_json)
        .ok()
        .and_then(|locator| {
            locator
                .get("workspace_relative_path")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        });
    let Some(relative) = relative else {
        return FileObservation {
            state: ObservationState::StillUnknown,
            observed_digest: None,
        };
    };
    let relative_path = Path::new(&relative);
    if !has_safe_relative_components(relative_path) {
        return FileObservation {
            state: ObservationState::StillUnknown,
            observed_digest: None,
        };
    }
    let resolved = match crate::tools::workspace_path::resolve_writable(cwd, &relative) {
        Ok(path) => path,
        Err(_) => {
            return FileObservation {
                state: ObservationState::StillUnknown,
                observed_digest: None,
            }
        }
    };
    let digest = match tokio::fs::read(&resolved).await {
        Ok(bytes) => bytes_digest(&bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => absent_file_digest(),
        Err(_) => {
            return FileObservation {
                state: ObservationState::StillUnknown,
                observed_digest: None,
            }
        }
    };
    let state = if digest == expected_postcondition_digest {
        ObservationState::Applied
    } else if digest == precondition_digest {
        ObservationState::DefinitelyNotApplied
    } else {
        ObservationState::Conflict
    };
    FileObservation {
        state,
        observed_digest: Some(digest),
    }
}

fn desktop_command_and_kind(tool_name: &str, args: &serde_json::Value) -> (String, ToolKind) {
    let (command, typed_kind) =
        codefactory_agent_loop::policy::completion_command_and_kind(tool_name, args);
    let kind = match tool_name {
        // Shell and browser have argument-sensitive native classifiers. In
        // particular, browser probes remain probes while click/fill/screenshot
        // keep their mutation semantics.
        "bash" | "browser_session" => typed_kind,
        // This is an explicit read-only capability list. Every new native tool
        // defaults to Mutation until it receives an audited typed classifier.
        "read_file" | "glob" | "grep" | "kb_search" | "kb_get_chunk" | "read_pptx"
        | "skill_list" | "skill_search" | "read_xlsx" | "background_task_list"
        | "background_task_output" | "web_fetch" | "pm_worker_status" | "pm_observe" => ToolKind::ReadOnly,
        _ => ToolKind::Mutation,
    };
    (command, kind)
}

pub(super) fn bash_has_explicit_external_mutation(command: &str) -> bool {
    let lower = command.to_ascii_lowercase();
    let words = || {
        lower.split(|character: char| {
            character.is_whitespace() || matches!(character, ';' | '|' | '&' | '(' | ')')
        })
    };
    let curl = words().any(|word| word == "curl");
    let web_cmdlet = words().any(|word| {
        matches!(
            word,
            "invoke-webrequest" | "invoke-restmethod" | "iwr" | "irm"
        )
    });
    if curl
        && ([
            " -x post",
            " -xpost",
            " --request post",
            " -x put",
            " -xput",
            " --request put",
            " -x patch",
            " -xpatch",
            " --request patch",
            " -x delete",
            " -xdelete",
            " --request delete",
            " --data",
            " --json",
            " --form",
            " --upload-file",
            " -d ",
        ]
        .iter()
        .any(|marker| lower.contains(marker))
            // curl short options are case-sensitive: `-F` uploads a form while
            // `-f` is the read-only fail-on-HTTP-error flag; likewise `-T` uploads.
            || command.contains(" -F ")
            || command.contains(" -T "))
    {
        return true;
    }
    // The PowerShell half of the same rule. Reading it as always-mutating is
    // what made `Invoke-WebRequest` unusable for a download on Windows: the
    // fetch is a GET until a method or a body says otherwise, exactly as with
    // `curl`. `-OutFile` names a local destination and is not a body.
    web_cmdlet
        && [
            "-method post",
            "-method put",
            "-method patch",
            "-method delete",
            "-body",
            "-infile",
            "-form",
        ]
        .iter()
        .any(|marker| lower.contains(marker))
}

const READ_ONLY_BASH_VERBS: &[&str] = &[
    "cd",
    "echo",
    "pwd",
    "ls",
    "rg",
    "grep",
    "find",
    "cat",
    "head",
    "tail",
    "sed -n",
    "stat",
    "wc",
    "du",
    "df",
    "which",
    "command -v",
    "git status",
    "git diff",
    "git log",
    "git show",
    "git rev-parse",
    "git ls-files",
    "git branch --show-current",
    "kubectl get",
    "kubectl describe",
    "kubectl logs",
    "kubectl version",
];

/// Redirects that discard output cannot mutate the workspace, and `2>&1` only
/// merges two streams. Strip them before segmentation so they neither read as
/// a write nor split a pipeline at their `&`. Longer patterns come first: a
/// leading `>/dev/null` rewrite would otherwise strand the `2` of `2>/dev/null`.
fn strip_discarded_redirects(command: &str) -> String {
    let mut stripped = command.to_string();
    for pattern in [
        "2>&1",
        "&>/dev/null",
        "&> /dev/null",
        "2>/dev/null",
        "2> /dev/null",
        "1>/dev/null",
        "1> /dev/null",
        ">/dev/null",
        "> /dev/null",
    ] {
        stripped = stripped.replace(pattern, " ");
    }
    stripped
}

/// Walk the command once, yielding each character with whether it is
/// SHELL-ACTIVE — outside every quoted span, where `|`, `&`, `;` and `>` still
/// mean what the shell thinks they mean. Inside quotes they are literal text.
///
/// This distinction is the whole fix for the 2026-09-08 lockup: the scanners
/// below used to read `grep -E 'a|b' file` as three piped commands, two of
/// which are not read-only verbs, so the most ordinary repository search an
/// agent performs fell through to `mutation_preflight`.
fn shell_active_chars(command: &str) -> impl Iterator<Item = (char, bool)> + '_ {
    let mut quote: Option<char> = None;
    command.chars().map(move |character| match quote {
        Some(open) => {
            if character == open {
                quote = None;
            }
            (character, false)
        }
        None => {
            if matches!(character, '\'' | '"') {
                quote = Some(character);
                (character, false)
            } else {
                (character, true)
            }
        }
    })
}

/// True when any of `needles` appears unquoted. `grep -n 'a > b' notes.txt`
/// searches for a literal `>`; it does not redirect.
fn contains_active(command: &str, needles: &[char]) -> bool {
    shell_active_chars(command).any(|(character, active)| active && needles.contains(&character))
}

/// Command substitution can hide any verb inside a read-only looking shell.
/// Single quotes make it literal, double quotes do NOT: `grep '$(x)' f` reads
/// a file, `grep "$(x)" f` runs `x`. Tracking both quote kinds keeps
/// `echo "it's fine"` from flipping the single-quote state on an apostrophe.
fn contains_command_substitution(command: &str) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    let mut characters = command.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '`' if !in_single => return true,
            '$' if !in_single && characters.peek() == Some(&'(') => return true,
            _ => {}
        }
    }
    false
}

/// A trailing `&` backgrounds the command, so its completion is unobservable
/// no matter how read-only the verb looks. `&&` is a sequencer, not a fork,
/// and a quoted `&` is neither.
/// A lone, unquoted `&` that sends the command to the background.
///
/// `&` also appears inside redirections and pipes that stay in the
/// foreground: `2>&1`, `>&2`, `<&3`, `&>log`, `&>>log`, `|&`. Treating those as
/// forks fenced every `cargo test … 2>&1 | tail` an agent runs once the
/// observation gate began asking this function, so they are skipped here.
fn has_background_operator(command: &str) -> bool {
    let characters: Vec<(char, bool)> = shell_active_chars(command).collect();
    let mut index = 0;
    while index < characters.len() {
        let (character, active) = characters[index];
        if !active || character != '&' {
            index += 1;
            continue;
        }
        let next = characters.get(index + 1).copied();
        if next.is_some_and(|(next, next_active)| next_active && next == '&') {
            index += 2;
            continue;
        }
        let redirect_or_pipe = index
            .checked_sub(1)
            .and_then(|previous| characters.get(previous))
            .is_some_and(|(previous, previous_active)| {
                *previous_active && matches!(previous, '>' | '<' | '|')
            })
            || next.is_some_and(|(next, next_active)| next_active && next == '>');
        if redirect_or_pipe {
            index += 1;
            continue;
        }
        return true;
    }
    false
}

/// Commands that hand the work to a process outliving the tool call.
///
/// Two spellings of one idea: a shell forks with a lone `&`, while PowerShell
/// and its siblings say `Start-Process` / `Start-Job` (and `nohup` survives the
/// shell exiting). The observation gate and the refusal's family name are the
/// same question, so they ask this one function — when the two kept separate
/// lists, `Start-Process` was fenced by the gate yet classified as a local file
/// edit, and the agent was told the wrong thing about its own call.
pub(crate) fn command_forks_to_background(command: &str) -> bool {
    if has_background_operator(command) {
        return true;
    }
    let lower = command.to_ascii_lowercase();
    BACKGROUND_COMMAND_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
}

/// Lowercase substrings that mean "detached from this call", portable across
/// the shells these hosts run.
const BACKGROUND_COMMAND_MARKERS: [&str; 3] = ["nohup ", "start-process ", "start-job "];

fn split_shell_segments(command: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut characters = shell_active_chars(command).peekable();
    while let Some((character, active)) = characters.next() {
        if !active {
            current.push(character);
            continue;
        }
        match character {
            '\n' | ';' => segments.push(std::mem::take(&mut current)),
            '&' | '|' => {
                if characters
                    .peek()
                    .is_some_and(|(next, next_active)| *next_active && *next == character)
                {
                    characters.next();
                }
                segments.push(std::mem::take(&mut current));
            }
            _ => current.push(character),
        }
    }
    segments.push(current);
    segments.retain(|segment| !segment.trim().is_empty());
    segments
}

/// Some whitelisted verbs carry flags that turn them into writers. `find` can
/// delete or exec, and `sed -n` still edits in place under `-i`. Keep these
/// per-verb: a blanket `-i` denylist would fence the very common `grep -i`.
///
/// Match FLAGS, not substrings. `sed -n '1,5p' my-input.txt` reads a file whose
/// NAME contains `-i`, and `find . -path './src-exec/*'` names a directory —
/// the old `segment.contains("-i")` fenced both.
fn read_only_verb_flags_are_safe(segment: &str) -> bool {
    let flags = || {
        segment
            .split_whitespace()
            .map(|token| token.trim_matches(['\'', '"']))
            .filter(|token| token.starts_with('-') && *token != "-" && *token != "--")
    };
    if segment.starts_with("find") {
        return !flags().any(|token| {
            matches!(token, "-delete" | "-exec" | "-execdir" | "-ok" | "-okdir" | "-fls")
                || token.starts_with("-fprint")
        });
    }
    if segment.starts_with("sed") {
        return !flags().any(|token| match token.strip_prefix("--") {
            Some(long) => long.starts_with("in-place"),
            // A short cluster: `-i`, `-i.bak`, `-ni`. Any `i` before the
            // optional in-place suffix rewrites the file.
            None => token
                .trim_start_matches('-')
                .split(['.', '='])
                .next()
                .is_some_and(|cluster| cluster.contains('i')),
        });
    }
    true
}

fn bash_segment_is_read_only(segment: &str) -> bool {
    // A redirect that survived stripping writes somewhere real — but only
    // outside quotes.
    if contains_active(segment, &['>', '&']) {
        return false;
    }
    let lower = segment.trim().to_ascii_lowercase();
    // M52b-R1: forge/git queries (`gh run view`, `gh pr checks`, `git log`,
    // `git fetch`) are probes by structure. The completion classifier and this
    // admission check share one predicate, so a probe can never be classified
    // as read-only and then fenced behind a receipt bash cannot satisfy.
    if codefactory_agent_core::is_forge_query_segment(&lower) {
        return true;
    }
    READ_ONLY_BASH_VERBS.iter().any(|verb| {
        (lower == *verb
            || lower
                .strip_prefix(verb)
                .is_some_and(|suffix| suffix.chars().next().is_some_and(char::is_whitespace)))
            && read_only_verb_flags_are_safe(&lower)
    })
}

fn bash_segment_is_strict_mode_prelude(segment: &str) -> bool {
    matches!(
        segment.trim().to_ascii_lowercase().as_str(),
        "set -e"
            | "set -u"
            | "set -eu"
            | "set -ue"
            | "set -o pipefail"
            | "set -euo pipefail"
            | "set -ueo pipefail"
    )
}

/// Agents routinely probe a repository with compound read-only pipelines such
/// as `cd repo && ls src 2>/dev/null | head -50`. Rejecting every command that
/// merely contains `&`, `>` or `;` pushed those probes into the mutation
/// branch, where bash can never supply the observation contract the receipt
/// gate demands, so the tool call settled as `Waiting` and stranded the turn.
/// Segment the command instead and keep it read-only only when *every* segment
/// is an explicitly read-only verb; anything unrecognized still fences it.
fn bash_is_explicit_read_only(command: &str) -> bool {
    // β (2026-09-28): a review-only turn must still be able to run the
    // project's own tests and hand back the evidence. A plain
    // test-runner invocation writes nothing to the repository.
    // Known gap (PR follow-up): the classifier cannot yet tell a
    // snapshot-updating variant (e.g. `... -u`) apart from a plain
    // run.
    bash_read_only_segments(command, codefactory_agent_core::is_project_test_command)
}

fn bash_read_only_segments(command: &str, is_check: impl Fn(&str) -> bool) -> bool {
    if contains_command_substitution(command) {
        return false;
    }
    let normalized = strip_discarded_redirects(command);
    if has_background_operator(&normalized) {
        return false;
    }
    let segments = split_shell_segments(&normalized);
    !segments.is_empty()
        && segments.iter().enumerate().all(|(index, segment)| {
            bash_segment_is_read_only(segment)
                || (index == 0 && bash_segment_is_strict_mode_prelude(segment))
                || is_check(segment)
        })
}

fn bash_action_command<'a>(name: &str, args: &'a serde_json::Value) -> Option<&'a str> {
    if name == "bash" { args.get("command")?.as_str() } else { None }
}

// Only fold separators in simple argument lists. Quoting, escapes,
// expansion, redirection, comments and line breaks retain byte identity.
// Never rewrite what is dispatched, displayed or saved in the journal.
fn shell_replay_key(command: &str) -> std::borrow::Cow<'_, str> {
    if (command.contains("  ") || command.contains('\t')
        || command.starts_with(' ') || command.ends_with(' '))
        && command.bytes().all(|c| c.is_ascii_alphanumeric()
            || matches!(c, b' ' | b'\t' | b'.' | b'/' | b'_' | b'-' | b'&'))
    {
        command.split_ascii_whitespace().collect::<Vec<_>>().join(" ").into()
    } else {
        command.into()
    }
}

/// A fresh read may observe intervening changes. Guard writes and opaque
/// scripts only when the stream retries the same command.
pub(super) fn same_bash_write(
    name: &str,
    completed: &serde_json::Value,
    retry: &serde_json::Value,
) -> bool {
    let Some(command) = bash_action_command(name, completed) else {
        return false;
    };
    if !bash_action_command(name, retry).is_some_and(|next| shell_replay_key(next) == shell_replay_key(command)) {
        return false;
    }
    let (_, kind) = desktop_command_and_kind(name, completed);
    native_requires_mutation_receipt(name, completed, &kind)
        || bash_needs_replay_guard(command)
}

// Completion kinds describe evidence, not side effects. A verification can
// run an export before a check. Stream and process retries must agree on
// which commands can be repeated without consulting a previous result.
fn bash_needs_replay_guard(command: &str) -> bool {
    bash_replay_guard(command, false)
}

fn bash_replay_guard(command: &str, allow_live_queries: bool) -> bool {
    // Process substitutions run a nested command even under a read-only
    // outer verb. Do this before the segmenter's read-only short circuit.
    let mut chars = shell_active_chars(command).peekable();
    while let Some((ch, active)) = chars.next() {
        if active && matches!(ch, '<' | '>') && chars.peek() == Some(&('(', true)) {
            return true;
        }
    }
    !bash_read_only_segments(command, |segment| {
        // A runner name in an argument (e.g. export.py pytest) is not a
        // test invocation. Do not let a check mask a redirected write.
        !contains_active(segment, &['>', '<', '&'])
            && (segment.split_whitespace().next() == Some("test")
                || codefactory_agent_core::starts_project_test_command(segment)
                || (allow_live_queries && literal_live_query(segment)))
    })
}

// Only exempt a literal live query, never a script that happens to contain
// one. The broader "functional probe" class also includes writes and downloads.
fn literal_live_query(segment: &str) -> bool {
    let words = segment.split_whitespace().collect::<Vec<_>>();
    match words.as_slice() {
        ["redis-cli", "GET", _] | ["redis-cli", "-h", "127.0.0.1" | "localhost", "GET", _] => true,
        ["curl", flags @ .., url] => {
            let mut flags = flags.iter();
            while let Some(&flag) = flags.next() {
                if flag == "--max-time" {
                    if !flags.next().and_then(|n| n.parse::<u32>().ok()).is_some_and(|n| n > 0) {
                        return false;
                    }
                } else if !flag.strip_prefix('-').is_some_and(|opts| {
                    !opts.is_empty() && opts.chars().all(|c| "fsSLI".contains(c))
                }) {
                    return false;
                }
            }
            let url = ['\'', '"'].into_iter().find_map(|q| {
                url.strip_prefix(q)?.strip_suffix(q)
            }).unwrap_or(url);
            (url.starts_with("http://") || url.starts_with("https://"))
                && !url.contains(['\'', '"', '$', '`', '\\'])
        }
        _ => false,
    }
}

fn bash_needs_restart_guard(name: &str, args: &serde_json::Value, kind: &ToolKind) -> bool {
    let Some(command) = bash_action_command(name, args) else {
        return false;
    };
    // A final check can mask an opaque script or a write in an earlier
    // segment. Require positive evidence for *every* segment, just as for
    // a stream retry. Keep plain live queries fresh across process exits.
    bash_replay_guard(command, matches!(kind, ToolKind::FunctionalProbe { .. }))
}

// Use the dispatch classification for provider-id collisions too.
// A model may ask for the same side effect under a fresh id after a wait.
// Live probes and ordinary reads must still reach the tool.
pub(super) fn is_receipt_wake(
    session: &str, root: &str, run: &str, name: &str, args: &serde_json::Value,
) -> bool {
    if matches!(name, "write_file" | "edit_file") {
        return super::thin_restart::is_file_wake(session, root, run, name);
    }
    if !super::thin_restart::is_model_wake(session, root, run) {
        return false;
    }
    let (_, kind) = desktop_command_and_kind(name, args);
    if name == "bash" {
        return native_requires_mutation_receipt(name, args, &kind) || bash_needs_restart_guard(name, args, &kind);
    }
    // Unknown/MCP tools have no native journal contract. Live reads must
    // not inherit the conservative mutation default used at dispatch.
    name != "view_image" && !matches!(kind, ToolKind::ReadOnly)
        && native_requires_mutation_receipt(name, args, &kind)
        && crate::tools::all_definitions().iter().any(|d| d.function.name == name)
}

// Keep the sequence of replacements and every non-default value. The executor
// accepts empty single-edit fields alongside a real batch. For older receipts
// look up both schema spellings of the whole batch, never a subset of its ops.
fn batch_edit_keys(
    args: &serde_json::Value,
    keys: &impl Fn(&serde_json::Value) -> (String, String),
) -> Vec<(String, String)> {
    let mut variants = Vec::new();
    let mut form = args.clone();
    for defaults in [Some(false), Some(true), None] {
        form["edits"] = args["edits"].clone();
        if let Some(explicit) = defaults {
            for op in form["edits"].as_array_mut().into_iter().flatten() {
                if op["replace_all"] != true {
                    if explicit {
                        op["replace_all"] = false.into();
                    } else if let Some(map) = op.as_object_mut() {
                        map.remove("replace_all");
                    }
                }
            }
        }
        for placeholder in [None, Some(serde_json::json!("")), Some(serde_json::Value::Null)] {
            for field in ["old_string", "new_string"] {
                if let Some(value) = &placeholder {
                    form[field] = value.clone();
                } else if let Some(map) = form.as_object_mut() {
                    map.remove(field);
                }
            }
            if args["replace_all"] != true {
                if let Some(map) = form.as_object_mut() {
                    map.remove("replace_all");
                }
                variants.push(keys(&form));
                form["replace_all"] = false.into();
            }
            variants.push(keys(&form));
        }
    }
    variants
}

// Match the exact action and supported historical spellings. Strict
// providers can fill in unused empty fields or an explicit default.
async fn mutation_identity(
    db: &mut sqlx::SqliteConnection,
    objective: &str,
    binding: &str,
    generation: i64,
    cwd: &Path,
    name: &str,
    args: &serde_json::Value,
    native: bool,
) -> Result<(String, String), sqlx::Error> {
    let cwd = cwd.to_string_lossy();
    let generation = generation.to_string();
    let keys = |value: &serde_json::Value| {
        let action = opaque_digest(&[name, &canonical_json(value), &cwd, binding, &generation]);
        let key = opaque_digest(&[objective, &action, binding, &generation]);
        (action, key)
    };
    let original = keys(args);
    if !native || name != "edit_file" || crate::tools::edit::plan_from_args(args).is_err() {
        return Ok(original);
    }
    let (fallback, variants) = if args["edits"].as_array().is_some_and(|batch| !batch.is_empty()) {
        // New batches use a stable default spelling even for a mixture of
        // explicit and implicit defaults on individual operations.
        let mut variants = batch_edit_keys(args, &keys);
        let canonical = variants[0].clone();
        variants.push(original);
        (canonical, variants)
    } else {
        let mut form = args.clone();
        let mut variants = Vec::with_capacity(6);
        let replace_all = args["replace_all"] == true;
        for placeholder in [None, Some(serde_json::json!([])), Some(serde_json::Value::Null)] {
            if let Some(value) = placeholder {
                form["edits"] = value;
            } else if let Some(map) = form.as_object_mut() {
                map.remove("edits");
            }
            form["replace_all"] = replace_all.into();
            variants.push(keys(&form));
            if !replace_all {
                if let Some(map) = form.as_object_mut() {
                    map.remove("replace_all");
                }
                variants.push(keys(&form));
            }
        }
        (original, variants)
    };
    let existing = sqlx::query_as::<_, (String, String)>(
        "SELECT action_fingerprint, idempotency_key FROM side_effect_receipts
         WHERE objective_id=? AND binding_id=? AND (action_fingerprint, idempotency_key) IN
           (SELECT json_extract(value,'$[0]'), json_extract(value,'$[1]') FROM json_each(?))
         ORDER BY observed_at DESC, id DESC LIMIT 1",
    )
    .bind(objective)
    .bind(binding)
    .bind(serde_json::json!(variants).to_string())
    .fetch_optional(&mut *db)
    .await?;
    if existing.is_none() && args["edits"].as_array().is_some_and(|ops| ops.len() > 1) {
        // An older provider could mix explicit and implicit defaults in one
        // batch. Recover that spelling from the linked call instead of trying
        // 2^N combinations. Never trust an incomplete or redacted preview:
        // both original hashes must match the receipt before comparing edits.
        let old = sqlx::query_as::<_, (String, String, String)>(
            "SELECT r.action_fingerprint, r.idempotency_key,
                    COALESCE(json_extract(decl.value,'$.function.arguments'), t.arguments)
             FROM side_effect_receipts r
             JOIN side_effect_observation_contracts c ON c.receipt_id=r.id
             JOIN tool_recovery_call_links l ON l.receipt_id=r.id
             JOIN tool_calls t ON t.id=l.tool_call_id AND t.action_signature=r.action_fingerprint
             JOIN messages m ON m.id=t.message_id
             LEFT JOIN json_each(CASE WHEN json_valid(m.tool_calls) THEN m.tool_calls END) decl
                ON t.id=m.session_id||':'||json_extract(decl.value,'$.id')
               AND t.tool_name=json_extract(decl.value,'$.function.name')
             WHERE r.objective_id=? AND r.binding_id=? AND t.tool_name='edit_file'
               AND json_extract(c.safe_locator_json,'$.workspace_digest') IS NULL
             ORDER BY r.observed_at DESC, r.id DESC",
        )
        .bind(objective)
        .bind(binding)
        .fetch_all(&mut *db)
        .await?;
        for (action, key, raw) in old {
            let Ok(prior) = serde_json::from_str::<serde_json::Value>(&raw) else { continue };
            let stored = (action, key);
            if prior["edits"].as_array().map(Vec::len) == args["edits"].as_array().map(Vec::len)
                && keys(&prior) == stored && crate::tools::edit::plan_from_args(&prior).is_ok()
                && batch_edit_keys(&prior, &keys)[0] == fallback
            {
                return Ok(stored);
            }
        }
    }
    Ok(existing.unwrap_or(fallback))
}

// Only defer the argument verdict when this exact bound edit has evidence
// of its output in the live workspace. Permission and dispatch checks still run.
async fn applied_edit(
    db: &sqlx::SqlitePool,
    ctx: &ToolCtx,
    args: &serde_json::Value,
) -> Option<bool> {
    let (query, resource) = if let Some(task) = ctx.task_id.as_deref() {
        ("SELECT b.objective_id, b.id, b.resource_generation
          FROM objective_bindings b JOIN task_runs t ON t.objective_id=b.objective_id
          WHERE b.domain='task' AND b.resource_kind='task_run' AND b.resource_id=t.id AND t.id=?
          ORDER BY b.resource_generation DESC LIMIT 1", task)
    } else {
        ("SELECT b.objective_id, b.id, b.resource_generation
          FROM objective_bindings b JOIN chat_turn_state t ON t.objective_id=b.objective_id
          WHERE b.domain='chat' AND b.resource_kind='chat_root_turn'
            AND b.resource_id=t.root_turn_id AND t.root_turn_id=?
          ORDER BY b.resource_generation DESC LIMIT 1", ctx.root_turn_id.as_deref()?)
    };
    let (objective, binding, generation) = sqlx::query_as::<_, (String, String, i64)>(query)
        .bind(resource)
        .fetch_optional(db)
        .await.ok()??;
    let mut conn = db.acquire().await.ok()?;
    let (action, key) = mutation_identity(
        &mut conn, &objective, &binding, generation, &ctx.working_directory, "edit_file", args, true,
    ).await.ok()?;
    let (locator, expected) = sqlx::query_as::<_, (String, String)>(
        "SELECT c.safe_locator_json, c.expected_postcondition_digest
         FROM side_effect_receipts r JOIN side_effect_observation_contracts c
           ON c.receipt_id=r.id AND c.binding_id=r.binding_id AND c.objective_id=r.objective_id
             AND c.action_fingerprint=r.action_fingerprint
         WHERE r.objective_id=? AND r.binding_id=? AND r.action_fingerprint=? AND r.idempotency_key=?
           AND r.status IN ('started','unknown','committed','reconciled')
           AND c.operation_domain='tool_file' AND c.observer_kind='file_content_sha256_v1'",
    )
    .bind(objective)
    .bind(binding)
    .bind(action)
    .bind(key)
    .fetch_optional(&mut *conn)
    .await.ok()??;
    drop(conn);
    Some(file_output_matches(&ctx.working_directory, args, &locator, &expected).await)
}

pub(super) fn thin_write_action(
    session: &str, root: &str, name: &str, args: &serde_json::Value,
) -> (String, serde_json::Value, String, Option<String>) {
    // Match the exact pre-upgrade key as well as the separator-insensitive
    // key. A timeout or description is not part of the executed command.
    let digest = |v: &serde_json::Value| opaque_digest(&[session, root, name, &canonical_json(v)]);
    // Both PPTX parsers default an absent/null output to the source. Keep
    // all three pre-upgrade digests, without resolving or folding paths.
    if matches!(name, "edit_pptx" | "format_pptx") && args["path"].is_string()
        && (args["out_path"].is_null() || args["out_path"] == args["path"])
    {
        let mut form = args.clone();
        form["out_path"] = args["path"].clone();
        let explicit = digest(&form);
        form["out_path"] = serde_json::Value::Null;
        let null = digest(&form);
        if let Some(map) = form.as_object_mut() {
            map.remove("out_path");
        }
        return (digest(&form), form, explicit, Some(null));
    }
    // The single-edit parser defaults replace_all to false. Older
    // receipts can carry either spelling. Never merge a true replacement,
    // a batch or a change to the actual edit.
    if name == "edit_file" && args.get("edits").is_none()
        && args["old_string"].is_string() && args["new_string"].is_string()
        && args.get("replace_all").is_none_or(|v| v.as_bool() == Some(false))
    {
        let mut implicit = args.clone();
        if let Some(map) = implicit.as_object_mut() {
            map.remove("replace_all");
        }
        let mut explicit = implicit.clone();
        explicit["replace_all"] = false.into();
        return (digest(&implicit), implicit, digest(&explicit), None);
    }
    let Some(command) = bash_action_command(name, args) else {
        let action = digest(args);
        return (action.clone(), args.clone(), action, None);
    };
    let identity = serde_json::json!({ "command": command });
    let exact = digest(&identity);
    let action = match shell_replay_key(command) {
        std::borrow::Cow::Borrowed(_) => exact.clone(),
        key => digest(&serde_json::json!({ "command": key })),
    };
    (action, identity, exact, None)
}

fn current_digest(path: &Path) -> Option<String> {
    use std::io::Read;
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.read(true).open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let mut hash = Sha256::new();
    if std::io::copy(&mut file.take(meta.len().saturating_add(1)), &mut hash).ok()? != meta.len() {
        return None;
    }
    Some(format!("sha256:{:x}", hash.finalize()))
}

// Reuse the same lease inventory as the native browser tool. Match only
// its verified first line, never a handle mentioned in untrusted page data.
// Some(false) permits normal admission of a new handle, not a page action.
fn browser_handle_live(
    owner: &str, action: &str, content: &str, leases: &[crate::tools::browser_session::BrowserSessionView],
) -> Option<bool> {
    let header = content.lines().next()?;
    let (id, kind) = match action {
        "open" => (header.strip_prefix("Managed browser session: ")?, "managed"),
        "attach" => (
            header.strip_prefix("Attached user Chrome session: ")?
                .strip_suffix(". Closing this session only detaches CodeFactory.")?,
            "attached_chrome",
        ),
        _ => return None,
    };
    let prefix: String = owner.chars().filter(char::is_ascii_alphanumeric).take(20).collect();
    let suffix = id.strip_prefix(&format!("codefactory-{prefix}-"))?;
    if uuid::Uuid::parse_str(suffix).ok()?.to_string() != suffix {
        return None;
    }
    let Some(lease) = leases.iter().find(|x| x.session_id == id) else {
        return Some(false);
    };
    if lease.owner_session_id.as_deref() != Some(owner) || lease.task_id.is_some() || lease.kind != kind {
        return None;
    }
    if lease.expired { return Some(false); }
    (lease.status == "active").then_some(true)
}

fn office_output(name: &str, args: &serde_json::Value) -> Option<String> {
    let path = match name {
        "edit_pptx" | "format_pptx" if !args["out_path"].is_null() => &args["out_path"],
        "edit_pptx" | "format_pptx" | "write_docx" | "write_pptx" | "edit_xlsx" => &args["path"],
        _ => return None,
    };
    path.as_str().map(str::to_owned)
}

// Only successful native writes by admitted owners of this root are evidence.
// An edit supersedes a write to the same file. A replay never supersedes either.
// Inspect the original declaration because tool_calls.arguments is only a preview.
pub(crate) async fn restart_files_current(
    db: &sqlx::SqlitePool, session: &str, root: &str, run: &str, cwd: &Path,
) -> sqlx::Result<bool> {
    Ok(restart_file_proofs(db, session, root, run, cwd).await?.is_some())
}

// Only a native target + digest pair can authorize changed attachment bytes.
// A legacy write or a fresh restart can pass preflight without proving any.
pub(crate) type RestartFiles = std::collections::HashMap<std::path::PathBuf, String>;

pub(crate) async fn restart_file_proofs(
    db: &sqlx::SqlitePool, session: &str, root: &str, run: &str, cwd: &Path,
) -> sqlx::Result<Option<RestartFiles>> {
    // Before restart only completed predecessors count. Inside an admitted
    // model wake a later call can repeat the current executor's own edit.
    // Match the same owners used to select that receipt in preflight.
    let wake = super::thin_restart::is_model_wake(session, root, run);
    let owners = if wake {
        super::thin_restart::receipt_owners(true)
    } else {
        "chat_run_controls current JOIN chat_run_controls old
           ON old.session_id=current.session_id AND old.root_turn_id=current.root_turn_id
          AND old.objective_id=current.objective_id AND old.rowid<current.rowid
          AND old.status='completed' AND old.settled_at IS NOT NULL"
    };
    let rows = sqlx::query(&format!(
        "SELECT t.tool_name, json_extract(t.metadata,'$.write_owner') AS owner,
                json_extract(t.metadata,'$.native_file') AS proof,
                json_extract(decl.value,'$.function.arguments') AS args
         FROM {owners}
         JOIN messages m ON m.session_id=old.session_id AND m.role='assistant'
         JOIN tool_calls t ON t.message_id=m.id
         LEFT JOIN json_each(m.tool_calls) decl
           ON t.id=m.session_id||':'||json_extract(decl.value,'$.id')
              AND t.tool_name=json_extract(decl.value,'$.function.name')
         WHERE current.session_id=? AND current.root_turn_id=? AND current.run_instance_id=?
           AND t.status='done' AND t.tool_name IN ('write_file','edit_file','write_docx',
                'write_pptx','edit_pptx','format_pptx','edit_xlsx')
           AND json_extract(t.metadata,'$.write_owner.run')=old.run_instance_id
           AND COALESCE(json_extract(t.metadata,'$.receipt_replayed'),0)=0
         ORDER BY m.seq DESC, decl.key DESC"
    )).bind(session).bind(root).bind(run).fetch_all(db).await?;
    if rows.is_empty() {
        // A fresh restart may have no outputs. A wake replay must have
        // an actual completed write, even if an earlier replay was recorded.
        return Ok((!wake).then(RestartFiles::new));
    }
    // Never hold the SQLite write lock or block the executor while reading files.
    let (session, root, cwd) = (session.to_owned(), root.to_owned(), cwd.to_owned());
    Ok(tokio::task::spawn_blocking(move || {
        let workspace = cwd.canonicalize().ok()?;
        let directory = bytes_digest(cwd.as_os_str().as_encoded_bytes());
        let mut seen = HashSet::new();
        let mut files = RestartFiles::new();
        for row in rows {
            let name: &str = row.try_get("tool_name").ok()?;
            let owner: serde_json::Value = serde_json::from_str(row.try_get("owner").ok()?).ok()?;
            let args: serde_json::Value = serde_json::from_str(row.try_get("args").ok()?).ok()?;
            let office = office_output(name, &args);
            let requested = office.as_deref().or_else(|| args["path"].as_str())?;
            let path = crate::tools::workspace_path::resolve_existing(&cwd, requested).ok()?;
            if owner["cwd"].as_str()? != directory || !path.is_file() {
                return None;
            }
            // Validate the original target BEFORE deduplication. Otherwise replacing
            // a with a symlink to b could silently hide a missing output.
            let proof = row.try_get::<Option<&str>,_>("proof").ok()?
                .map(serde_json::from_str::<serde_json::Value>).transpose().ok()?.unwrap_or_default();
            if proof.is_null() {
                if workspace.join(requested) != path {
                    return None;
                }
            } else if proof["target"].as_str()? != bytes_digest(path.as_os_str().as_encoded_bytes()) {
                return None;
            }
            if !seen.insert(path.clone()) {
                continue;
            }
            let expected = if proof.is_null() {
                // Compatibility with interrupted pre-upgrade writes. Redacted
                // arguments and old edits cannot independently prove the bytes.
                if name != "write_file" || owner["action"].as_str()? != thin_write_action(&session, &root, name, &args).0 {
                    return None;
                }
                bytes_digest(args["content"].as_str()?.as_bytes())
            } else {
                proof["expected"].as_str()?.to_owned()
            };
            if current_digest(&path)? != expected {
                return None;
            }
            if !proof.is_null() {
                files.insert(path, expected);
            }
        }
        Some(files)
    }).await.ok().flatten())
}

/// Completion evidence and durable side-effect admission answer different
/// questions. A background service remains `BackgroundServiceStart`, a POST
/// probe may remain `RuntimeProbe`, and both still require an Objective-bound
/// receipt before dispatch.
fn native_requires_mutation_receipt(
    tool_name: &str,
    args: &serde_json::Value,
    completion_kind: &ToolKind,
) -> bool {
    match tool_name {
        "bash" => {
            let command = args
                .get("command")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            if bash_has_explicit_external_mutation(command) {
                return true;
            }
            match completion_kind {
                ToolKind::Mutation | ToolKind::BackgroundServiceStart => true,
                ToolKind::Verification
                | ToolKind::RuntimeProbe
                | ToolKind::FunctionalProbe { .. } => false,
                ToolKind::ReadOnly => !bash_is_explicit_read_only(command),
            }
        }
        "browser_session" => !matches!(
            args.get("action").and_then(serde_json::Value::as_str),
            Some("snapshot" | "tabs" | "read" | "find")
        ),
        "read_file" | "glob" | "grep" | "kb_search" | "kb_get_chunk" | "read_pptx"
        | "skill_list" | "skill_search" | "read_xlsx" | "pm_observe" => false,
        // update_plan mutates only CodeFactory's transactional control-plane
        // projection. A rejected schema/plan revision is known not-applied;
        // treating it as an unobservable external effect creates a false
        // `unknown` receipt that poisons every later tool in the Objective.
        "update_plan" => false,
        // Same shape: a transactional row in CodeFactory's own database, and a
        // refused save is known not-applied.
        "memory_save" => false,
        _ => true,
    }
}

fn requires_managed_git_workspace(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "bash"
            | "write_file"
            | "edit_file"
            | "write_pptx"
            | "edit_pptx"
            | "format_pptx"
            | "write_docx"
            | "edit_xlsx"
            | "deliver_changes"
    )
}

/// `click` and `press` can submit forms, publish content, place orders or
/// delete data. A DOM ref and a successful CDP send do not make either action
/// observable after a crash, so require the caller to name a deterministic
/// URL postcondition before the outer receipt is created. The raw URL remains
/// in the normalized tool call/ephemeral browser lease; the Browser recovery
/// contract persists only its digest.
fn browser_has_observation_contract(args: &serde_json::Value) -> bool {
    match args.get("action").and_then(serde_json::Value::as_str) {
        Some("click" | "press") => args
            .get("expected_url")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|url| {
                let Ok(url) = reqwest::Url::parse(url) else {
                    return false;
                };
                matches!(url.scheme(), "http" | "https")
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none()
            }),
        // `fill` is observed by the exact target/value digest; lifecycle and
        // file actions have deterministic resource/file observers.
        Some("open" | "attach" | "select_tab" | "close" | "fill" | "screenshot") => true,
        Some("snapshot" | "tabs") => true,
        _ => false,
    }
}

fn digest_hex(parts: &[&str]) -> String {
    opaque_digest(parts)
        .strip_prefix("sha256:")
        .expect("opaque digest prefix")
        .to_string()
}

fn browser_observation_plan(
    args: &serde_json::Value,
    receipt_id: &str,
    resource_id: &str,
    working_directory: &std::path::Path,
) -> Option<BrowserObservationPlan> {
    use super::browser_recovery::{BrowserAction, BrowserObserverKind};

    let action = args.get("action")?.as_str()?;
    let supplied_session = args.get("session_id").and_then(serde_json::Value::as_str);
    let session_id = match action {
        "open" | "attach" => format!(
            "codefactory-receipt-{}",
            digest_hex(&["browser_session", receipt_id, resource_id])
        ),
        _ => supplied_session?.to_string(),
    };
    let session_digest = digest_hex(&["browser_session_id", &session_id]);
    let mut locator = serde_json::Map::new();
    locator.insert("session_digest".into(), session_digest.into());

    let (action, observer_kind, precondition, expected) = match action {
        "click" => {
            let target = args.get("target")?.as_str()?;
            let expected_url = args.get("expected_url")?.as_str()?;
            locator.insert(
                "target_digest".into(),
                digest_hex(&["target", target]).into(),
            );
            (
                BrowserAction::Click,
                BrowserObserverKind::PageDigest,
                None,
                Some(digest_hex(&["page_url", expected_url])),
            )
        }
        "fill" => {
            let target = args.get("target")?.as_str()?;
            let text = args.get("text")?.as_str()?;
            locator.insert(
                "target_digest".into(),
                digest_hex(&["target", target]).into(),
            );
            (
                BrowserAction::Fill,
                BrowserObserverKind::ElementDigest,
                None,
                Some(digest_hex(&["fill_value", target, text])),
            )
        }
        "press" => {
            let key = args
                .get("text")
                .and_then(serde_json::Value::as_str)
                .or_else(|| args.get("target").and_then(serde_json::Value::as_str))?;
            let expected_url = args.get("expected_url")?.as_str()?;
            locator.insert(
                "focus_digest".into(),
                digest_hex(&["focus_key", key]).into(),
            );
            (
                BrowserAction::Press,
                BrowserObserverKind::PageDigest,
                None,
                Some(digest_hex(&["page_url", expected_url])),
            )
        }
        "open" => {
            let url = args.get("url")?.as_str()?;
            (
                BrowserAction::Open,
                BrowserObserverKind::PageDigest,
                None,
                Some(digest_hex(&["page_url", url])),
            )
        }
        "attach" => (
            BrowserAction::Attach,
            BrowserObserverKind::SessionPresence,
            None,
            Some(digest_hex(&["session_present", &session_id])),
        ),
        "select_tab" => {
            let target = args.get("target")?.as_str()?;
            locator.insert("tab_digest".into(), digest_hex(&["tab", target]).into());
            (
                BrowserAction::SelectTab,
                BrowserObserverKind::TabDigest,
                None,
                Some(digest_hex(&["selected_tab", &session_id, target])),
            )
        }
        "close" => (
            BrowserAction::Close,
            BrowserObserverKind::SessionPresence,
            Some(digest_hex(&["session_present", &session_id])),
            Some(digest_hex(&["session_absent", &session_id])),
        ),
        "screenshot" => {
            let path = args.get("path")?.as_str()?;
            locator.insert("path_digest".into(), digest_hex(&["path", path]).into());
            let screenshot_path = working_directory.join(path);
            let precondition = std::fs::read(screenshot_path).ok().map(|bytes| {
                use sha2::Digest;
                format!("{:x}", sha2::Sha256::digest(bytes))
            });
            (
                BrowserAction::Screenshot,
                BrowserObserverKind::WorkspaceFileSha256,
                precondition,
                None,
            )
        }
        _ => return None,
    };
    Some(BrowserObservationPlan {
        action,
        session_id,
        observer_kind,
        safe_locator_json: serde_json::Value::Object(locator).to_string(),
        precondition_digest: precondition,
        expected_postcondition_digest: expected,
    })
}

/// The same wait, with a named cause attached.
///
/// `external_state_uncertain` used to arrive as one opaque sentence, so a loop
/// around it left no trace of WHICH prior effect was still unsettled or how
/// long it had been that way — on 2026-09-08 four Objectives cycled through
/// this fence and the transcript could not distinguish one round from the next.
/// The detail rides in `metadata`, which is machine-readable and never shown to
/// the user as prose.
fn waiting_result_with_detail(
    command: &str,
    kind: ToolKind,
    code: &str,
    detail: serde_json::Value,
) -> ToolInvocationResult {
    let mut result = waiting_result(command, kind, code);
    if let Some(serde_json::Value::Object(metadata)) = result.metadata.as_mut() {
        metadata.insert("blocked_by".into(), detail);
    }
    result
}

fn waiting_result(command: &str, kind: ToolKind, code: &str) -> ToolInvocationResult {
    let (content, next_action) = match code {
        // Naming the family matters: the old wording described the gate rather
        // than the way out, so an agent that hit it re-issued the same command
        // and burned the Objective's recovery budget on a verdict that could
        // never change. What remains fenced here writes somewhere this machine
        // cannot read back — a remote branch, a registry, a cluster, another
        // host, an HTTP request carrying a body — or forks into the background.
        "tool_observation_contract_missing" => (
            "该操作的效果落在本机之外或脱离前台（远端推送、发布、集群写入、带请求体的网络写入、后台进程），没有可验证的观察契约，系统未执行；\
可行方向是改用带持久回执的专用工具（如 deliver_changes），或改成先写入工作区文件再核对的形式。",
            "replan_observable_tool",
        ),
        "tool_result_unknown" => ("", "inspect_preserved_work"),
        "mutation_permit_lost" => (
            "旧执行权已失效，操作未发出；系统将使用当前目标租约继续。",
            "resume_current_objective",
        ),
        _ => (
            "外部变更未再次发出；系统将核对持久化状态后自动继续。",
            "observe_only_reconcile",
        ),
    };
    ToolInvocationResult {
        content: if code == "tool_result_unknown" {
            super::failure_summary::plain_failure_reason(Some("provider_reconciliation_unsafe"))
        } else {
            content.into()
        },
        is_error: false,
        status: ToolExecutionStatus::Waiting,
        command: command.to_string(),
        kind,
        return_code: None,
        stdout: String::new(),
        stderr: String::new(),
        error: None,
        metadata: Some(serde_json::json!({
            "code": code,
            "recoverable": code != "tool_result_unknown",
            "next_action": next_action,
            "system_owned": true,
        })),
        next_working_directory: None,
        duration_ms: 0,
    }
}

/// An ordinary, agent-visible tool failure for a call the system
/// deterministically will not execute (R1/R2).
///
/// Deliberately NOT `ToolExecutionStatus::Waiting`: `Waiting` means "the system
/// owns this and will reconcile it", which is exactly what pushed the Objective
/// into `waiting_system`, queued a `reconcile_then_resume` remediation and spent
/// the recovery budget (5 per signature) on a verdict that could never change.
/// The tool simply did not run, so it returns the shape every other failed tool
/// returns and the agent replans inside the same round.
fn mutation_refusal_result(
    command: &str,
    kind: ToolKind,
    code: &str,
    content: String,
) -> ToolInvocationResult {
    ToolInvocationResult {
        content,
        is_error: true,
        status: ToolExecutionStatus::Error,
        command: command.to_string(),
        kind,
        return_code: None,
        stdout: String::new(),
        stderr: String::new(),
        error: None,
        metadata: Some(serde_json::json!({
            "code": code,
            "recoverable": true,
            "next_action": "replan_without_this_call",
            "system_owned": false,
            "not_executed": true,
        })),
        next_working_directory: None,
        duration_ms: 0,
    }
}

/// R2: the operation genuinely has no way to be observed, so it never ran.
///
/// Say which family this call belongs to — and only that family. The sentence
/// decides what the agent tries next; telling a local file edit that it was a
/// remote push is what made the model reach for a delivery tool it must not
/// call. The safety property is untouched: an unobservable external side effect
/// is still never executed, only the way the verdict travels back changed.
fn unobservable_mutation_refusal(
    is_mcp_tool: bool,
    tool_name: &str,
    command: &str,
) -> (&'static str, String) {
    if is_mcp_tool {
        return (
            "mcp_mutation_without_observation",
            format!(
                "MCP 工具 `{tool_name}` 会改动外部状态，但本机没有可核对的观察契约，未执行。\
请改用工作区内可核对的方式：先把目标内容写入工作区文件，再用 edit_file / write_file 应用改动。"
            ),
        );
    }
    // Only the family that actually applies is mentioned. A sentence that lists
    // every fence ("远端推送、发布、集群写入") is indistinguishable from a wrong
    // one, and the agent acts on the sentence, not on the truth behind it.
    if bash_has_explicit_external_mutation(command) || bash_delivers_to_a_remote_target(command) {
        return (
            "external_mutation_without_observation",
            "这条命令会把改动送到本机之外（远端推送、发布、集群写入、带请求体的网络写入），\
系统无法核对结果，未执行。需要交付动作时请调用 `deliver_changes`（它记录 CI 门禁与持久回执）；\
其他远端写入请改成先写入工作区文件再核对的形式。"
                .to_string(),
        );
    }
    if command_forks_to_background(command) {
        return (
            "background_process_without_observation",
            "这条命令会 fork 到后台进程，效果脱离前台、无法核对，未执行。\
请改成前台同步命令，或换用能提供持久回执的工具。"
                .to_string(),
        );
    }
    (
        "local_mutation_without_observation",
        "这条命令会改动文件，但系统无法核对改动结果，未执行。\
改文件请用 `edit_file` 或 `write_file`（两者都有写入后的字节级校验）；\
需要跑脚本时，请把其中的文件改动单独拆成语义化工具调用。"
            .to_string(),
    )
}

/// The delivery half of `escapes_workspace_observation`'s marker list, mirrored
/// here so the refusal can name the right family. Kept in sync deliberately:
/// these are exactly the commands that reach the observation-contract fence
/// because they write somewhere no local file can attest to.
fn bash_delivers_to_a_remote_target(command: &str) -> bool {
    let lower = command.to_ascii_lowercase();
    [
        "kubectl ",
        "helm ",
        "ssh ",
        "scp ",
        "rsync ",
        "git push",
        "git tag",
        "gh pr create",
        "gh pr merge",
        "gh workflow run",
        "gh release ",
        "npm publish",
        "pnpm publish",
        "cargo publish",
        "docker push",
        "podman push",
        "vercel ",
        "netlify ",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn replay_result(
    command: &str,
    kind: ToolKind,
    observation_state: Option<ObservationState>,
) -> ToolInvocationResult {
    ToolInvocationResult {
        content: "此前相同外部变更已由持久化回执确认完成；未重复执行。".into(),
        is_error: false,
        status: ToolExecutionStatus::Done,
        command: command.to_string(),
        kind,
        return_code: None,
        stdout: String::new(),
        stderr: String::new(),
        error: None,
        metadata: Some(serde_json::json!({
            "receipt_replayed": true,
            "observation_state": observation_state.map(ObservationState::as_str),
            "system_owned": true,
        })),
        next_working_directory: None,
        duration_ms: 0,
    }
}

#[cfg(test)]
mod delivery_wait_tests {
    use super::*;
    use serde_json::json;

    async fn fixture() -> (sqlx::SqlitePool, ToolInvocationResult) {
        let db = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1)
            .connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql("CREATE TABLE thin_delivery_refs(session_id TEXT PRIMARY KEY, branch TEXT, pr_number INTEGER, ceiling TEXT);
            CREATE TABLE thin_delivery_heads(session_id TEXT PRIMARY KEY, branch TEXT, pr_number INTEGER, head_sha TEXT);
            INSERT INTO thin_delivery_refs VALUES ('s','topic',17,'PrOnly');
            INSERT INTO thin_delivery_heads VALUES ('s','topic',17,'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa');")
            .execute(&db).await.unwrap();
        sqlx::raw_sql(include_str!("../../migrations/0023_thin_wait_notes.sql")).execute(&db).await.unwrap();
        let delivery = json!({"state":"delivered", "effective_ceiling":"pr_only",
            "branch":"topic", "commit_sha":"a".repeat(40), "pr_number":17,
            "pr_url":"https://github.com/example/project/pull/17", "ci":{"state":"OPEN"}});
        let output = crate::tools::ToolOutput::ok(delivery.to_string())
            .with_metadata(json!({"delivery_mode":"thin", "delivery":delivery}));
        (db, invocation_from_output(output, "deliver_changes".into(), ToolKind::Mutation))
    }

    #[tokio::test]
    async fn repeated_success_preserves_unattributed_waits() {
        for (root, what, covered) in [
            (Some("turn"), "交付 PR / CI", false),
            (None, "交付 PR / CI", true),
            (Some("previous"), "等你确认目录", true),
            (Some("turn"), "等待部署", true),
        ] {
            let (db, mut result) = fixture().await;
            if covered {
                sqlx::raw_sql("CREATE TABLE background_tasks(session_id,status); INSERT INTO background_tasks VALUES ('s','running')")
                    .execute(&db).await.unwrap();
            }
            sqlx::query("INSERT INTO thin_wait_notes(session_id,root_turn_id,waiting_for,hinted) VALUES ('s',?,?,1)")
                .bind(root).bind(what).execute(&db).await.unwrap();
            let original = result.content.clone();
            for _ in 0..2 {
                apply_delivery_wait(&db, "s", Some("turn"), &mut result).await.unwrap();
                assert_eq!(result.content, original);
                let row: Option<(Option<String>, String, i64)> = sqlx::query_as(
                    "SELECT root_turn_id,waiting_for,hinted FROM thin_wait_notes WHERE session_id='s'")
                    .fetch_optional(&db).await.unwrap();
                assert_eq!(row, Some((root.map(str::to_owned), what.to_owned(), 1)));
            }
        }
    }

    #[tokio::test]
    async fn pr_only_preserves_result() {
        let (db, mut result) = fixture().await;
        let original = result.content.clone();
        apply_delivery_wait(&db, "s", Some("turn"), &mut result).await.unwrap();
        assert_eq!(result.content, original);
    }

    #[tokio::test]
    async fn pr_only_does_not_consume_wait_hint() {
        let (db, mut result) = fixture().await;
        apply_delivery_wait(&db, "s", Some("turn"), &mut result).await.unwrap();
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM thin_wait_notes")
            .fetch_one(&db).await.unwrap(), 0);
    }

    async fn assert_wait(db: &sqlx::SqlitePool, mut result: ToolInvocationResult) {
        let original = result.content.clone();
        apply_delivery_wait(db, "s", Some("turn"), &mut result).await.unwrap();
        assert!(result.content.starts_with(&original) && result.content[original.len()..].contains("180"));
        let note: (String, i64) = sqlx::query_as("SELECT root_turn_id,hinted FROM thin_wait_notes WHERE session_id='s'")
            .fetch_one(db).await.unwrap();
        assert_eq!(note, ("turn".into(), 1));
        let once = result.content.clone();
        apply_delivery_wait(db, "s", Some("turn"), &mut result).await.unwrap();
        assert_eq!(result.content, once);
    }

    #[tokio::test]
    async fn uncertain_or_different_receipts_keep_wait() {
        for (field, value) in [
            ("state", json!("waiting")), ("state", json!("blocked")), ("state", json!("failed")),
            ("state", json!(null)), ("effective_ceiling", json!("off")),
            ("effective_ceiling", json!("through_ci_green")), ("effective_ceiling", json!("through_merge")),
            ("effective_ceiling", json!("through_release")), ("effective_ceiling", json!(null)),
            ("branch", json!("other")), ("commit_sha", json!("b".repeat(40))),
            ("commit_sha", json!(null)), ("pr_number", json!(18)), ("pr_url", json!(null)),
            ("pr_url", json!("https://github.com/example/project/pull/18")),
            ("ci", json!({"state":"CLOSED"})), ("observation_error", json!("timeout")),
        ] {
            let (db, mut result) = fixture().await;
            result.metadata.as_mut().unwrap()["delivery"][field] = value;
            assert_wait(&db, result).await;
        }
        let (db, mut result) = fixture().await;
        result.metadata = None; // identical JSON in content is not a receipt
        assert_wait(&db, result).await;
        for status in [ToolExecutionStatus::Waiting, ToolExecutionStatus::Blocked, ToolExecutionStatus::Error] {
            let (db, mut result) = fixture().await;
            result.status = status;
            assert_wait(&db, result).await;
        }
        let (db, mut result) = fixture().await;
        result.is_error = true;
        assert_wait(&db, result).await;
    }

    #[tokio::test]
    async fn other_work_and_missing_identity_keep_wait() {
        for sql in [
            "UPDATE thin_delivery_heads SET session_id='elsewhere'",
            "UPDATE thin_delivery_heads SET pr_number=19",
            "UPDATE thin_delivery_refs SET ceiling='ThroughMerge'",
            "DROP TABLE thin_delivery_heads",
            "CREATE TABLE thin_external_observations(session_id,pr_number,completed_reason,closeout_queued); INSERT INTO thin_external_observations VALUES ('s',19,NULL,0)",
            "CREATE TABLE thin_external_observations(session_id,pr_number,completed_reason,closeout_queued); INSERT INTO thin_external_observations VALUES ('s',17,'failed',0)",
        ] {
            let (db, result) = fixture().await;
            sqlx::raw_sql(sql).execute(&db).await.unwrap();
            assert_wait(&db, result).await;
        }
    }

    #[tokio::test]
    async fn real_pending_with_background_cover_keeps_wake_source() {
        let (db, mut result) = fixture().await;
        sqlx::raw_sql("CREATE TABLE background_tasks(session_id,status); INSERT INTO background_tasks VALUES ('s','running')")
            .execute(&db).await.unwrap();
        result.status = ToolExecutionStatus::Waiting;
        let original = result.content.clone();
        apply_delivery_wait(&db, "s", Some("turn"), &mut result).await.unwrap();
        assert_eq!(result.content, original);
        assert_eq!(crate::agent::background_tasks::wake_source_cover(&db, "s").await.running_tasks, 1);
    }
}

// Thin writes refs and heads before returning. Neither alone proves success;
// the current native receipt must agree with both. Never infer it from content.
async fn current_pr_only_success(
    db: &sqlx::SqlitePool, session: &str, result: &ToolInvocationResult,
) -> sqlx::Result<bool> {
    let Some(meta) = result.metadata.as_ref() else { return Ok(false) };
    let delivery = &meta["delivery"];
    if result.is_error || result.status != ToolExecutionStatus::Done || result.error.is_some()
        || meta["delivery_mode"] != "thin" || delivery["state"] != "delivered"
        || delivery["effective_ceiling"] != "pr_only" || session.trim().is_empty()
        || delivery["ci"]["state"] == "CLOSED" || !delivery["observation_error"].is_null()
    { return Ok(false); }
    let (Some(branch), Some(sha), Some(number), Some(url)) = (
        delivery["branch"].as_str(), delivery["commit_sha"].as_str(),
        delivery["pr_number"].as_i64(), delivery["pr_url"].as_str(),
    ) else { return Ok(false) };
    let Ok(url) = reqwest::Url::parse(url) else { return Ok(false) };
    let path: Vec<_> = url.path().split('/').collect();
    if branch.trim().is_empty() || number <= 0 || sha.len() != 40
        || !sha.bytes().all(|b| b.is_ascii_hexdigit()) || sha.bytes().all(|b| b == b'0')
        || url.scheme() != "https" || path.len() != 5 || path[1].is_empty() || path[2].is_empty()
        || path[3] != "pull" || path[4] != number.to_string()
    { return Ok(false); }
    // A separate observation (including failed or unfinished closeout) must
    // still go through the ordinary wait and wake-source logic.
    let observations: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='thin_external_observations')")
        .fetch_one(db).await?;
    if observations && sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM thin_external_observations WHERE session_id=?)",
    ).bind(session).fetch_one(db).await? { return Ok(false); }
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM thin_delivery_refs r
        JOIN thin_delivery_heads h USING(session_id,branch,pr_number)
        WHERE r.session_id=? AND r.branch=? AND r.pr_number=? AND h.head_sha=? AND r.ceiling='PrOnly')")
        .bind(session).bind(branch).bind(number).bind(sha).fetch_one(db).await
}

async fn apply_delivery_wait(
    db: &sqlx::SqlitePool, session: &str, root: Option<&str>, result: &mut ToolInvocationResult,
) -> Result<(), ToolError> {
    // Wake coverage suppresses a hint; it does not establish ownership of a note.
    if let Some(hint) = super::thin::external_wait_hint(db, session).await {
        if current_pr_only_success(db, session, result).await.unwrap_or(false) {
            return Ok(());
        }
        super::thin::record_unwatched_wait(db, session, "交付 PR / CI").await
            .map_err(|error| ToolError { message: error.to_string() })?;
        let hinted: Option<i64> = sqlx::query_scalar(
            "UPDATE thin_wait_notes SET hinted=1,root_turn_id=? WHERE session_id=? AND (hinted=0 OR root_turn_id IS NOT ?) RETURNING hinted")
            .bind(root).bind(session).bind(root)
            .fetch_optional(db).await.map_err(|error| ToolError { message: error.to_string() })?;
        if hinted.is_some() { result.content.push_str(&format!("\n{hint}")); }
    }
    Ok(())
}

fn invocation_from_output(
    output: crate::tools::ToolOutput,
    command: String,
    kind: ToolKind,
) -> ToolInvocationResult {
    ToolInvocationResult {
        content: output.content,
        is_error: output.is_error,
        status: match output.status {
            crate::tools::ToolExecutionStatus::Done => ToolExecutionStatus::Done,
            crate::tools::ToolExecutionStatus::Waiting => ToolExecutionStatus::Waiting,
            crate::tools::ToolExecutionStatus::Blocked => ToolExecutionStatus::Blocked,
            crate::tools::ToolExecutionStatus::Error => ToolExecutionStatus::Error,
        },
        command,
        kind,
        return_code: output.return_code,
        stdout: output.stdout,
        stderr: output.stderr,
        error: output.error,
        metadata: output.metadata,
        next_working_directory: None,
        duration_ms: output.duration_ms,
    }
}

/// In-process tool backend for the desktop app. Holds the long-lived handles;
/// per-call context (cwd, session, task, knowledge scope) arrives via [`ToolCtx`].
pub(super) struct DesktopToolBackend {
    /// Owned privately so the loop never sees an `AppHandle`. Absent in the
    /// test config — this struct is constructed only in the (dead-stripped)
    /// provider loops, never in a `#[cfg(test)]` test.
    #[cfg(not(test))]
    pub(super) app: Option<tauri::AppHandle>,
    pub(super) db: sqlx::SqlitePool,
    pub(super) mcp_manager: std::sync::Arc<crate::mcp::McpManager>,
    pub(super) settings: std::sync::Arc<tokio::sync::RwLock<crate::config::settings::Settings>>,
    /// `ToolBackend::classify` is synchronous, so MCP discovery refreshes this
    /// conservative cache. Unknown/missing MCP annotations never downgrade a
    /// connected tool to read-only.
    pub(super) mcp_tool_names: std::sync::Arc<std::sync::RwLock<HashSet<String>>>,
}

/// M160: inspect only the current managed checkout, never the answer text.
async fn pending_workspace_delivery(
    db: &sqlx::SqlitePool, session_id: &str, cwd: &Path, ceiling_enabled: bool,
) -> Result<bool, ToolError> {
    if !ceiling_enabled || !super::fetch_session_delivery_authorized(db, session_id).await {
        return Ok(false);
    }
    let error = |e: String| ToolError { message: e };
    let has_table: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='execution_workspaces'")
        .fetch_one(db).await.map_err(|e| error(e.to_string()))?;
    if has_table == 0 { return Ok(false); }
    let workspace = sqlx::query("SELECT objective_id, worktree_path, base_sha, branch_name FROM execution_workspaces WHERE session_id=? AND state IN ('active','delivering','cleanup_pending') AND worktree_path=? ORDER BY updated_at DESC LIMIT 1")
        .bind(session_id).bind(cwd.to_string_lossy().as_ref()).fetch_optional(db).await.map_err(|e| error(e.to_string()))?;
    let Some(workspace) = workspace else { return Ok(false); };
    let path: String = workspace.get("worktree_path");
    let base: String = workspace.get("base_sha");
    let branch: String = workspace.get("branch_name");
    let objective: String = workspace.get("objective_id");
    // Use the bounded subprocess runner; no network observation on read-only tasks.
    let facts = tokio::task::spawn_blocking(move || {
        let path = Path::new(&path);
        let status = super::delivery::git(path, &["status", "--porcelain"])?;
        let diff = super::delivery::git(path, &["diff", "--name-only", &base, "HEAD", "--"])?;
        let head = super::delivery::git(path, &["rev-parse", "HEAD"])?;
        Ok::<_, String>((!status.trim().is_empty(), !diff.trim().is_empty(), head))
    }).await.map_err(|e| error(e.to_string()))?.map_err(error)?;
    if facts.0 { return Ok(true); } // PR cannot include uncommitted changes.
    if !facts.1 { return Ok(false); }
    let has_delivery: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='delivery_runs'")
        .fetch_one(db).await.map_err(|e| error(e.to_string()))?;
    let delivered: i64 = if has_delivery == 0 { 0 } else { sqlx::query_scalar(
        "SELECT COUNT(*) FROM delivery_runs WHERE objective_id=? AND workspace_path=?
         AND canonical_head_sha=? AND canonical_pr_number IS NOT NULL AND canonical_pr_url IS NOT NULL
         AND reached_ceiling IN ('pr_open','ci_green','merged','release_triggered','deployment_succeeded','live_verified')
         AND status NOT IN ('cancelled','rejected')")
        .bind(objective).bind(cwd.to_string_lossy().as_ref()).bind(&facts.2)
        .fetch_one(db).await.map_err(|e| error(e.to_string()))? };
    if delivered > 0 { return Ok(false); }
    // Thin delivery records its PR only after it is opened. Completion checks
    // consume that receipt; the external observer owns remote state refresh.
    let has_thin: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='thin_delivery_heads'")
        .fetch_one(db).await.map_err(|e| error(e.to_string()))?;
    if has_thin > 0 {
        let has_observations: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='thin_external_observations'")
            .fetch_one(db).await.map_err(|e| error(e.to_string()))?;
        let query = if has_observations > 0 {
            "SELECT COUNT(*) FROM thin_delivery_heads receipt JOIN thin_delivery_refs ref ON ref.session_id=receipt.session_id AND ref.branch=receipt.branch AND ref.pr_number=receipt.pr_number WHERE ref.session_id=? AND ref.branch=? AND receipt.head_sha=? AND NOT EXISTS (SELECT 1 FROM thin_external_observations obs WHERE obs.session_id=ref.session_id AND obs.pr_number=ref.pr_number AND obs.completed_reason LIKE '%已关闭但未合并%')"
        } else {
            "SELECT COUNT(*) FROM thin_delivery_heads receipt JOIN thin_delivery_refs ref ON ref.session_id=receipt.session_id AND ref.branch=receipt.branch AND ref.pr_number=receipt.pr_number WHERE ref.session_id=? AND ref.branch=? AND receipt.head_sha=?"
        };
        let delivered: i64 = sqlx::query_scalar(query).bind(session_id).bind(&branch).bind(&facts.2)
            .fetch_one(db).await.map_err(|e| error(e.to_string()))?;
        if delivered > 0 { return Ok(false); }
    }
    Ok(true)
}

impl DesktopToolBackend {
    async fn ensure_observation_schema(&self) -> Result<(), ToolError> {
        sqlx::raw_sql(include_str!(
            "../../migrations/0012_tool_observation_contracts.sql"
        ))
        .execute(&self.db)
        .await
        .map_err(|error| ToolError {
            message: format!("ensure tool observation schema: {error}"),
        })?;
        sqlx::raw_sql(include_str!(
            "../../migrations/0014_browser_recovery_contracts.sql"
        ))
        .execute(&self.db)
        .await
        .map_err(|error| ToolError {
            message: format!("ensure browser recovery schema: {error}"),
        })?;
        super::tool_recovery::ToolRecoveryStore::ensure_schema(&self.db)
            .await
            .map_err(|error| ToolError {
                message: format!("ensure generic tool recovery schema: {error}"),
            })?;
        Ok(())
    }

    // A new model invocation after a real process exit can issue the same
    // mutation under a different provider call id. Match the interrupted
    // owner's durable result, never command text from an earlier user turn.
    async fn thin_mutation_preflight(
        &self,
        call: &ToolCall,
        args: &serde_json::Value,
        ctx: &ToolCtx,
        command: &str,
        kind: ToolKind,
    ) -> Result<MutationAdmission, DispatchFailure> {
        let dispatch = MutationAdmission::Dispatch {
            receipt_id: None,
            browser_execution: None,
        };
        let (Some(session), Some(root)) = (ctx.session_id.as_deref(), ctx.root_turn_id.as_deref())
        else {
            return Ok(dispatch);
        };
        // A task/child execution has its own identity and recovery policy.
        if ctx.task_id.is_some() || ctx.trajectory_session_id.as_deref() != Some(session) {
            return Ok(dispatch);
        }
        let trace = crate::trajectory::trace_record_id(session, &call.id);
        let Some((run, message, attempt)) = super::persistence::dispatch_owner(session, &trace)
        else {
            // Independent invocations have no journal binding. A missing
            // owner for a persisted chat attempt is not such an invocation.
            let recorded: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM tool_calls WHERE id=? AND json_valid(metadata)
                 AND json_type(metadata,'$.write_owner')='object')",
            )
            .bind(&trace)
            .fetch_one(&self.db)
            .await
            .map_err(dispatch_db_error)?;
            return Ok(if recorded {
                MutationAdmission::Waiting(waiting_result(command, kind, "mutation_permit_lost"))
            } else {
                dispatch
            });
        };
        let (action, identity, exact, legacy_null) = thin_write_action(session, root, &call.function.name, args);
        let cwd = bytes_digest(ctx.working_directory.as_os_str().as_encoded_bytes());
        let mut tx = crate::storage::db::begin_write(&self.db)
            .await
            .map_err(dispatch_db_error)?;
        if crate::session_executor_run(session).as_deref() != Some(run.as_str()) {
            return Ok(MutationAdmission::Waiting(waiting_result(
                command,
                kind,
                "mutation_permit_lost",
            )));
        }
        // Bind before dispatch. The journal preserves write_owner across
        // metadata updates and commits the terminal result and replay together.
        let bound = sqlx::query(
            "UPDATE tool_calls SET metadata=json_set(metadata,
                '$.write_owner.action', ?, '$.write_owner.cwd', ?)
             WHERE id=? AND tool_name=? AND status IN ('pending','approved','running')
               AND json_valid(metadata) AND json_extract(metadata,'$.write_owner.run')=?
               AND message_id=? AND json_extract(metadata,'$.write_owner.attempt')=?
               AND json_extract(metadata,'$.execution_started_at_ms') IS NOT NULL
               AND EXISTS (SELECT 1 FROM messages m JOIN chat_run_controls c ON c.session_id=m.session_id
                   WHERE m.id=tool_calls.message_id AND m.session_id=? AND c.root_turn_id=?
                     AND c.status='active' AND c.run_instance_id=? AND c.created_process_instance=?)")
            .bind(&action).bind(&cwd).bind(&trace).bind(&call.function.name).bind(&run)
            .bind(&message).bind(&attempt)
            .bind(session).bind(root).bind(&run).bind(super::objective::current_process_instance())
            .execute(&mut *tx).await.map_err(dispatch_db_error)?.rows_affected();
        if bound != 1 {
            return Ok(MutationAdmission::Waiting(waiting_result(
                command,
                kind,
                "mutation_permit_lost",
            )));
        }
        let can_resume: bool = sqlx::query_scalar(
            "SELECT COUNT(*)=2 FROM sqlite_master WHERE type='table'
                AND name IN ('thin_restart_claims','thin_restart_interruptions')",
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(dispatch_db_error)?;
        let receipt_wake = is_receipt_wake(session, root, &run, &call.function.name, args);
        let build_in_wake = receipt_wake && call.function.name == "bash"
            && matches!(kind, ToolKind::Verification)
            && matches!(shell_replay_key(command).as_ref(),
                "cargo build" | "cargo check" | "npm run build" | "pnpm build" | "yarn build");
        let prior = if can_resume || receipt_wake {
            let owners = super::thin_restart::receipt_owners(receipt_wake);
            // Match executor registration order, not the clock: the clock
            // can move backwards while waiting for a model to return.
            // Applied instructions belong to the same turn, even after a
            // takeover. An independent user message still separates requests.
            // The old redacted arguments only identify an ambiguous legacy
            // action; they can never authorize a successful replay. COALESCE
            // keeps a legacy shell entry in the unknown set if a truncated
            // argument preview no longer allows either command to be compared.
            // The active wake owner may also own a completed write. Exclude
            // the pending call whose action was bound above. Other calls
            // in this batch have no action until their own preflight. A
            // failed edit in the live run may be corrected and tried again.
            // Within one message, journal row order distinguishes earlier
            // mutations from the current request and later pending siblings.
            // Prior executors still require the full ambiguity checks.
            // Only a build in this live wake may have multiple real receipts
            // in one batch (build, edit, rebuild). Use journal order for those
            // builds. Multiple receipts from an earlier run remain ambiguous.
            // Apply the same identity check to failure and success. Filtering
            // ambiguous rows out in WHERE could authorize a second write.
            // A replay is not another execution. Prefer the actual receipt,
            // but keep a lone replay as unknown if its original is missing.
            sqlx::query_as::<_, (Option<String>, Option<String>, Option<String>, Option<String>, Option<bool>)>(
                &format!("SELECT CASE WHEN COUNT(*) FILTER (
                            WHERE COALESCE(json_extract(t.metadata,'$.receipt_replayed'),0)=0
                        ) OVER (PARTITION BY m.id, CASE WHEN ? AND old.rowid=current.rowid THEN t.rowid END)=1
                        AND json_extract(t.metadata,'$.write_owner.action') IN (?,?,?)
                        AND json_extract(t.metadata,'$.write_owner.cwd') IS ?
                        AND CASE WHEN json_valid(r.content) THEN
                            json_extract(r.content,'$.status')=t.status
                            AND t.id=m.session_id||':'||json_extract(r.content,'$.tool_call_id')
                            ELSE 0 END
                        AND (t.status<>'done' OR t.error IS NULL)
                        THEN t.status END, r.content, t.result,
                        CASE WHEN json_type(t.metadata,'$.write_owner.replay_sha256') IS NOT NULL
                             THEN COALESCE(CAST(json_extract(t.metadata,'$.write_owner.replay_sha256') AS TEXT),'') END,
                        (SELECT MIN(CASE
                              WHEN ? AND old.rowid=current.rowid
                                AND change.tool_name='edit_file' AND change.status='error'
                                AND change.error IS NOT NULL AND change.result IS NULL
                                AND json_extract(change.metadata,'$.write_owner.run')=current.run_instance_id
                                AND json_type(change.metadata,'$.native_file.edit_not_dispatched')='true'
                                AND json_type(change.metadata,'$.native_file.expected') IS NULL
                              THEN NULL
                              WHEN old.rowid=current.rowid
                                AND change.tool_name IN ('write_file','edit_file')
                                AND change.status='done' AND change.error IS NULL
                                AND json_extract(change.metadata,'$.write_owner.run')=current.run_instance_id
                                AND json_type(change.metadata,'$.native_file.expected')='text'
                              THEN 1 ELSE 0 END)
                            FROM messages later JOIN tool_calls change ON change.message_id=later.id
                            WHERE later.session_id=m.session_id AND later.seq>=m.seq
                              AND (later.seq<request.seq OR (later.seq=request.seq AND change.rowid<pending.rowid))
                              AND (later.seq>m.seq OR change.rowid>t.rowid)
                              AND json_valid(change.metadata)
                              AND json_type(change.metadata,'$.write_owner.action')='text'
                              AND json_extract(change.metadata,'$.write_owner.action') IS NOT
                                  json_extract(t.metadata,'$.write_owner.action')
                              AND COALESCE(json_extract(change.metadata,'$.receipt_replayed'),0)=0
                              AND change.status NOT IN ('denied','blocked'))
                 FROM {owners}
                 JOIN messages m ON m.session_id=current.session_id AND m.role='assistant'
                 JOIN messages request ON request.id=? AND request.session_id=m.session_id
                 JOIN tool_calls pending ON pending.message_id=request.id AND pending.id=?
                 JOIN tool_calls t ON t.message_id=m.id
                 LEFT JOIN messages r ON r.id=t.id||':result' AND r.session_id=m.session_id AND r.role='tool'
                 WHERE current.session_id=? AND current.root_turn_id=? AND current.run_instance_id=?
                   AND t.tool_name=? AND json_valid(t.metadata)
                   AND (m.seq<request.seq OR (m.seq=request.seq AND t.rowid<pending.rowid))
                   AND (old.rowid<>current.rowid OR (
                        json_type(t.metadata,'$.write_owner.action')='text' AND t.status<>'error'))
                   AND json_extract(t.metadata,'$.write_owner.run')=old.run_instance_id
                   AND (json_extract(t.metadata,'$.write_owner.action') IN (?,?,?)
                        OR (json_extract(t.metadata,'$.write_owner.action') IS NULL AND (
                            t.arguments=? OR (t.tool_name='bash' AND COALESCE(
                                CASE WHEN json_valid(t.arguments) THEN json_extract(t.arguments,'$.command') END
                                =json_extract(?, '$.command'), 1)))))
                   AND NOT EXISTS (SELECT 1 FROM messages steer WHERE steer.session_id=m.session_id
                        AND steer.role='user' AND steer.completion_state IS NULL
                        AND steer.seq>m.seq AND steer.seq<request.seq
                        AND NOT EXISTS (SELECT 1 FROM gate_events e JOIN chat_run_controls actor
                            ON actor.run_instance_id=e.content AND actor.session_id=e.session_id
                            WHERE e.session_id=m.session_id AND e.kind IN ('applied_steer_review','applied_steer_local','applied_steer_delivery') AND e.message_id=steer.id
                              AND actor.root_turn_id=old.root_turn_id AND actor.objective_id=old.objective_id
                              AND actor.objective_revision<=current.objective_revision
                              AND ((actor.status='completed' AND actor.settled_at IS NOT NULL)
                                OR (actor.run_instance_id=current.run_instance_id AND actor.status='active'
                                    AND actor.settled_at IS NULL))
                              AND actor.cancel_requested_at IS NULL))
                 ORDER BY COALESCE(json_extract(t.metadata,'$.receipt_replayed'),0)<>0, m.seq DESC, t.rowid DESC LIMIT 1"))
                .bind(build_in_wake).bind(&action).bind(&exact).bind(&legacy_null).bind(&cwd)
                .bind(build_in_wake).bind(&message).bind(&trace)
                .bind(session).bind(root).bind(&run).bind(&call.function.name).bind(&action).bind(&exact).bind(&legacy_null)
                .bind(crate::trajectory::redacted_arguments(args))
                .bind(crate::trajectory::redacted_arguments(&identity))
                .fetch_optional(&mut *tx).await.map_err(dispatch_db_error)?
        } else {
            None
        };
        tx.commit().await.map_err(dispatch_db_error)?;
        let Some((status, payload, stored, digest, only_current_edits)) = prior else {
            // Only a refusal here, before entering the editor, proves no
            // write occurred. Never infer that from a tool's error message.
            // Test the prior receipt first: a completed edit may no longer
            // match the original text by design.
            if receipt_wake && call.function.name == "edit_file" {
                if let FileObservationAdmission::Refused(message) =
                    prepare_file_observation("edit_file", args, &ctx.working_directory).await
                {
                    let output = crate::tools::ToolOutput::err(message).with_metadata(serde_json::json!({
                        "native_file": { "edit_not_dispatched": true }
                    }));
                    return Ok(MutationAdmission::Refused(invocation_from_output(
                        output, command.to_owned(), kind,
                    )));
                }
            }
            return Ok(dispatch);
        };
        // A known refusal is not a missing result. Never repeat that action
        // or force the whole turn into unknown-outcome recovery.
        if matches!(status.as_deref(), Some("error" | "blocked" | "denied")) {
            return Ok(MutationAdmission::Refused(mutation_refusal_result(
                command, kind, "previous_tool_unsuccessful",
                "上次操作失败或被拒绝，未自动重试。请核对已有错误和权限，调整方案。".into(),
            )));
        }
        if let (Some("done"), Some(recorded)) = (status.as_deref(), stored) {
            if let Some(content) = payload
                .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                .and_then(|v| v["content"].as_str().map(str::to_owned))
                .filter(|text| {
                    let preview = crate::trajectory::redact_text(text, crate::trajectory::MAX_RESULT_CHARS);
                    match digest.as_deref() {
                        Some(hash) => preview == recorded && format!("{:x}", Sha256::digest(text.as_bytes())) == hash,
                        None => preview == recorded || crate::trajectory::redact_tool_result_for_storage(&recorded) == *text,
                    }
                })
            {
                // A successful operation is not proof for a later workspace.
                // Avoid both a stale success and a second external side effect.
                // MIN ignores verified pre-write rejections. Without an actual
                // edit it is NULL, so the original build is never rerun. Only a verified
                // build first executed in this wake can run again after
                // confirmed local edits. Never infer safety from a script name.
                if build_in_wake && only_current_edits == Some(true) {
                    return Ok(dispatch);
                }
                // A durable success for opening a browser is not a durable
                // handle. The previous run closes its leases at settlement.
                // Reacquire a missing lease even after other edits. Live
                // handles and actions on the page still face the stale check.
                if call.function.name == "browser_session" {
                    if let Some(action @ ("open" | "attach")) = args["action"].as_str() {
                        let leases = tokio::task::spawn_blocking(crate::tools::browser_session::list_managed_sessions)
                            .await.ok();
                        match leases.as_deref().and_then(|rows| browser_handle_live(session, action, &content, rows)) {
                            Some(true) => {}
                            Some(false) => return Ok(dispatch),
                            None => return Ok(MutationAdmission::Waiting(waiting_result(
                                command, kind, "tool_result_unknown",
                            ))),
                        }
                    }
                }
                let file_output = matches!(call.function.name.as_str(), "write_file" | "edit_file")
                    || office_output(&call.function.name, args).is_some();
                if only_current_edits.is_some() || (file_output
                    && !restart_files_current(&self.db, session, root, &run, &ctx.working_directory)
                        .await.map_err(dispatch_db_error)?) {
                    return Ok(MutationAdmission::Refused(mutation_refusal_result(
                        command, kind, "tool_receipt_stale",
                        "操作完成后还有新的变更，旧结果无法证明当前状态。请重新检查工作区，勿重复提交或发布。".into(),
                    )));
                }
                let mut result = replay_result(command, kind, None);
                result.content = content;
                return Ok(MutationAdmission::Replay(result));
            }
        }
        Ok(MutationAdmission::Waiting(waiting_result(
            command,
            kind,
            "tool_result_unknown",
        )))
    }

    async fn mutation_preflight(
        &self,
        call: &ToolCall,
        args: &serde_json::Value,
        ctx: &ToolCtx,
        command: &str,
        kind: ToolKind,
        is_mcp_tool: bool,
    ) -> Result<MutationAdmission, DispatchFailure> {
        if super::thin::is_thin(&self.db, ctx.session_id.as_deref().unwrap_or("")).await {
            if !is_mcp_tool {
                return self.thin_mutation_preflight(call, args, ctx, command, kind).await;
            }
            return Ok(MutationAdmission::Dispatch { receipt_id: None, browser_execution: None });
        }
        self.ensure_observation_schema().await?;
        if call.function.name == "browser_session" && !browser_has_observation_contract(args) {
            return Ok(MutationAdmission::Waiting(waiting_result(
                command,
                kind,
                "browser_observation_contract_required",
            )));
        }
        // Kept as a verdict rather than an `Option` so the truth survives to the
        // one place that may act on it. It is deliberately NOT returned here: an
        // existing receipt is authoritative even when the precondition can no
        // longer be rebuilt, so a restarted observer must still get its replay
        // instead of an argument error.
        let file_admission =
            prepare_file_observation(&call.function.name, args, &ctx.working_directory).await;
        let file_observation = match &file_admission {
            FileObservationAdmission::Plan(plan) => Some(plan.clone()),
            FileObservationAdmission::Refused(_) | FileObservationAdmission::NotApplicable => None,
        };
        let generic_observation = if is_mcp_tool {
            None
        } else {
            match super::tool_recovery::ToolRecoveryStore::new(self.db.clone())
                .prepare(
                    &call.function.name,
                    args,
                    &ctx.working_directory,
                    ctx.session_id.as_deref(),
                    ctx.root_turn_id.as_deref(),
                )
                .await
            {
                Ok(plan) => plan,
                Err(_) => None,
            }
        };
        let specialized = matches!(
            call.function.name.as_str(),
            "browser_session" | "deliver_changes"
        );
        let resource = if let Some(task_id) = ctx.task_id.as_deref() {
            Some(("task", "task_run", task_id, true))
        } else {
            ctx.root_turn_id
                .as_deref()
                .map(|root_turn_id| ("chat", "chat_root_turn", root_turn_id, false))
        };
        let Some((binding_domain, resource_kind, resource_id, is_task)) = resource else {
            return Ok(MutationAdmission::Waiting(waiting_result(
                command,
                kind,
                "objective_identity_missing",
            )));
        };

        // Primary code Objectives must already own one durable workspace
        // before any repository-local mutation reaches the receipt/dispatch
        // boundary. This second fence also covers a ReviewOnly turn that was
        // steered to Implement after the AgentLoop had already started.
        // M232: delivery resolves and verifies the current Objective's registered
        // workspace itself before either engine can mutate Git. Checking the
        // loop's stale cwd here would mark the valid new workspace incident
        // before that routing runs. Other local mutations keep this fence.
        if !is_task && requires_managed_git_workspace(&call.function.name)
            && call.function.name != "deliver_changes"
        {
            let objective_id = sqlx::query_scalar::<_, Option<String>>(
                "SELECT objective_id FROM chat_turn_state WHERE root_turn_id=?",
            )
            .bind(resource_id)
            .fetch_optional(&self.db)
            .await
            .map_err(|error| ToolError {
                message: format!("resolve managed workspace Objective: {error}"),
            })?
            .flatten();
            let workspace_required = match objective_id.as_deref() {
                Some(objective_id) => {
                    super::execution_workspace::has_workspace_record(&self.db, objective_id)
                        .await
                        .map_err(|error| ToolError {
                            message: format!("inspect managed workspace Objective: {error}"),
                        })?
                        || super::execution_workspace::is_git_repository(&ctx.working_directory)
                }
                None => super::execution_workspace::is_git_repository(&ctx.working_directory),
            };
            let workspace_ready = if workspace_required {
                match objective_id.as_deref() {
                    Some(objective_id) => super::execution_workspace::verify_objective_workspace(
                        &self.db,
                        objective_id,
                        &ctx.working_directory,
                    )
                    .await
                    .is_ok(),
                    None => false,
                }
            } else {
                true
            };
            if workspace_required && !workspace_ready {
                return Ok(MutationAdmission::Waiting(waiting_result(
                    command,
                    kind,
                    "managed_workspace_identity_required",
                )));
            }
        }

        // U23: this preflight reads the objective/binding rows and then writes
        // the tool-call attribution in the same transaction. Started as a
        // deferred transaction it hit `SQLITE_BUSY_SNAPSHOT` (code 517) whenever
        // a parallel session committed in between, which surfaced as a failed
        // `persist mutation tool attribution`. `begin_write` takes the write
        // lock up front and retries bounded contention in place.
        let mut tx = crate::storage::db::begin_write(&self.db)
            .await
            .map_err(dispatch_db_error)?;
        let objective_id = if is_task {
            sqlx::query_scalar::<_, Option<String>>(
                "SELECT objective_id FROM task_runs WHERE id=?",
            )
            .bind(resource_id)
            .fetch_optional(&mut *tx)
            .await
        } else {
            sqlx::query_scalar::<_, Option<String>>(
                "SELECT objective_id FROM chat_turn_state WHERE root_turn_id=?",
            )
            .bind(resource_id)
            .fetch_optional(&mut *tx)
            .await
        }
        .map_err(|error| ToolError {
            message: format!("resolve mutation objective: {error}"),
        })?
        .flatten()
        .ok_or_else(|| ToolError {
            message: format!(
                "mutation refused without an opaque Objective binding for {resource_kind}:{resource_id}"
            ),
        })?;

        let objective = sqlx::query(
            "SELECT revision, status, remediation_id
             FROM objectives WHERE id=?",
        )
        .bind(&objective_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| ToolError {
            message: format!("load mutation objective: {error}"),
        })?
        .ok_or_else(|| ToolError {
            message: format!("mutation Objective {objective_id} no longer exists"),
        })?;
        let revision: i64 = objective.get("revision");
        let objective_status: String = objective.get("status");
        let remediation_id: Option<String> = objective.get("remediation_id");

        let binding = sqlx::query(
            "SELECT id, resource_generation FROM objective_bindings
             WHERE objective_id=? AND domain=? AND resource_kind=? AND resource_id=?
             ORDER BY resource_generation DESC LIMIT 1",
        )
        .bind(&objective_id)
        .bind(binding_domain)
        .bind(resource_kind)
        .bind(resource_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| ToolError {
            message: format!("load mutation Objective binding: {error}"),
        })?
        .ok_or_else(|| ToolError {
            message: format!(
                "mutation refused because Objective {objective_id} has no authoritative {resource_kind} binding"
            ),
        })?;
        let binding_id: String = binding.get("id");
        let resource_generation: i64 = binding.get("resource_generation");
        let (action_fingerprint, idempotency_key) = mutation_identity(
            &mut tx, &objective_id, &binding_id, resource_generation,
            &ctx.working_directory, &call.function.name, args, !is_mcp_tool,
        )
        .await
        .map_err(dispatch_db_error)?;

        let trajectory_session_id = ctx
            .trajectory_session_id
            .as_deref()
            .or(ctx.session_id.as_deref())
            .ok_or_else(|| ToolError {
                message: "objective-bound mutation is missing its trajectory session".into(),
            })?;
        let trace_id = crate::trajectory::trace_record_id(trajectory_session_id, &call.id);
        let attributed = sqlx::query(
            "UPDATE tool_calls
             SET objective_id=?, binding_id=?, action_signature=?, resource_generation=?
             WHERE id=?
               AND (objective_id IS NULL OR objective_id=?)
               AND (binding_id IS NULL OR binding_id=?)
               AND (action_signature IS NULL OR action_signature=?)
               AND (resource_generation IS NULL OR resource_generation=?)",
        )
        .bind(&objective_id)
        .bind(&binding_id)
        .bind(&action_fingerprint)
        .bind(resource_generation)
        .bind(&trace_id)
        .bind(&objective_id)
        .bind(&binding_id)
        .bind(&action_fingerprint)
        .bind(resource_generation)
        .execute(&mut *tx)
        .await
        .map_err(|error| ToolError {
            message: format!("persist mutation tool attribution: {error}"),
        })?;
        if attributed.rows_affected() != 1 {
            return Err(ToolError {
                message: format!(
                    "normalized tool call {trace_id} is missing or has conflicting Objective attribution"
                ),
            }.into());
        }

        match (objective_status.as_str(), ctx.mutation_permit.as_ref()) {
            ("active", None) => {}
            ("waiting_system", Some(permit)) => {
                let permit_matches = permit.objective_id == objective_id
                    && remediation_id.as_deref() == Some(permit.remediation_id.as_str())
                    && permit.binding_id.as_deref() == Some(binding_id.as_str())
                    && permit.resource_generation == Some(resource_generation);
                if !permit_matches {
                    tx.commit().await.map_err(|error| ToolError {
                        message: format!("persist stale mutation attribution: {error}"),
                    })?;
                    return Ok(MutationAdmission::Waiting(waiting_result(
                        command,
                        kind,
                        "mutation_permit_lost",
                    )));
                }
                let now = chrono::Utc::now().timestamp_millis();
                let remediation = sqlx::query(
                    "UPDATE objective_remediations SET updated_at=updated_at
                     WHERE id=? AND objective_id=? AND binding_id=?
                       AND status='claimed' AND lease_owner=?
                       AND attempt_index=? AND lease_expires_at>?",
                )
                .bind(&permit.remediation_id)
                .bind(&objective_id)
                .bind(&binding_id)
                .bind(&permit.owner)
                .bind(permit.claim_epoch)
                .bind(now)
                .execute(&mut *tx)
                .await
                .map_err(|error| ToolError {
                    message: format!("validate mutation remediation permit: {error}"),
                })?;
                let objective_claim = sqlx::query(
                    "UPDATE objectives SET updated_at=updated_at
                     WHERE id=? AND revision=? AND status='waiting_system'
                       AND remediation_id=? AND lease_owner=? AND lease_expires_at>?",
                )
                .bind(&objective_id)
                .bind(revision)
                .bind(&permit.remediation_id)
                .bind(&permit.owner)
                .bind(now)
                .execute(&mut *tx)
                .await
                .map_err(|error| ToolError {
                    message: format!("validate mutation Objective permit: {error}"),
                })?;
                if remediation.rows_affected() != 1 || objective_claim.rows_affected() != 1 {
                    tx.commit().await.map_err(|error| ToolError {
                        message: format!("persist expired mutation attribution: {error}"),
                    })?;
                    return Ok(MutationAdmission::Waiting(waiting_result(
                        command,
                        kind,
                        "mutation_permit_lost",
                    )));
                }
            }
            ("waiting_system", None) | ("active", Some(_)) => {
                tx.commit().await.map_err(|error| ToolError {
                    message: format!("persist fenced mutation attribution: {error}"),
                })?;
                return Ok(MutationAdmission::Waiting(waiting_result(
                    command,
                    kind,
                    "mutation_permit_lost",
                )));
            }
            _ => {
                tx.commit().await.map_err(|error| ToolError {
                    message: format!("persist inactive mutation attribution: {error}"),
                })?;
                return Ok(MutationAdmission::Waiting(waiting_result(
                    command,
                    kind,
                    "objective_not_mutable",
                )));
            }
        }

        // DeliveryRun owns its own epoch, mutation rung and revision receipts.
        // Wrapping it in the generic ledger would turn a legitimate durable
        // Waiting result into `unknown` and block its observation loop. It
        // still receives the exact Objective attribution and permit check above.
        if call.function.name == "deliver_changes" {
            mark_side_effect_started_in_tx(
                &mut tx,
                &objective_id,
                revision,
                &binding_id,
                resource_generation,
            )
            .await?;
            tx.commit().await.map_err(|error| ToolError {
                message: format!("commit delivery Objective attribution: {error}"),
            })?;
            return Ok(MutationAdmission::Dispatch {
                receipt_id: None,
                browser_execution: None,
            });
        }

        // Provider call ids change across forced reprompts and process resume.
        // Durable idempotency is the Objective-bound action itself, not one
        // transport response's ephemeral identifier.
        if let Some(existing) = sqlx::query(
            "SELECT id, status, summary_json FROM side_effect_receipts
             WHERE objective_id=? AND action_fingerprint=? AND idempotency_key=?
             ORDER BY observed_at DESC LIMIT 1",
        )
        .bind(&objective_id)
        .bind(&action_fingerprint)
        .bind(&idempotency_key)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| ToolError {
            message: format!("load mutation replay receipt: {error}"),
        })? {
            let existing_receipt_id: String = existing.get("id");
            let status: String = existing.get("status");
            sqlx::query(
                "INSERT OR IGNORE INTO tool_recovery_call_links
                 (receipt_id, tool_call_id, created_at) VALUES (?, ?, ?)",
            )
            .bind(&existing_receipt_id)
            .bind(&trace_id)
            .bind(chrono::Utc::now().timestamp_millis())
            .execute(&mut *tx)
            .await
            .map_err(|error| ToolError {
                message: format!("link replayed Tool call to durable receipt: {error}"),
            })?;
            let exact_link: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM tool_recovery_call_links
                 WHERE receipt_id=? AND tool_call_id=?",
            )
            .bind(&existing_receipt_id)
            .bind(&trace_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|error| ToolError {
                message: format!("verify replayed Tool call link: {error}"),
            })?;
            if exact_link != 1 {
                return Err(ToolError {
                    message: "provider Tool call identity is already linked to another receipt"
                        .into(),
                }.into());
            }
            if status == "cancelled" && !is_mcp_tool && file_observation.is_some() {
                tx.commit().await.map_err(dispatch_db_error)?;
                return Ok(MutationAdmission::Refused(mutation_refusal_result(
                    command, kind, "tool_receipt_stale",
                    "上次写入在执行前已停止。请重新核对文件与任务范围。".into(),
                )));
            }
            if matches!(status.as_str(), "committed" | "reconciled") {
                if !is_mcp_tool && matches!(call.function.name.as_str(), "write_file" | "edit_file") {
                    // The supervisor uses conflict for any change since dispatch,
                    // including a completed write. Recheck using the actual tool cwd.
                    let replan = status == "reconciled"
                        && existing.get::<Option<String>, _>("summary_json")
                            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                            .is_some_and(|s| s["recovery"] == "replan_current_state");
                    let proof = sqlx::query_as::<_, (String, String)>(
                        "SELECT safe_locator_json, expected_postcondition_digest
                         FROM side_effect_observation_contracts
                         WHERE receipt_id=? AND objective_id=? AND binding_id=? AND action_fingerprint=?
                           AND operation_domain='tool_file' AND observer_kind='file_content_sha256_v1'
                           AND ((state='applied' AND observed_digest=expected_postcondition_digest)
                             OR (state='conflict' AND ?))",
                    )
                    .bind(&existing_receipt_id)
                    .bind(&objective_id)
                    .bind(&binding_id)
                    .bind(&action_fingerprint)
                    .bind(replan)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(dispatch_db_error)?;
                    let matches = match proof {
                        Some((locator, expected)) => {
                            file_output_matches(&ctx.working_directory, args, &locator, &expected).await
                        }
                        None => false,
                    };
                    if !matches {
                        // Keep the original receipt and the retry link. Never reopen a
                        // committed write, even when its precondition is true again.
                        tx.commit().await.map_err(dispatch_db_error)?;
                        return Ok(MutationAdmission::Refused(mutation_refusal_result(
                            command, kind, "tool_receipt_stale",
                            "无法核实当前文件仍是上次写入的结果，已拒绝本次写入。请先读取当前文件再决定下一步。".into(),
                        )));
                    }
                }
                // A settled receipt is authority over a *repeat of an external
                // effect*, and for a file-scoped effect it records the state
                // that effect left behind. It is never authority over a local
                // command whose only observer is the workspace digest.
                //
                // `never_after_dispatch` is exactly that family — tests,
                // builds, workspace git — and it is the same rule the
                // crash-recovery path already applies
                // (`ToolRecoveryStore::reconcile_claimed`). Here it decides
                // that a re-run must really run: replaying answered `done` with
                // the canned receipt sentence, so an agent that re-ran a
                // failing check believed it had re-verified while nothing had
                // executed.
                //
                // The boundary is deliberate. A file-scoped effect
                // (`exact_if_unchanged`: `edit_file`/`write_file` through
                // `side_effect_observation_contracts`, and `bash` appends or
                // downloads that name their destination file through
                // `tool_recovery_contracts`) keeps its replay: its receipt
                // carries the resource's own post-state, so answering from it
                // is a statement about that file, not a fake execution, and the
                // repo-wide at-most-once guarantee for a repeated provider call
                // id depends on it
                // (`forced_reprompt_reuses_one_committed_receipt_across_provider_call_ids`).
                // A workspace-digest command has no such post-state to stand
                // on — the digest cannot say "the test already ran" — so there
                // is nothing truthful to replay.
                let replay_policy: Option<String> = sqlx::query_scalar(
                    "SELECT replay_policy FROM tool_recovery_contracts WHERE receipt_id=?",
                )
                .bind(&existing_receipt_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|error| ToolError {
                    message: format!("load mutation replay policy: {error}"),
                })?;
                if replay_policy.as_deref() == Some("never_after_dispatch") {
                    let now = chrono::Utc::now().timestamp_millis();
                    let reopened = sqlx::query(
                        "UPDATE side_effect_receipts
                         SET status='started', observed_at=?
                         WHERE id=? AND status IN ('committed','reconciled')",
                    )
                    .bind(now)
                    .bind(&existing_receipt_id)
                    .execute(&mut *tx)
                    .await
                    .map_err(|error| ToolError {
                        message: format!("reopen settled local receipt: {error}"),
                    })?;
                    let reopened_contract = sqlx::query(
                        "UPDATE tool_recovery_contracts
                         SET state='dispatching', dispatch_generation=dispatch_generation+1,
                             dispatch_owner=?, dispatch_claim_epoch=?,
                             dispatch_started_at=?, updated_at=?
                         WHERE receipt_id=?
                           AND state IN ('settled_committed','settled_reconciled')",
                    )
                    .bind(
                        ctx.mutation_permit
                            .as_ref()
                            .map(|permit| permit.owner.clone()),
                    )
                    .bind(
                        ctx.mutation_permit
                            .as_ref()
                            .map_or(0, |permit| permit.claim_epoch),
                    )
                    .bind(now)
                    .bind(now)
                    .bind(&existing_receipt_id)
                    .execute(&mut *tx)
                    .await
                    .map_err(|error| ToolError {
                        message: format!("reopen settled local contract: {error}"),
                    })?;
                    if reopened.rows_affected() != 1 || reopened_contract.rows_affected() != 1 {
                        return Err(ToolError {
                            message: "settled local receipt changed before re-dispatch".into(),
                        }.into());
                    }
                    tx.commit().await.map_err(|error| ToolError {
                        message: format!("commit local re-dispatch: {error}"),
                    })?;
                    return Ok(MutationAdmission::Dispatch {
                        receipt_id: Some(existing_receipt_id),
                        browser_execution: None,
                    });
                }
                let summary_json: Option<String> = existing.get("summary_json");
                let summary = summary_json
                    .as_deref()
                    .and_then(|summary| serde_json::from_str::<serde_json::Value>(summary).ok())
                    .ok_or_else(|| ToolError {
                        message: "committed mutation receipt has no valid replay summary".into(),
                    })?;
                if summary.get("status").and_then(|value| value.as_str()) != Some("done") {
                    return Err(ToolError {
                        message: "committed mutation receipt has an invalid status".into(),
                    }.into());
                }
                let replay = replay_result(command, kind, None);
                tx.commit().await.map_err(|error| ToolError {
                    message: format!("commit mutation replay attribution: {error}"),
                })?;
                return Ok(MutationAdmission::Replay(replay));
            }
            if matches!(status.as_str(), "started" | "unknown") {
                let browser_store =
                    super::browser_recovery::BrowserRecoveryStore::new(self.db.clone());
                let browser_contract: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM browser_recovery_contracts WHERE receipt_id=?",
                )
                .bind(&existing_receipt_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(|error| ToolError {
                    message: format!("load browser replay contract: {error}"),
                })?;
                if browser_contract == 1 {
                    tx.commit().await.map_err(|error| ToolError {
                        message: format!("commit browser replay attribution: {error}"),
                    })?;
                    let disposition = browser_store
                        .disposition(&existing_receipt_id)
                        .await
                        .map_err(|error| ToolError {
                            message: format!("inspect browser recovery disposition: {error}"),
                        })?;
                    use super::browser_recovery::BrowserRecoveryDisposition as Disposition;
                    match disposition {
                        Disposition::AwaitingSettlement | Disposition::ObservedApplied => {
                            browser_store
                                .settle(&existing_receipt_id, chrono::Utc::now().timestamp_millis())
                                .await
                                .map_err(|error| ToolError {
                                    message: format!("settle observed browser receipt: {error}"),
                                })?;
                            return Ok(MutationAdmission::Replay(replay_result(
                                command,
                                kind,
                                Some(ObservationState::Applied),
                            )));
                        }
                        Disposition::SettledCommitted | Disposition::SettledReconciled => {
                            return Ok(MutationAdmission::Replay(replay_result(
                                command,
                                kind,
                                Some(ObservationState::Applied),
                            )));
                        }
                        Disposition::Prepared
                        | Disposition::ReplayableExactGeneration
                        | Disposition::ReplayableDigestCas
                            if ctx.mutation_permit.is_some() =>
                        {
                            let operation = browser_store
                                .operation_permit(&existing_receipt_id)
                                .await
                                .map_err(|error| ToolError {
                                    message: format!("load browser retry permit: {error}"),
                                })?;
                            return Ok(MutationAdmission::Dispatch {
                                receipt_id: Some(existing_receipt_id),
                                browser_execution: Some(
                                    super::browser_recovery::BrowserExecutionPermit {
                                        operation,
                                        recovery: ctx.mutation_permit.clone(),
                                    },
                                ),
                            });
                        }
                        Disposition::Conflict => {
                            return Ok(MutationAdmission::Waiting(waiting_result(
                                command,
                                kind,
                                "browser_observation_conflict",
                            )));
                        }
                        _ => {
                            return Ok(MutationAdmission::Waiting(waiting_result(
                                command,
                                kind,
                                "browser_external_state_uncertain",
                            )));
                        }
                    }
                }
                if let Some(contract) = sqlx::query(
                    "SELECT safe_locator_json, precondition_digest,
                            expected_postcondition_digest, last_dispatch_epoch
                     FROM side_effect_observation_contracts WHERE receipt_id=?
                       AND objective_id=? AND binding_id=? AND action_fingerprint=?
                       AND operation_domain='tool_file' AND observer_kind='file_content_sha256_v1'",
                )
                .bind(&existing_receipt_id)
                .bind(&objective_id)
                .bind(&binding_id)
                .bind(&action_fingerprint)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|error| ToolError {
                    message: format!("load file observation contract: {error}"),
                })? {
                    let safe_locator_json: String = contract.get("safe_locator_json");
                    let precondition_digest: String = contract.get("precondition_digest");
                    let expected_postcondition_digest: String =
                        contract.get("expected_postcondition_digest");
                    let observation = if let Err(state) = bound_file_target(
                        &ctx.working_directory, args, &safe_locator_json,
                    ) {
                        FileObservation { state, observed_digest: None }
                    } else {
                        observe_file_contract(
                            &ctx.working_directory,
                            &safe_locator_json,
                            &precondition_digest,
                            &expected_postcondition_digest,
                        )
                        .await
                    };
                    let now = chrono::Utc::now().timestamp_millis();
                    sqlx::query(
                        "UPDATE side_effect_observation_contracts
                         SET state=?, observed_digest=?,
                             observation_count=observation_count+1, observed_at=?
                         WHERE receipt_id=?",
                    )
                    .bind(observation.state.as_str())
                    .bind(&observation.observed_digest)
                    .bind(now)
                    .bind(&existing_receipt_id)
                    .execute(&mut *tx)
                    .await
                    .map_err(|error| ToolError {
                        message: format!("persist file observation: {error}"),
                    })?;

                    match observation.state {
                        ObservationState::Applied => {
                            let summary = serde_json::json!({"status": "done"}).to_string();
                            sqlx::query(
                                "UPDATE side_effect_receipts
                                 SET status='reconciled', summary_json=?, observed_at=?
                                 WHERE id=? AND status IN ('started','unknown')",
                            )
                            .bind(summary)
                            .bind(now)
                            .bind(&existing_receipt_id)
                            .execute(&mut *tx)
                            .await
                            .map_err(|error| ToolError {
                                message: format!("reconcile applied file receipt: {error}"),
                            })?;
                            tx.commit().await.map_err(|error| ToolError {
                                message: format!("commit applied file observation: {error}"),
                            })?;
                            return Ok(MutationAdmission::Replay(replay_result(
                                command,
                                kind,
                                Some(ObservationState::Applied),
                            )));
                        }
                        ObservationState::StillUnknown => {
                            tx.commit().await.map_err(|error| ToolError {
                                message: format!("commit unknown file observation: {error}"),
                            })?;
                            return Ok(MutationAdmission::Waiting(waiting_result(
                                command,
                                kind,
                                "external_state_uncertain",
                            )));
                        }
                        ObservationState::Conflict => {
                            tx.commit().await.map_err(|error| ToolError {
                                message: format!("commit conflicting file observation: {error}"),
                            })?;
                            return Ok(MutationAdmission::Waiting(waiting_result(
                                command,
                                kind,
                                "tool_observation_conflict",
                            )));
                        }
                        ObservationState::DefinitelyNotApplied => {
                            let Some(permit) = ctx.mutation_permit.as_ref() else {
                                tx.commit().await.map_err(|error| ToolError {
                                    message: format!(
                                        "commit not-applied file observation without permit: {error}"
                                    ),
                                })?;
                                return Ok(MutationAdmission::Waiting(waiting_result(
                                    command,
                                    kind,
                                    "external_state_uncertain",
                                )));
                            };
                            let other_uncertain: i64 = sqlx::query_scalar(
                                "SELECT COUNT(*) FROM side_effect_receipts
                                 WHERE objective_id=? AND binding_id=? AND id<>?
                                   AND status IN ('started','unknown')",
                            )
                            .bind(&objective_id)
                            .bind(&binding_id)
                            .bind(&existing_receipt_id)
                            .fetch_one(&mut *tx)
                            .await
                            .map_err(|error| ToolError {
                                message: format!("inspect competing mutation receipts: {error}"),
                            })?;
                            if other_uncertain > 0 {
                                tx.commit().await.map_err(|error| ToolError {
                                    message: format!(
                                        "commit competing mutation observation: {error}"
                                    ),
                                })?;
                                return Ok(MutationAdmission::Waiting(waiting_result(
                                    command,
                                    kind,
                                    "external_state_uncertain",
                                )));
                            }
                            let admitted = sqlx::query(
                                "UPDATE side_effect_observation_contracts
                                 SET last_dispatch_epoch=?, observed_at=?
                                 WHERE receipt_id=? AND state='definitely_not_applied'
                                   AND last_dispatch_epoch<?",
                            )
                            .bind(permit.claim_epoch)
                            .bind(now)
                            .bind(&existing_receipt_id)
                            .bind(permit.claim_epoch)
                            .execute(&mut *tx)
                            .await
                            .map_err(|error| ToolError {
                                message: format!("admit observed file retry: {error}"),
                            })?;
                            if admitted.rows_affected() != 1 {
                                tx.commit().await.map_err(|error| ToolError {
                                    message: format!("commit fenced file retry: {error}"),
                                })?;
                                return Ok(MutationAdmission::Waiting(waiting_result(
                                    command,
                                    kind,
                                    "external_state_uncertain",
                                )));
                            }
                            tx.commit().await.map_err(|error| ToolError {
                                message: format!("commit observed file retry: {error}"),
                            })?;
                            return Ok(MutationAdmission::Dispatch {
                                receipt_id: Some(existing_receipt_id),
                                browser_execution: None,
                            });
                        }
                    }
                }
                if let Some(contract) = sqlx::query(
                    "SELECT state, dispatch_claim_epoch
                     FROM tool_recovery_contracts WHERE receipt_id=?",
                )
                .bind(&existing_receipt_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|error| ToolError {
                    message: format!("load generic Tool recovery contract: {error}"),
                })? {
                    let state: String = contract.get("state");
                    let dispatch_claim_epoch: i64 = contract.get("dispatch_claim_epoch");
                    let Some(permit) = ctx.mutation_permit.as_ref() else {
                        tx.commit().await.map_err(|error| ToolError {
                            message: format!("commit unowned Tool recovery observation: {error}"),
                        })?;
                        return Ok(MutationAdmission::Waiting(waiting_result(
                            command,
                            kind,
                            "external_state_uncertain",
                        )));
                    };
                    // `<=`, not `==`: the observation proves the effect never
                    // landed, and that proof does not expire when the claim does.
                    // Pinning to one epoch meant a restart or a new recovery
                    // generation could never admit the retry the reconciler had
                    // just authorised, so the receipt stayed `unknown` and its
                    // `uncertain > 0` fence blocked every later mutation. The
                    // file observer already admits from any later epoch
                    // (`last_dispatch_epoch<?`); this is the same rule.
                    if state == "observed_unchanged" && dispatch_claim_epoch <= permit.claim_epoch {
                        let now = chrono::Utc::now().timestamp_millis();
                        let admitted = sqlx::query(
                            "UPDATE tool_recovery_contracts
                             SET state='dispatching', dispatch_generation=dispatch_generation+1,
                                 dispatch_owner=?, dispatch_claim_epoch=?,
                                 dispatch_started_at=?, updated_at=?
                             WHERE receipt_id=? AND state='observed_unchanged'
                               AND dispatch_claim_epoch<=?",
                        )
                        .bind(&permit.owner)
                        .bind(permit.claim_epoch)
                        .bind(now)
                        .bind(now)
                        .bind(&existing_receipt_id)
                        .bind(permit.claim_epoch)
                        .execute(&mut *tx)
                        .await
                        .map_err(|error| ToolError {
                            message: format!("admit exact Tool retry: {error}"),
                        })?;
                        if admitted.rows_affected() == 1 {
                            tx.commit().await.map_err(|error| ToolError {
                                message: format!("commit exact Tool retry: {error}"),
                            })?;
                            return Ok(MutationAdmission::Dispatch {
                                receipt_id: Some(existing_receipt_id),
                                browser_execution: None,
                            });
                        }
                    }
                    tx.commit().await.map_err(|error| ToolError {
                        message: format!("commit fenced Tool retry: {error}"),
                    })?;
                    return Ok(MutationAdmission::Waiting(waiting_result(
                        command,
                        kind,
                        "external_state_uncertain",
                    )));
                }
            }
        }

        // CF-TRS-R5 (U29): a receipt an older build left `unknown` after a call
        // that provably never landed must not fence this Objective forever.
        // The historical row is not trusted or rewritten on a status code: the
        // guarded resource is re-observed and must still match the digest
        // captured when the receipt was opened. Bounded to this Objective's
        // binding and to 8 rows per round, so a fence never becomes a scan, and
        // `never_after_dispatch` contracts are excluded for the same reason as
        // in `settle_mutation_receipt`.
        let revisitable: Vec<String> = sqlx::query_scalar(
            "SELECT receipt.id FROM side_effect_receipts receipt
             JOIN tool_recovery_contracts contract ON contract.receipt_id = receipt.id
             WHERE receipt.objective_id=? AND receipt.binding_id=?
               AND receipt.status IN ('started','unknown')
               AND contract.state IN ('dispatching','unknown','observed_unchanged','still_unknown')
               AND contract.replay_policy <> 'never_after_dispatch'
             ORDER BY receipt.created_at
             LIMIT 8",
        )
        .bind(&objective_id)
        .bind(&binding_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(|error| ToolError {
            message: format!("select revisitable uncertain receipts: {error}"),
        })?;
        for receipt in &revisitable {
            super::tool_recovery::ToolRecoveryStore::new(self.db.clone())
                .settle_no_effect_in_tx(
                    &mut tx,
                    receipt,
                    &ctx.working_directory,
                    "observed_unchanged_no_effect",
                    "reobserved_without_effect",
                )
                .await
                .map_err(|error| ToolError {
                    message: format!("re-observe uncertain receipt {receipt}: {error}"),
                })?;
        }

        // Name the oldest blocker, not just the count: a fence that reports
        // only "something is uncertain" makes every round of a loop look
        // identical, which is exactly why 2026-09-08 took a database audit to
        // explain.
        let blocker: Option<(String, i64, i64)> = sqlx::query_as(
            "SELECT id, status = 'unknown', created_at FROM side_effect_receipts
             WHERE objective_id=? AND binding_id=?
               AND status IN ('started','unknown')
             ORDER BY created_at
             LIMIT 1",
        )
        .bind(&objective_id)
        .bind(&binding_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| ToolError {
            message: format!("inspect uncertain mutation receipts: {error}"),
        })?;
        if let Some((receipt_id, is_unknown, created_at)) = blocker {
            tx.commit().await.map_err(|error| ToolError {
                message: format!("commit uncertain mutation attribution: {error}"),
            })?;
            return Ok(MutationAdmission::Waiting(waiting_result_with_detail(
                command,
                kind,
                "external_state_uncertain",
                serde_json::json!({
                    "receipt_id": receipt_id,
                    "receipt_status": if is_unknown == 1 { "unknown" } else { "started" },
                    "unsettled_ms": chrono::Utc::now().timestamp_millis() - created_at,
                }),
            )));
        }

        // Existing receipts are authoritative even when the original
        // precondition (for example edit_file.old_text) can no longer be
        // reconstructed after the effect. Only a genuinely new dispatch must
        // present an observer before side_effect_started is persisted.
        if is_mcp_tool
            || (!specialized && file_observation.is_none() && generic_observation.is_none())
        {
            tx.commit().await.map_err(|error| ToolError {
                message: format!("commit missing Tool observer attribution: {error}"),
            })?;
            // R2 (and R1 for a file tool): a command with no possible
            // observation never ran and never will, so this is a deterministic
            // verdict for the agent rather than a system fault to reconcile.
            // Name the actual family: calling an unobservable local edit
            // "远端推送" sent the agent hunting for a `deliver_changes` that had
            // nothing to do with its problem.
            if let FileObservationAdmission::Refused(reason) = &file_admission {
                return Ok(MutationAdmission::Refused(mutation_refusal_result(
                    command,
                    kind,
                    "file_mutation_arguments_invalid",
                    reason.clone(),
                )));
            }
            let (code, reason) =
                unobservable_mutation_refusal(is_mcp_tool, &call.function.name, command);
            return Ok(MutationAdmission::Refused(mutation_refusal_result(
                command, kind, code, reason,
            )));
        }

        // A recovery can change the provider arguments without acquiring a
        // new user intent. Match the last file effect by the physical target
        // already resolved by prepare_file_observation, not by the new call.
        if let Some(plan) = file_observation.as_ref().filter(|_| !is_task && ctx.mutation_permit.is_some()) {
            let chain: Vec<(String, String)> = sqlx::query_as(
                "SELECT c.precondition_digest, c.expected_postcondition_digest
                 FROM side_effect_observation_contracts c
                 JOIN side_effect_receipts r ON r.id=c.receipt_id
                   AND r.objective_id=c.objective_id AND r.binding_id=c.binding_id
                   AND r.action_fingerprint=c.action_fingerprint
                 WHERE c.objective_id=?1 AND c.binding_id=?2
                   AND c.operation_domain='tool_file' AND c.observer_kind='file_content_sha256_v1'
                   AND r.status IN ('committed','reconciled')
                   AND (c.state='applied' OR c.state='conflict')
                   AND json_extract(c.safe_locator_json,'$.workspace_relative_path')
                        =json_extract(?3,'$.workspace_relative_path')
                   AND (json_extract(c.safe_locator_json,'$.workspace_digest') IS NULL
                        OR json_extract(c.safe_locator_json,'$.workspace_digest')
                           =json_extract(?3,'$.workspace_digest'))
                 ORDER BY r.rowid",
            )
            .bind(&objective_id)
            .bind(&binding_id)
            .bind(&plan.safe_locator_json)
            .fetch_all(&mut *tx)
            .await
            .map_err(dispatch_db_error)?;
            // A preserving edit may be the latest receipt. The discontinuity
            // before it remains evidence of external work until a new root.
            let changed = chain.last().is_some_and(|last| last.1 != plan.precondition_digest)
                || chain.windows(2).any(|pair| pair[0].1 != pair[1].0);
            // A full writer can append the exact current bytes plus a suffix.
            // A batch edit must keep every matched span. Neither may erase a
            // prior external change or turn a no-op into a new baseline.
            let preserves = plan.appends_existing
                || (call.function.name == "edit_file"
                    && crate::tools::edit::plan_from_args(args).is_ok_and(|edit| edit.preserves_text()));
            if changed && (!preserves || plan.precondition_digest == plan.expected_postcondition_digest
                || chain.iter().any(|(_, after)| *after == plan.expected_postcondition_digest))
            {
                tx.commit().await.map_err(dispatch_db_error)?;
                return Ok(MutationAdmission::Refused(mutation_refusal_result(
                    command, kind, "tool_receipt_stale",
                    "无法核实当前文件仍是上次写入的结果，已拒绝本次写入。请先读取当前文件再决定下一步。".into(),
                )));
            }
        }

        mark_side_effect_started_in_tx(
            &mut tx,
            &objective_id,
            revision,
            &binding_id,
            resource_generation,
        )
        .await?;

        // The primary key is deliberately deterministic. It gives every new
        // writer a database-enforced cross-revision collision even on schemas
        // whose older composite UNIQUE constraint still included `revision`.
        let receipt_id = opaque_digest(&["side_effect_receipt", &idempotency_key]);
        let now = chrono::Utc::now().timestamp_millis();
        sqlx::query(
            "INSERT INTO side_effect_receipts
             (id, objective_id, binding_id, revision, action_fingerprint,
              idempotency_key, status, created_at, observed_at)
             VALUES (?, ?, ?, ?, ?, ?, 'started', ?, ?)",
        )
        .bind(&receipt_id)
        .bind(&objective_id)
        .bind(&binding_id)
        .bind(revision)
        .bind(&action_fingerprint)
        .bind(&idempotency_key)
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|error| ToolError {
            message: format!("persist started mutation receipt: {error}"),
        })?;
        sqlx::query(
            "INSERT INTO tool_recovery_call_links (receipt_id, tool_call_id, created_at)
             VALUES (?, ?, ?)",
        )
        .bind(&receipt_id)
        .bind(&trace_id)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|error| ToolError {
            message: format!("persist Tool receipt call link: {error}"),
        })?;
        let browser_execution = if call.function.name == "browser_session" {
            let plan =
                browser_observation_plan(args, &receipt_id, resource_id, &ctx.working_directory)
                    .ok_or_else(|| ToolError {
                        message: "browser mutation lacks a durable observation plan".into(),
                    })?;
            let operation = super::browser_recovery::BrowserRecoveryStore::create_prepared_in_tx(
                &mut tx,
                super::browser_recovery::BrowserPreparedOperation {
                    receipt_id: receipt_id.clone(),
                    objective_id: objective_id.clone(),
                    objective_revision: revision,
                    binding_id: binding_id.clone(),
                    resource_generation,
                    action_fingerprint: action_fingerprint.clone(),
                    tool_call_id: trace_id.clone(),
                    action: plan.action,
                    session_id: plan.session_id,
                    session_generation: 1,
                    observer_kind: plan.observer_kind,
                    safe_locator_json: plan.safe_locator_json,
                    precondition_digest: plan.precondition_digest,
                    expected_postcondition_digest: plan.expected_postcondition_digest,
                    now,
                },
            )
            .await
            .map_err(|error| ToolError {
                message: format!("persist browser recovery contract: {error}"),
            })?;
            Some(super::browser_recovery::BrowserExecutionPermit {
                operation,
                recovery: ctx.mutation_permit.clone(),
            })
        } else {
            None
        };
        if let Some(observation) = file_observation {
            let dispatch_epoch = ctx
                .mutation_permit
                .as_ref()
                .map(|permit| permit.claim_epoch)
                .unwrap_or(0);
            sqlx::query(
                "INSERT INTO side_effect_observation_contracts
                 (receipt_id, objective_id, binding_id, action_fingerprint,
                  operation_domain, observer_kind, safe_locator_json,
                  precondition_digest, expected_postcondition_digest, state,
                  last_dispatch_epoch, observation_count, created_at, observed_at)
                 VALUES (?, ?, ?, ?, 'tool_file', 'file_content_sha256_v1', ?, ?, ?,
                         'definitely_not_applied', ?, 0, ?, ?)",
            )
            .bind(&receipt_id)
            .bind(&objective_id)
            .bind(&binding_id)
            .bind(&action_fingerprint)
            .bind(observation.safe_locator_json)
            .bind(observation.precondition_digest)
            .bind(observation.expected_postcondition_digest)
            .bind(dispatch_epoch)
            .bind(now)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(|error| ToolError {
                message: format!("persist file observation contract: {error}"),
            })?;
        } else if let Some(observation) = generic_observation {
            super::tool_recovery::ToolRecoveryStore::create_contract_in_tx(
                &mut tx,
                &receipt_id,
                &objective_id,
                revision,
                &binding_id,
                resource_generation,
                &action_fingerprint,
                &trace_id,
                observation,
                ctx.mutation_permit
                    .as_ref()
                    .map(|permit| permit.owner.as_str()),
                ctx.mutation_permit
                    .as_ref()
                    .map(|permit| permit.claim_epoch)
                    .unwrap_or(0),
                now,
            )
            .await
            .map_err(|error| ToolError {
                message: format!("persist Tool recovery contract: {error}"),
            })?;
        }
        tx.commit().await.map_err(|error| ToolError {
            message: format!("commit started mutation receipt: {error}"),
        })?;
        Ok(MutationAdmission::Dispatch {
            receipt_id: Some(receipt_id),
            browser_execution,
        })
    }

    async fn settle_mutation_receipt(
        &self,
        receipt_id: &str,
        result: Option<&ToolInvocationResult>,
        ctx: &ToolCtx,
    ) -> Result<(), ToolError> {
        let succeeded = result
            .is_some_and(|result| result.status == ToolExecutionStatus::Done && !result.is_error);
        // These native file refusals occur strictly before atomic_write.
        // Do not leave this known non-dispatch as an unknown side effect
        // blocking completion even after the user starts a new root.
        if let Some(permit) = ctx.mutation_permit.as_ref().filter(|_| {
            result.and_then(|r| r.metadata.as_ref()).is_some_and(|meta| {
                meta["not_executed"] == true
                    && matches!(meta["code"].as_str(), Some("tool_receipt_stale" | "mutation_permit_lost"))
            })
        }) {
            // A retry reuses the old unknown receipt. Unlike a fresh start,
            // it needs the observer's positive preimage match and the exact
            // dispatch and binding generations, even if the lease just expired.
            let settled = sqlx::query(
                "UPDATE side_effect_receipts SET status='cancelled', observed_at=?
                 WHERE id=? AND objective_id=? AND binding_id=? AND status IN ('started','unknown')
                   AND EXISTS(SELECT 1 FROM side_effect_observation_contracts c
                       JOIN objective_bindings b ON b.id=c.binding_id AND b.objective_id=c.objective_id
                       WHERE c.receipt_id=side_effect_receipts.id AND c.operation_domain='tool_file'
                         AND c.observer_kind='file_content_sha256_v1'
                         AND c.objective_id=side_effect_receipts.objective_id
                         AND c.binding_id=side_effect_receipts.binding_id
                         AND c.action_fingerprint=side_effect_receipts.action_fingerprint
                         AND c.state='definitely_not_applied' AND c.last_dispatch_epoch=?
                         AND b.resource_generation=?
                         AND (side_effect_receipts.status='started'
                              OR (c.observation_count>0 AND c.observed_digest=c.precondition_digest)))",
            )
            .bind(chrono::Utc::now().timestamp_millis())
            .bind(receipt_id)
            .bind(&permit.objective_id)
            .bind(&permit.binding_id)
            .bind(permit.claim_epoch)
            .bind(permit.resource_generation)
            .execute(&self.db)
            .await
            .map_err(|error| ToolError { message: format!("settle fenced file write: {error}") })?;
            if settled.rows_affected() == 0 {
                tracing::debug!("file refusal left receipt intact: retry proof changed or already settled");
            }
            return Ok(());
        }
        let recovery = super::tool_recovery::ToolRecoveryStore::new(self.db.clone());
        let rejected_code = result.and_then(|result| {
            let metadata = result.metadata.as_ref()?;
            (result.is_error
                && result.status == ToolExecutionStatus::Error
                && metadata
                    .get("command_repair_required")
                    .and_then(serde_json::Value::as_bool)
                    == Some(true))
            .then(|| metadata.get("code").and_then(serde_json::Value::as_str))
            .flatten()
            .filter(|code| {
                matches!(
                    *code,
                    "command_not_found" | "invalid_invocation" | "shell_unavailable"
                )
            })
        });
        if let Some(code) = rejected_code {
            if recovery
                .settle_rejected_foreground(receipt_id, &ctx.working_directory, code)
                .await
                .map_err(|error| ToolError {
                    message: format!("settle rejected Tool recovery contract: {error}"),
                })?
            {
                return Ok(());
            }
        }
        // CF-TRS-R1/R2 (U29): a tool that failed or was refused without ever
        // touching its guarded resource must settle as "no effect" instead of
        // leaving an `unknown` receipt that fences every later edit. The tool's
        // error text is not the evidence — `settle_no_effect_foreground`
        // re-observes the guarded resource and only settles when it still
        // matches the digest taken when the receipt was opened, so a call that
        // did land keeps its `unknown` receipt.
        // `never_after_dispatch` contracts stay excluded on purpose: for a
        // general command the resource digest cannot prove that nothing escaped
        // to the outside world, so those keep the conservative path.
        if let Some(result) = result.filter(|result| result.is_error) {
            let policy: Option<String> = sqlx::query_scalar(
                "SELECT replay_policy FROM tool_recovery_contracts WHERE receipt_id=?",
            )
            .bind(receipt_id)
            .fetch_optional(&self.db)
            .await
            .map_err(|error| ToolError {
                message: format!("load receipt replay policy before settlement: {error}"),
            })?;
            if policy.as_deref() != Some("never_after_dispatch") {
                let code = result
                    .metadata
                    .as_ref()
                    .and_then(|metadata| metadata.get("code"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("refused_before_execution");
                if recovery
                    .settle_no_effect_foreground(
                        receipt_id,
                        &ctx.working_directory,
                        "observed_unchanged_no_effect",
                        code,
                    )
                    .await
                    .map_err(|error| ToolError {
                        message: format!("settle a refused Tool receipt without effect: {error}"),
                    })?
                {
                    return Ok(());
                }
            }
        }
        if recovery
            .settle_foreground(receipt_id, &ctx.working_directory, succeeded)
            .await
            .map_err(|error| ToolError {
                message: format!("settle generic Tool recovery contract: {error}"),
            })?
        {
            return Ok(());
        }
        let browser_contract: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM browser_recovery_contracts WHERE receipt_id=?",
        )
        .bind(receipt_id)
        .fetch_one(&self.db)
        .await
        .map_err(|error| ToolError {
            message: format!("load settling browser contract: {error}"),
        })?;
        if browser_contract == 1 {
            let succeeded = result.is_some_and(|result| {
                result.status == ToolExecutionStatus::Done && !result.is_error
            });
            if succeeded {
                let settlement =
                    super::browser_recovery::BrowserRecoveryStore::new(self.db.clone())
                        .settle(receipt_id, chrono::Utc::now().timestamp_millis())
                        .await
                        .map_err(|error| ToolError {
                            message: format!("settle browser recovery contract: {error}"),
                        })?;
                if !matches!(
                    settlement,
                    super::browser_recovery::BrowserSettlement::Committed
                        | super::browser_recovery::BrowserSettlement::Reconciled
                ) {
                    return Err(ToolError {
                        message: format!(
                            "browser action returned success without durable settlement: {settlement:?}"
                        ),
                    });
                }
                return Ok(());
            }
            sqlx::query(
                "UPDATE side_effect_receipts SET status='unknown', observed_at=?
                 WHERE id=? AND status IN ('started','unknown')",
            )
            .bind(chrono::Utc::now().timestamp_millis())
            .bind(receipt_id)
            .execute(&self.db)
            .await
            .map_err(|error| ToolError {
                message: format!("persist browser mutation uncertainty: {error}"),
            })?;
            return Ok(());
        }
        let contract = sqlx::query(
            "SELECT safe_locator_json, precondition_digest, expected_postcondition_digest
             FROM side_effect_observation_contracts WHERE receipt_id=?",
        )
        .bind(receipt_id)
        .fetch_optional(&self.db)
        .await
        .map_err(|error| ToolError {
            message: format!("load settling file observation contract: {error}"),
        })?;
        let mut post_dispatch_observation = None;
        if let Some(contract) = contract {
            let safe_locator_json: String = contract.get("safe_locator_json");
            let precondition_digest: String = contract.get("precondition_digest");
            let expected_postcondition_digest: String =
                contract.get("expected_postcondition_digest");
            let observation = observe_file_contract(
                &ctx.working_directory,
                &safe_locator_json,
                &precondition_digest,
                &expected_postcondition_digest,
            )
            .await;
            sqlx::query(
                "UPDATE side_effect_observation_contracts
                 SET state=?, observed_digest=?,
                     observation_count=observation_count+1, observed_at=?
                 WHERE receipt_id=?",
            )
            .bind(observation.state.as_str())
            .bind(&observation.observed_digest)
            .bind(chrono::Utc::now().timestamp_millis())
            .bind(receipt_id)
            .execute(&self.db)
            .await
            .map_err(|error| ToolError {
                message: format!("persist settling file observation: {error}"),
            })?;
            post_dispatch_observation = Some(observation.state);
        }
        let succeeded = result
            .is_some_and(|result| result.status == ToolExecutionStatus::Done && !result.is_error);
        let observation_confirms_success =
            post_dispatch_observation.is_none_or(|state| state == ObservationState::Applied);
        let (status, summary_json) = if succeeded && observation_confirms_success {
            let summary = serde_json::json!({
                "status": "done",
            });
            ("committed", Some(summary.to_string()))
        } else {
            ("unknown", None)
        };
        let updated = sqlx::query(
            "UPDATE side_effect_receipts
             SET status=?, summary_json=?, observed_at=?
             WHERE id=? AND status IN ('started','unknown')",
        )
        .bind(status)
        .bind(summary_json)
        .bind(chrono::Utc::now().timestamp_millis())
        .bind(receipt_id)
        .execute(&self.db)
        .await
        .map_err(|error| ToolError {
            message: format!("persist mutation receipt outcome: {error}"),
        })?;
        if updated.rows_affected() != 1 {
            return Err(ToolError {
                message: format!("mutation receipt {receipt_id} changed before settlement"),
            });
        }
        Ok(())
    }
}

async fn mark_side_effect_started_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    objective_id: &str,
    revision: i64,
    binding_id: &str,
    resource_generation: i64,
) -> Result<(), ToolError> {
    let objective_started =
        sqlx::query("UPDATE objectives SET side_effect_started=1 WHERE id=? AND revision=?")
            .bind(objective_id)
            .bind(revision)
            .execute(&mut **tx)
            .await
            .map_err(|error| ToolError {
                message: format!("mark Objective side effect started: {error}"),
            })?;
    let binding_started = sqlx::query(
        "UPDATE objective_bindings SET side_effect_started=1, updated_at=?
         WHERE id=? AND objective_id=? AND resource_generation=?",
    )
    .bind(chrono::Utc::now().timestamp_millis())
    .bind(binding_id)
    .bind(objective_id)
    .bind(resource_generation)
    .execute(&mut **tx)
    .await
    .map_err(|error| ToolError {
        message: format!("mark Objective binding side effect started: {error}"),
    })?;
    if objective_started.rows_affected() != 1 || binding_started.rows_affected() != 1 {
        return Err(ToolError {
            message: "Objective identity changed before mutation dispatch".into(),
        });
    }
    Ok(())
}

#[async_trait::async_trait]
impl ToolBackend for DesktopToolBackend {
    async fn pending_delivery(&self, session_id: &str, cwd: &Path) -> Result<bool, ToolError> {
        let ceiling = super::fetch_session_delivery_ceiling(&self.db, session_id).await
            .unwrap_or(self.settings.read().await.delivery_ceiling);
        pending_workspace_delivery(&self.db, session_id, cwd, ceiling.rank() > 0).await
    }
    async fn thin_mode(&self, session_id: &str) -> bool { super::thin::is_thin(&self.db, session_id).await }
    async fn external_wait_completion_hint(&self, session_id: &str) -> Option<String> {
        if super::thin::is_thin(&self.db, session_id).await {
            return super::thin::external_wait_hint(&self.db, session_id).await;
        }
        // Older/headless databases may not have delivery tables yet.
        let exists: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='delivery_runs'")
            .fetch_one(&self.db).await.unwrap_or(0);
        if exists == 0 {
            return None;
        }
        let pending = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM delivery_runs WHERE session_id=?
             AND status NOT IN ('completed','failed','cancelled','rejected')
             AND stage IN ('ci','ci_observation','merge','merge_queue','release')",
        ).bind(session_id).fetch_one(&self.db).await;
        match pending {
            Ok(count) => super::background_tasks::external_wait_completion_hint(&self.db, session_id, count > 0).await,
            Err(_) => Some("未能核验交付状态；请在当前回合重新检查，或报告最后确认的状态。".into()),
        }
    }

    async fn list_schemas(&self) -> Vec<ToolDefinition> {
        // Desktop surface = native tools + every connected MCP tool. (The
        // anonymous KB-tool strip stays in the loop for now — it depends on the
        // run's anonymous flag; folded in when the loop moves in slice 4.6.)
        let mut defs = {
            // 视觉模型自己就能看图，不该再看到 `view_image`。
            let settings = self.settings.read().await;
            let endpoint = settings.default_endpoint.clone();
            let model = settings
                .endpoints
                .get(&endpoint)
                .and_then(|route| route.active_model.clone())
                .unwrap_or_else(|| settings.default_model.clone());
            let has_vision =
                crate::agent::context::model_supports_vision(&settings, &endpoint, &model);
            crate::tools::definitions_for_capability(has_vision)
        };
        let mcp_tools = self.mcp_manager.list_all_tools().await;
        if let Ok(mut names) = self.mcp_tool_names.write() {
            names.clear();
            names.extend(mcp_tools.iter().map(|tool| tool.name.clone()));
        }
        for mcp_tool in &mcp_tools {
            defs.push(super::mcp_tool_to_definition(mcp_tool));
        }
        defs
    }

    async fn execute(
        &self,
        call: &ToolCall,
        args: &serde_json::Value,
        ctx: &ToolCtx,
    ) -> Result<ToolInvocationResult, ToolError> {
        self.dispatch_classified(call, args, ctx).await.map_err(|failure| match failure {
            DispatchFailure::Fatal(error) => error,
            DispatchFailure::LocalStoreContended => ToolError { message: crate::storage::db::LOCAL_STORE_CONTENDED.into() },
        })
    }

    async fn dispatch_classified(
        &self, call: &ToolCall, args: &serde_json::Value, ctx: &ToolCtx,
    ) -> Result<ToolInvocationResult, DispatchFailure> {
        if let (Some(session), Some(root), None) =
            (ctx.session_id.as_deref(), ctx.root_turn_id.as_deref(), ctx.task_id.as_ref())
        {
            crate::commands::chat::turn_directory::check_tool(
                &self.db, session, root, &ctx.working_directory,
            ).await.map_err(|error| match error {
                crate::errors::AppError::Db(db) => dispatch_db_error(db),
                other => DispatchFailure::Fatal(ToolError { message: other.to_string() }),
            })?;
        }
        let mcp_server = self.mcp_manager.find_tool_server(&call.function.name).await;
        if let Some(session) = ctx.session_id.as_deref() {
            use crate::commands::pm_runtime::{is_local_router, router_tool_allowed, ROUTER_DENIAL};
            if (mcp_server.is_some() || !router_tool_allowed(&call.function.name))
                && is_local_router(&self.db, session).await.unwrap_or(true)
            {
                return Err(ToolError { message: ROUTER_DENIAL.into() }.into());
            }
        }
        let is_mcp_tool = mcp_server.is_some()
            || self
                .mcp_tool_names
                .read()
                .is_ok_and(|names| names.contains(&call.function.name));
        if codefactory_agent_loop::services::REQUIRED_SANDBOX_ROOT
            .try_with(|root| root.as_ref().is_some_and(|root| {
                is_mcp_tool || call.function.name != "bash" || root != &ctx.working_directory
            }))
            .unwrap_or(false)
        {
            return Err(ToolError { message: "强制沙箱调用的工具或工作区不匹配，未执行。".into() }.into());
        }
        let (command, native_kind) = desktop_command_and_kind(&call.function.name, args);
        let kind = if is_mcp_tool {
            ToolKind::Mutation
        } else {
            native_kind
        };
        let native_tool_known = crate::tools::all_definitions()
            .iter()
            .any(|definition| definition.function.name == call.function.name);
        let requires_receipt = is_mcp_tool
            || (native_tool_known
                && native_requires_mutation_receipt(&call.function.name, args, &kind));
        let admission = if requires_receipt {
            self.mutation_preflight(call, args, ctx, &command, kind.clone(), is_mcp_tool)
                .await?
        } else if bash_needs_restart_guard(&call.function.name, args, &kind)
            && ctx.session_id.is_some()
            // Anonymous chat has a routing ID but no session row. Only a
            // successful lookup may rule out a durable thin session.
            && sqlx::query_scalar::<_, bool>("SELECT delivery_mode='thin' FROM sessions WHERE id=?")
                .bind(ctx.session_id.as_deref())
                .fetch_optional(&self.db)
                .await
                .map_err(dispatch_db_error)?
                .unwrap_or(false)
        {
            // A script can be a runtime probe and still write. Bind its
            // identity before execution without changing approval or making
            // legacy probes require an Objective receipt.
            self.thin_mutation_preflight(call, args, ctx, &command, kind.clone()).await?
        } else {
            MutationAdmission::Unbound
        };
        let (receipt_id, browser_execution) = match admission {
            MutationAdmission::Replay(result)
            | MutationAdmission::Waiting(result)
            | MutationAdmission::Refused(result) => return Ok(result),
            MutationAdmission::Unbound => (None, None),
            MutationAdmission::Dispatch {
                receipt_id,
                browser_execution,
            } => (receipt_id, browser_execution),
        };

        let local_backup = if call.function.name == "bash"
            && args.get("command").and_then(serde_json::Value::as_str).is_some_and(super::trusted_git::sensitive)
        {
            let trusted = match ctx.session_id.as_deref() {
                Some(session) => sqlx::query_scalar::<_, String>("SELECT permission_mode FROM sessions WHERE id=?")
                    .bind(session).fetch_optional(&self.db).await.ok().flatten().as_deref() == Some("trusted"),
                None => false,
            };
            if trusted {
                let roots = match ctx.session_id.as_deref() {
                    Some(session) => super::permission_gateway::registered_git_roots(&self.db, session).await,
                    None => None,
                };
                match roots {
                    Some(roots) if super::trusted_git::registered_rewrite(&roots, &ctx.working_directory, args["command"].as_str().unwrap_or_default()) => {
                        // Repeat the same identity proof and snapshots at dispatch.
                        match super::trusted_git::backup_registered(&roots, &ctx.working_directory, args["command"].as_str().unwrap_or_default()) {
                            Ok(reference) => Some(reference),
                            Err(error) => {
                                let result = invocation_from_output(
                                    crate::tools::ToolOutput::blocked(super::trusted_git::backup_failure_message(&error)),
                                    command,
                                    kind,
                                );
                                if let Some(receipt_id) = receipt_id.as_deref() {
                                    self.settle_mutation_receipt(receipt_id, Some(&result), ctx).await?;
                                }
                                return Ok(result);
                            }
                        }
                    }
                    _ => None,
                }
            } else { None }
        } else { None };
        let exec_ctx = crate::tools::ExecCtx {
            cwd: ctx.working_directory.clone(),
            #[cfg(not(test))]
            app: self.app.clone(),
            db: Some(self.db.clone()),
            session_id: ctx.session_id.clone(),
            root_turn_id: ctx.root_turn_id.clone(),
            task_id: ctx.task_id.clone(),
            outer_receipt_id: receipt_id.clone(),
            mutation_permit: if !is_mcp_tool && ctx.task_id.is_none() && receipt_id.is_some()
                && matches!(call.function.name.as_str(), "write_file" | "edit_file")
            {
                ctx.mutation_permit.clone()
            } else {
                browser_execution.as_ref().and_then(|execution| execution.recovery.clone())
            },
            knowledge_library_ids: ctx.knowledge_library_ids.clone(),
            settings: Some(self.settings.read().await.clone()),
        };

        // MCP-first, then native dispatch — precedence and the `Unknown tool`
        // sentinel are preserved. An MCP error becomes an `is_error` result the
        // model sees; a native-dispatch `Err` is FATAL and aborts the turn.
        let output = if let Some(server_id) = mcp_server {
            match self
                .mcp_manager
                .call_tool(&server_id, &call.function.name, args.clone())
                .await
            {
                Ok(text) => crate::tools::ToolOutput::ok(text),
                Err(e) => crate::tools::ToolOutput::err(format!("MCP error: {e}")),
            }
        } else {
            match crate::tools::dispatch(&call.function.name, args.clone(), &exec_ctx).await {
                Ok(output) => output,
                Err(crate::errors::AppError::ToolArgument(message)) => {
                    crate::tools::ToolOutput::err(message)
                }
                Err(error) => {
                    if let Some(receipt_id) = receipt_id.as_deref() {
                        self.settle_mutation_receipt(receipt_id, None, ctx).await?;
                    }
                    return Err(match error {
                        crate::errors::AppError::Db(db) => dispatch_db_error(db),
                        other => DispatchFailure::Fatal(ToolError { message: other.to_string() }),
                    });
                }
            }
        };

        let mut result = invocation_from_output(output, command, kind);
        // Office tools report success without a byte receipt. Observe their
        // resolved output at completion, before returning it to the model.
        // Missing evidence must never authorize a fresh write on recovery.
        if !is_mcp_tool && result.status == ToolExecutionStatus::Done {
            if let Some(requested) = office_output(&call.function.name, args) {
                let cwd = ctx.working_directory.clone();
                let proof = tokio::task::spawn_blocking(move || {
                    let path = crate::tools::workspace_path::resolve_existing(&cwd, &requested).ok()?;
                    let expected = current_digest(&path)?;
                    Some(serde_json::json!({
                        "target": bytes_digest(path.as_os_str().as_encoded_bytes()),
                        "expected": expected,
                    }))
                }).await.ok().flatten();
                if let Some(proof) = proof {
                    result.metadata.get_or_insert_with(|| serde_json::json!({}))["native_file"] = proof;
                }
            }
        }
        if let Some(reference) = local_backup {
            let metadata = result.metadata.get_or_insert_with(|| serde_json::json!({}));
            metadata["workspace_scope"] = serde_json::json!("own_task");
            metadata["backup_ref"] = serde_json::json!(reference);
        }
        if let Some(session) = ctx.session_id.as_deref() {
            if super::thin::is_thin(&self.db, session).await && call.function.name == "deliver_changes" {
                apply_delivery_wait(&self.db, session, ctx.root_turn_id.as_deref(), &mut result).await?;
            }
        }
        if let Some(receipt_id) = receipt_id.as_deref() {
            self.settle_mutation_receipt(receipt_id, Some(&result), ctx)
                .await?;
        }
        Ok(result)
    }

    fn classify(&self, call: &ToolCall, args: &serde_json::Value) -> (String, ToolKind) {
        if self
            .mcp_tool_names
            .read()
            .is_ok_and(|names| names.contains(&call.function.name))
        {
            (format!("mcp:{}", call.function.name), ToolKind::Mutation)
        } else {
            desktop_command_and_kind(&call.function.name, args)
        }
    }

    /// M15/R3: decide the observation contract's deterministic verdict before
    /// anyone is asked to approve the call.
    ///
    /// Read-only by construction: it re-uses the same pure planners as
    /// [`Self::mutation_preflight`] (`prepare_file_observation` and
    /// `ToolRecoveryStore::prepare`, both of which only PLAN — the
    /// `tool_recovery_contracts` INSERT happens later, on dispatch) and returns
    /// the reason instead of persisting anything. Returning `Some` here means
    /// the tool result is produced without a permission prompt AND without a
    /// `permission_intents` row for a command that was never going to run.
    async fn admission_denial(
        &self,
        call: &ToolCall,
        args: &serde_json::Value,
        ctx: &ToolCtx,
    ) -> Option<String> {
        if super::thin::is_thin(&self.db, ctx.session_id.as_deref().unwrap_or("")).await { return None; }
        let (command, native_kind) = desktop_command_and_kind(&call.function.name, args);
        let is_mcp_tool = self
            .mcp_tool_names
            .read()
            .is_ok_and(|names| names.contains(&call.function.name));
        let kind = if is_mcp_tool {
            ToolKind::Mutation
        } else {
            native_kind
        };
        let native_tool_known = crate::tools::all_definitions()
            .iter()
            .any(|definition| definition.function.name == call.function.name);
        let requires_receipt = is_mcp_tool
            || (native_tool_known
                && native_requires_mutation_receipt(&call.function.name, args, &kind));
        if !requires_receipt {
            return None;
        }
        // Schema migrations are idempotent DDL, not durable business state: the
        // planners below cannot answer without the tables. A failure here fails
        // OPEN (ask as before) — the real fence still runs in
        // `mutation_preflight` before anything executes.
        if self.ensure_observation_schema().await.is_err() {
            return None;
        }
        match prepare_file_observation(&call.function.name, args, &ctx.working_directory).await {
            // R1: an argument verdict is settled before permission exists.
            FileObservationAdmission::Refused(reason) => {
                if !is_mcp_tool && call.function.name == "edit_file"
                    && applied_edit(&self.db, ctx, args).await == Some(true)
                {
                    return None;
                }
                return Some(reason);
            }
            FileObservationAdmission::Plan(_) => return None,
            FileObservationAdmission::NotApplicable => {}
        }
        if is_mcp_tool {
            return Some(unobservable_mutation_refusal(true, &call.function.name, &command).1);
        }
        // Specialized fences carry their own richer verdicts (browser pairing
        // recovery, delivery receipts); leave those to mutation_preflight.
        if matches!(call.function.name.as_str(), "browser_session" | "deliver_changes") {
            return None;
        }
        // A generic observer (workspace file, browser, ...) means the contract
        // can be satisfied, so the call is admissible and the gateway decides.
        let generic_observation = match super::tool_recovery::ToolRecoveryStore::new(self.db.clone())
            .prepare(
                &call.function.name,
                args,
                &ctx.working_directory,
                ctx.session_id.as_deref(),
                ctx.root_turn_id.as_deref(),
            )
            .await
        {
            Ok(plan) => plan,
            // A planner error must never masquerade as "no observation
            // contract": this probe only decides whether to ASK.
            Err(_) => return None,
        };
        if generic_observation.is_some() {
            return None;
        }
        Some(unobservable_mutation_refusal(false, &call.function.name, &command).1)
    }
}

#[cfg(test)]
mod tests {
    //! In `#[cfg(test)]` builds `DesktopToolBackend` has NO `app` field, so
    //! these construct the REAL backend with no `AppHandle` — that headless
    //! constructibility is the whole point of the seam, and it keeps the
    //! unit-test EXE clear of Tauri entrypoints (#166; McpManager/Settings/pool
    //! own no `AppHandle`). This locks the contract the loop relies on: the full
    //! native tool surface runs through `execute`, MCP-first with a native
    //! fallback, and an unknown tool is a clean `is_error` result, not a fatal
    //! `Err`.
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;

    const TEST_SESSION_ID: &str = "session-tool-fencing";
    const TEST_ROOT_TURN_ID: &str = "root-tool-fencing";
    const TEST_OBJECTIVE_ID: &str = "5cf0bf25-2ed8-4cad-a775-f55cd16f0830";
    const TEST_BINDING_ID: &str = "binding-tool-fencing";

    #[tokio::test]
    async fn m160_workspace_facts_cover_committed_dirty_readonly_and_authorization() {
        let backend = backend().await;
        let db = &backend.db;
        sqlx::raw_sql("CREATE TABLE sessions(id TEXT PRIMARY KEY, delivery_authorized INTEGER); INSERT INTO sessions VALUES('synthetic',1);
            CREATE TABLE execution_workspaces(objective_id TEXT, session_id TEXT, worktree_path TEXT, base_sha TEXT, branch_name TEXT, state TEXT, updated_at INTEGER);
            CREATE TABLE delivery_runs(objective_id TEXT, workspace_path TEXT, canonical_head_sha TEXT, canonical_pr_number INTEGER, canonical_pr_url TEXT, reached_ceiling TEXT, status TEXT);")
            .execute(db).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let git = |args: &[&str]| super::super::delivery::git(path, args).unwrap();
        git(&["init"]);
        git(&["config", "user.name", "Synthetic"]);
        git(&["config", "user.email", "synthetic@example.invalid"]);
        std::fs::write(path.join("code.txt"), "base\n").unwrap();
        git(&["add", "code.txt"]); git(&["commit", "-m", "base"]);
        let base = git(&["rev-parse", "HEAD"]);
        sqlx::query("INSERT INTO execution_workspaces VALUES('objective','synthetic',?,?,'synthetic-branch','active',1)")
            .bind(path.to_string_lossy().as_ref()).bind(&base).execute(db).await.unwrap();
        assert!(!pending_workspace_delivery(db, "synthetic", path, true).await.unwrap(), "read-only checkout ends normally");
        std::fs::write(path.join("code.txt"), "implemented\n").unwrap();
        assert!(pending_workspace_delivery(db, "synthetic", path, true).await.unwrap(), "dirty changes need delivery");
        git(&["add", "code.txt"]); git(&["commit", "-m", "fix: synthetic"]);
        assert!(pending_workspace_delivery(db, "synthetic", path, true).await.unwrap(), "committed without PR must continue");
        assert!(!pending_workspace_delivery(db, "synthetic", path, false).await.unwrap(), "ceiling off must not continue");
        sqlx::query("UPDATE sessions SET delivery_authorized=0").execute(db).await.unwrap();
        assert!(!pending_workspace_delivery(db, "synthetic", path, true).await.unwrap(), "no authorization must not continue");
        sqlx::query("UPDATE sessions SET delivery_authorized=1").execute(db).await.unwrap();
        let head = git(&["rev-parse", "HEAD"]);
        sqlx::query("INSERT INTO delivery_runs VALUES('objective',?,?,1,'https://example.invalid/pr/1','pr_open','waiting')")
            .bind(path.to_string_lossy().as_ref()).bind(&head).execute(db).await.unwrap();
        assert!(!pending_workspace_delivery(db, "synthetic", path, true).await.unwrap(), "exact PR head is already delivered");
        sqlx::query("UPDATE delivery_runs SET canonical_head_sha='stale'").execute(db).await.unwrap();
        assert!(pending_workspace_delivery(db, "synthetic", path, true).await.unwrap(), "stale PR head must not cover new commit");
        sqlx::query("UPDATE delivery_runs SET canonical_head_sha=?, reached_ceiling='merged', status='merged'").bind(&head).execute(db).await.unwrap();
        assert!(!pending_workspace_delivery(db, "synthetic", path, true).await.unwrap(), "merged exact head is delivered");
        sqlx::query("DELETE FROM delivery_runs").execute(db).await.unwrap();
        sqlx::raw_sql("CREATE TABLE thin_delivery_refs(session_id TEXT, branch TEXT, pr_number INTEGER); CREATE TABLE thin_delivery_heads(session_id TEXT, branch TEXT, pr_number INTEGER, head_sha TEXT); INSERT INTO thin_delivery_refs VALUES('synthetic','synthetic-branch',1);")
            .execute(db).await.unwrap();
        assert!(pending_workspace_delivery(db, "synthetic", path, true).await.unwrap(), "legacy reference is not proof of head");
        sqlx::query("INSERT INTO thin_delivery_heads VALUES('synthetic','synthetic-branch',1,?)")
            .bind(&head).execute(db).await.unwrap();
        assert!(!pending_workspace_delivery(db, "synthetic", path, true).await.unwrap(), "exact thin receipt works offline");
        git(&["commit", "--allow-empty", "-m", "new head"]);
        assert!(pending_workspace_delivery(db, "synthetic", path, true).await.unwrap(), "old thin receipt cannot cover new head");
        std::fs::write(path.join("new.txt"), "not in PR").unwrap();
        assert!(pending_workspace_delivery(db, "synthetic", path, true).await.unwrap(), "PR does not cover untracked changes");
    }

    async fn backend() -> DesktopToolBackend {
        let db = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE gate_events (id TEXT PRIMARY KEY, session_id TEXT NOT NULL,
            kind TEXT NOT NULL, content TEXT NOT NULL DEFAULT '', message_id TEXT, created_at INTEGER NOT NULL)")
            .execute(&db).await.unwrap();
        DesktopToolBackend {
            db,
            mcp_manager: std::sync::Arc::new(crate::mcp::McpManager::new()),
            settings: std::sync::Arc::new(tokio::sync::RwLock::new(
                crate::config::settings::Settings::default(),
            )),
            mcp_tool_names: std::sync::Arc::new(std::sync::RwLock::new(HashSet::new())),
        }
    }

    /// Materialize only the persisted identities that a mutation permit may
    /// trust. The failure-first tests below deliberately exercise the real
    /// backend seam: no test-only dispatcher or fake receipt store can make a
    /// duplicate external launch look safe.
    async fn objective_backend(waiting_with_foreign_lease: bool) -> DesktopToolBackend {
        let backend = backend().await;
        sqlx::raw_sql(include_str!(
            "../../migrations/0007_unified_objective_control_plane.sql"
        ))
        .execute(&backend.db)
        .await
        .unwrap();
        sqlx::raw_sql(
            "CREATE TABLE sessions (
                 id TEXT PRIMARY KEY,
                 cwd TEXT NOT NULL,
                 kind TEXT NOT NULL DEFAULT 'project',
                 delivery_mode TEXT NOT NULL DEFAULT 'legacy' CHECK (delivery_mode IN ('thin', 'legacy'))
             );
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY,
                 session_id TEXT NOT NULL,
                 role TEXT NOT NULL,
                 content TEXT NOT NULL,
                 tool_calls TEXT,
                 created_at INTEGER NOT NULL
             );
             CREATE TABLE task_runs (
                 id TEXT PRIMARY KEY,
                 cwd TEXT NOT NULL
             );
             CREATE TABLE chat_turn_state (
                 root_turn_id TEXT PRIMARY KEY,
                 session_id TEXT NOT NULL,
                 objective_id TEXT,
                 revision INTEGER NOT NULL
             );
             CREATE TABLE tool_calls (
                 id TEXT PRIMARY KEY,
                 message_id TEXT NOT NULL,
                 tool_name TEXT NOT NULL,
                 arguments TEXT NOT NULL DEFAULT '{}',
                 result TEXT,
                 metadata TEXT,
                 status TEXT NOT NULL DEFAULT 'pending',
                 error TEXT,
                 duration_ms INTEGER,
                 created_at INTEGER NOT NULL,
                 objective_id TEXT,
                 binding_id TEXT,
                 action_signature TEXT,
                 resource_generation INTEGER
             );",
        )
        .execute(&backend.db)
        .await
        .unwrap();

        let now = chrono::Utc::now().timestamp_millis();
        sqlx::query("INSERT INTO sessions (id, cwd) VALUES (?, '.')")
            .bind(TEST_SESSION_ID)
            .execute(&backend.db)
            .await
            .unwrap();
        for (id, role) in [
            (TEST_ROOT_TURN_ID, "user"),
            ("assistant-message", "assistant"),
        ] {
            sqlx::query(
                "INSERT INTO messages (id, session_id, role, content, created_at)
                 VALUES (?, ?, ?, '{}', ?)",
            )
            .bind(id)
            .bind(TEST_SESSION_ID)
            .bind(role)
            .bind(now)
            .execute(&backend.db)
            .await
            .unwrap();
        }
        let status = if waiting_with_foreign_lease {
            "waiting_system"
        } else {
            "active"
        };
        let decision_type = if waiting_with_foreign_lease {
            "waiting"
        } else {
            "continue"
        };
        let remediation_id = waiting_with_foreign_lease.then_some("remediation-tool-fencing");
        let lease_owner = waiting_with_foreign_lease.then_some("replacement-supervisor");
        let lease_expires_at = waiting_with_foreign_lease.then_some(now + 60_000);
        sqlx::query(
            "INSERT INTO objectives
             (id, revision, kind, session_id, root_turn_id, status, decision_type,
              domain, autonomous_completion, requested_acceptance, requires_user_action,
              recovery_owner, remediation_id, lease_owner, lease_expires_at,
              created_surface, created_at, updated_at)
             VALUES (?, 1, 'local_mutation', ?, ?, ?, ?, 'tool', 1,
                     'validated_change', 0, 'objective-supervisor', ?, ?, ?,
                     'test', ?, ?)",
        )
        .bind(TEST_OBJECTIVE_ID)
        .bind(TEST_SESSION_ID)
        .bind(TEST_ROOT_TURN_ID)
        .bind(status)
        .bind(decision_type)
        .bind(remediation_id)
        .bind(lease_owner)
        .bind(lease_expires_at)
        .bind(now)
        .bind(now)
        .execute(&backend.db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO objective_bindings
             (id, objective_id, domain, resource_kind, resource_id,
              resource_generation, identity_digest, created_at, updated_at)
             VALUES (?, ?, 'chat', 'chat_root_turn', ?, 1,
                     'sha256:test-binding', ?, ?)",
        )
        .bind(TEST_BINDING_ID)
        .bind(TEST_OBJECTIVE_ID)
        .bind(TEST_ROOT_TURN_ID)
        .bind(now)
        .bind(now)
        .execute(&backend.db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO chat_turn_state
             (root_turn_id, session_id, objective_id, revision)
             VALUES (?, ?, ?, 1)",
        )
        .bind(TEST_ROOT_TURN_ID)
        .bind(TEST_SESSION_ID)
        .bind(TEST_OBJECTIVE_ID)
        .execute(&backend.db)
        .await
        .unwrap();
        if waiting_with_foreign_lease {
            sqlx::query(
                "INSERT INTO objective_remediations
                 (id, objective_id, binding_id, domain, status, failure_code,
                  failure_signature, strategy, approach_index, attempt_index,
                  next_observation_at, lease_owner, lease_expires_at,
                  created_at, updated_at)
                 VALUES ('remediation-tool-fencing', ?, ?, 'tool', 'claimed',
                         'external_state_uncertain', 'sha256:test-failure',
                         'observe_then_resume', 0, 2, ?,
                         'replacement-supervisor', ?, ?, ?)",
            )
            .bind(TEST_OBJECTIVE_ID)
            .bind(TEST_BINDING_ID)
            .bind(now)
            .bind(now + 60_000)
            .bind(now)
            .bind(now)
            .execute(&backend.db)
            .await
            .unwrap();
        }
        backend
    }

    #[tokio::test]
    async fn desktop_completion_guard_reports_same_turn_ci_wait() {
        let backend = objective_backend(false).await;
        // Synthetic durable forge state; no production database or GitHub writes.
        sqlx::query("CREATE TABLE IF NOT EXISTS delivery_runs (session_id TEXT, status TEXT, stage TEXT)")
            .execute(&backend.db).await.unwrap();
        // The normal fixture does not initialise the delivery coordinator schema.
        sqlx::query("INSERT INTO delivery_runs (session_id,status,stage) VALUES ('watch-session','waiting','ci')")
            .execute(&backend.db).await.unwrap();
        assert!(backend.external_wait_completion_hint("other-session").await.is_none());
        assert!(backend.external_wait_completion_hint("watch-session").await.unwrap().contains("当前回合"));
        sqlx::query("UPDATE delivery_runs SET status='completed' WHERE session_id='watch-session'")
            .execute(&backend.db).await.unwrap();
        assert!(backend.external_wait_completion_hint("watch-session").await.is_none());
    }

    fn call_with_args(id: &str, name: &str, args: &serde_json::Value) -> ToolCall {
        ToolCall {
            id: id.into(),
            r#type: "function".into(),
            function: crate::openrouter::types::FunctionCall {
                name: name.into(),
                arguments: args.to_string(),
            },
        }
    }

    fn append_once_args() -> serde_json::Value {
        if cfg!(windows) {
            serde_json::json!({"command": "Add-Content -Path effect.log -Value once"})
        } else {
            serde_json::json!({"command": "printf 'once\\n' >> effect.log"})
        }
    }

    fn objective_ctx(dir: &std::path::Path) -> ToolCtx {
        ToolCtx {
            working_directory: dir.to_path_buf(),
            session_id: Some(TEST_SESSION_ID.into()),
            root_turn_id: Some(TEST_ROOT_TURN_ID.into()),
            trajectory_session_id: Some(TEST_SESSION_ID.into()),
            ..Default::default()
        }
    }

    fn current_permit(claim_epoch: i64) -> codefactory_agent_loop::tool::MutationPermit {
        codefactory_agent_loop::tool::MutationPermit {
            objective_id: TEST_OBJECTIVE_ID.into(),
            remediation_id: "remediation-tool-fencing".into(),
            owner: "replacement-supervisor".into(),
            claim_epoch,
            binding_id: Some(TEST_BINDING_ID.into()),
            resource_generation: Some(1),
        }
    }

    async fn register_tool_call(
        backend: &DesktopToolBackend,
        tool_call: &ToolCall,
        args: &serde_json::Value,
    ) {
        sqlx::query(
            "INSERT INTO tool_calls
             (id, message_id, tool_name, arguments, status, created_at)
             VALUES (?, 'assistant-message', ?, ?, 'pending', ?)",
        )
        .bind(crate::trajectory::trace_record_id(
            TEST_SESSION_ID,
            &tool_call.id,
        ))
        .bind(&tool_call.function.name)
        .bind(args.to_string())
        .bind(chrono::Utc::now().timestamp_millis())
        .execute(&backend.db)
        .await
        .unwrap();
    }

    fn init_local_git_repo(path: &std::path::Path) {
        let run = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .no_window()
                .args(args)
                .current_dir(path)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            );
        };
        run(&["init", "-q", "--initial-branch=main"]);
        run(&["config", "user.name", "CodeFactory Test"]);
        run(&["config", "user.email", "test@codefactory.invalid"]);
        std::fs::write(path.join("base.txt"), "base\n").unwrap();
        run(&["add", "base.txt"]);
        run(&["commit", "-qm", "base"]);
    }

    #[tokio::test]
    async fn primary_git_mutation_without_managed_workspace_is_fenced_before_receipt() {
        let backend = objective_backend(false).await;
        let repo = tempfile::tempdir().unwrap();
        init_local_git_repo(repo.path());
        let args = serde_json::json!({"path": "blocked.txt", "content": "must not exist\n"});
        let call = call_with_args("workspace-required", "write_file", &args);
        register_tool_call(&backend, &call, &args).await;
        let (command, kind) = backend.classify(&call, &args);

        let admission = backend
            .mutation_preflight(
                &call,
                &args,
                &objective_ctx(repo.path()),
                &command,
                kind,
                false,
            )
            .await
            .unwrap();
        let MutationAdmission::Waiting(result) = admission else {
            panic!("a primary Git mutation without an Objective workspace must wait");
        };
        assert_eq!(
            result
                .metadata
                .as_ref()
                .and_then(|value| value["code"].as_str()),
            Some("managed_workspace_identity_required")
        );
        assert!(!repo.path().join("blocked.txt").exists());
        let receipts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM side_effect_receipts")
            .fetch_one(&backend.db)
            .await
            .unwrap();
        assert_eq!(receipts, 0);
    }

    #[tokio::test]
    async fn m232_delivery_preflight_allows_objective_workspace_routing_from_stale_cwd() {
        let backend = objective_backend(false).await;
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        std::fs::create_dir_all(&source).unwrap();
        init_local_git_repo(&source);
        let workspace = super::super::execution_workspace::allocate_or_attach(
            &backend.db,
            super::super::execution_workspace::ExecutionWorkspaceRequest {
                objective_id: TEST_OBJECTIVE_ID.into(), session_id: Some(TEST_SESSION_ID.into()),
                source_cwd: source.clone(), workspace_container: temp.path().join("managed"),
                process_instance: "synthetic-m232".into(),
            },
        ).await.unwrap();
        let args = serde_json::json!({"title":"fix: continue current task"});
        let call = call_with_args("m232-routing", "deliver_changes", &args);
        register_tool_call(&backend, &call, &args).await;
        let (command, kind) = backend.classify(&call, &args);
        let admission = backend.mutation_preflight(&call, &args, &objective_ctx(&source),
            &command, kind, false).await.unwrap();
        assert!(matches!(admission, MutationAdmission::Dispatch { .. }),
            "delivery must reach its objective-aware routing before cwd verification");
        super::super::execution_workspace::verify_objective_workspace(&backend.db,
            TEST_OBJECTIVE_ID, &workspace.worktree_path).await.unwrap();
        assert!(!source.join("second.txt").exists());
    }

    #[tokio::test]
    async fn primary_git_mutation_dispatches_only_inside_its_managed_workspace() {
        let backend = objective_backend(false).await;
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        std::fs::create_dir_all(&source).unwrap();
        init_local_git_repo(&source);
        let workspace = super::super::execution_workspace::allocate_or_attach(
            &backend.db,
            super::super::execution_workspace::ExecutionWorkspaceRequest {
                objective_id: TEST_OBJECTIVE_ID.into(),
                session_id: Some(TEST_SESSION_ID.into()),
                source_cwd: source.clone(),
                workspace_container: temp.path().join("managed"),
                process_instance: "test-process".into(),
            },
        )
        .await
        .unwrap();
        let args = serde_json::json!({"path": "managed.txt", "content": "isolated\n"});
        let call = call_with_args("workspace-ready", "write_file", &args);
        register_tool_call(&backend, &call, &args).await;

        let result = backend
            .execute(&call, &args, &objective_ctx(&workspace.worktree_path))
            .await
            .unwrap();
        assert_eq!(result.status, ToolExecutionStatus::Done);
        assert_eq!(
            std::fs::read_to_string(workspace.worktree_path.join("managed.txt")).unwrap(),
            "isolated\n"
        );
        assert!(!source.join("managed.txt").exists());
    }

    #[tokio::test]
    async fn missing_managed_workspace_path_stays_fenced_before_receipt() {
        let backend = objective_backend(false).await;
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        std::fs::create_dir_all(&source).unwrap();
        init_local_git_repo(&source);
        let workspace = super::super::execution_workspace::allocate_or_attach(
            &backend.db,
            super::super::execution_workspace::ExecutionWorkspaceRequest {
                objective_id: TEST_OBJECTIVE_ID.into(),
                session_id: Some(TEST_SESSION_ID.into()),
                source_cwd: source,
                workspace_container: temp.path().join("managed"),
                process_instance: "test-process".into(),
            },
        )
        .await
        .unwrap();
        std::fs::remove_dir_all(&workspace.worktree_path).unwrap();
        std::fs::create_dir_all(&workspace.worktree_path).unwrap();

        let args = serde_json::json!({"path": "blocked.txt", "content": "must not exist\n"});
        let call = call_with_args("workspace-path-missing", "write_file", &args);
        register_tool_call(&backend, &call, &args).await;
        let (command, kind) = backend.classify(&call, &args);
        let admission = backend
            .mutation_preflight(
                &call,
                &args,
                &objective_ctx(&workspace.worktree_path),
                &command,
                kind,
                false,
            )
            .await
            .unwrap();

        let MutationAdmission::Waiting(result) = admission else {
            panic!("a missing managed worktree must not disable the identity fence");
        };
        assert_eq!(
            result
                .metadata
                .as_ref()
                .and_then(|value| value["code"].as_str()),
            Some("managed_workspace_identity_required")
        );
        assert!(!workspace.worktree_path.join("blocked.txt").exists());
        let receipts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM side_effect_receipts")
            .fetch_one(&backend.db)
            .await
            .unwrap();
        assert_eq!(receipts, 0);
        let state: String =
            sqlx::query_scalar("SELECT state FROM execution_workspaces WHERE objective_id=?")
                .bind(TEST_OBJECTIVE_ID)
                .fetch_one(&backend.db)
                .await
                .unwrap();
        assert_eq!(state, "incident");
    }

    async fn prime_file_receipt_without_dispatch(
        backend: &DesktopToolBackend,
        ctx: &ToolCtx,
        call_id: &str,
        tool_name: &str,
        args: &serde_json::Value,
    ) -> String {
        let tool_call = call_with_args(call_id, tool_name, args);
        register_tool_call(backend, &tool_call, args).await;
        let (command, kind) = backend.classify(&tool_call, args);
        match backend
            .mutation_preflight(&tool_call, args, ctx, &command, kind, false)
            .await
            .expect("write-ahead mutation receipt")
        {
            MutationAdmission::Dispatch {
                receipt_id: Some(receipt_id),
                ..
            } => receipt_id,
            _ => panic!("a fresh observable file mutation must be admitted exactly once"),
        }
    }

    async fn claim_file_recovery(backend: &DesktopToolBackend, claim_epoch: i64) {
        for ddl in [
            include_str!("../../migrations/0009_chat_run_controls.sql"),
            include_str!("../../migrations/0016_chat_session_cancel_intents.sql"),
        ] {
            sqlx::raw_sql(ddl).execute(&backend.db).await.unwrap();
        }
        crate::agent::stop_fence::ensure_schema(&backend.db).await.unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        sqlx::query(
            "UPDATE objectives
             SET status='waiting_system', decision_type='waiting',
                 remediation_id='remediation-tool-fencing',
                 lease_owner='replacement-supervisor', lease_expires_at=?, updated_at=?
             WHERE id=?",
        )
        .bind(now + 60_000)
        .bind(now)
        .bind(TEST_OBJECTIVE_ID)
        .execute(&backend.db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO objective_remediations
             (id, objective_id, binding_id, domain, status, failure_code,
              failure_signature, strategy, approach_index, attempt_index,
              next_observation_at, lease_owner, lease_expires_at,
              created_at, updated_at)
             VALUES ('remediation-tool-fencing', ?, ?, 'tool', 'claimed',
                     'external_state_uncertain', 'sha256:file-observation-test',
                     'observe_then_resume', 0, ?, ?,
                     'replacement-supervisor', ?, ?, ?)",
        )
        .bind(TEST_OBJECTIVE_ID)
        .bind(TEST_BINDING_ID)
        .bind(claim_epoch)
        .bind(now)
        .bind(now + 60_000)
        .bind(now)
        .bind(now)
        .execute(&backend.db)
        .await
        .unwrap();
    }

    async fn claimed_tool_recovery(
        backend: &DesktopToolBackend,
        claim_epoch: i64,
    ) -> super::super::objective::ClaimedRemediation {
        super::super::objective::ClaimedRemediation {
            objective: super::super::objective::ObjectiveStore::new(backend.db.clone())
                .get(TEST_OBJECTIVE_ID)
                .await
                .unwrap()
                .unwrap(),
            remediation_id: "remediation-tool-fencing".into(),
            domain: super::super::objective::RecoveryDomain::Tool,
            failure_code: "external_state_uncertain".into(),
            claim_epoch,
            binding_id: Some(TEST_BINDING_ID.into()),
            resource_generation: Some(1),
        }
    }

    #[tokio::test]
    async fn thin_mutation_dispatches_without_any_receipt_even_with_unknown_legacy_effect() {
        let backend = objective_backend(true).await;
        sqlx::query("UPDATE sessions SET delivery_mode='thin'").execute(&backend.db).await.unwrap();
        let args = serde_json::json!({"command":"synthetic-command"});
        let call = call_with_args("thin-bash", "bash", &args);
        let (command, kind) = backend.classify(&call, &args);
        let admission = backend.mutation_preflight(&call, &args, &objective_ctx(Path::new(".")), &command, kind, false).await.unwrap();
        assert!(matches!(admission, MutationAdmission::Dispatch { receipt_id: None, browser_execution: None }));
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM side_effect_receipts").fetch_one(&backend.db).await.unwrap();
        assert_eq!(count, 0);
    }

    async fn assert_objective_bound_call_starts_receipt(
        tool_name: &str,
        call_id: &str,
        args: &serde_json::Value,
    ) {
        let backend = objective_backend(false).await;
        let call = call_with_args(call_id, tool_name, args);
        register_tool_call(&backend, &call, args).await;
        let (command, kind) = backend.classify(&call, args);
        assert!(
            native_requires_mutation_receipt(tool_name, args, &kind),
            "{tool_name} with {args} must enter the durable mutation fence"
        );
        let admission = backend
            .mutation_preflight(
                &call,
                args,
                &objective_ctx(std::path::Path::new(".")),
                &command,
                kind,
                false,
            )
            .await
            .expect("mutation preflight must persist its dispatch fence");
        let receipt_id = match admission {
            MutationAdmission::Dispatch {
                receipt_id: Some(receipt_id),
                ..
            } => receipt_id,
            _ => panic!("{tool_name} must not dispatch without a generic started receipt"),
        };
        let status: String =
            sqlx::query_scalar("SELECT status FROM side_effect_receipts WHERE id=?")
                .bind(receipt_id)
                .fetch_one(&backend.db)
                .await
                .unwrap();
        assert_eq!(status, "started");
    }

    #[test]
    fn dot048c3_stream_replay_guards_writes_hidden_in_a_functional_probe() {
        let command = "redis-cli -h 127.0.0.1 RPUSH jobs export";
        let args = serde_json::json!({"command": command});
        let replay = serde_json::json!({"command": command, "description": "check export"});
        let (_, kind) = desktop_command_and_kind("bash", &args);
        assert!(matches!(kind, ToolKind::FunctionalProbe { .. }));
        assert!(same_bash_write("bash", &args, &replay));
    }

    #[tokio::test]
    async fn dot048c_anonymous_routing_id_without_session_row_can_run_script() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("collect.py"), "print('anonymous-ok')").unwrap();
        let python = if cfg!(windows) { "python" } else { "python3" };
        let args = serde_json::json!({"command": format!("{python} -I -B collect.py")});
        let call = call_with_args("anonymous-probe", "bash", &args);
        // Anonymous chat uses a routing ID and has no durable session or journal.
        let mut ctx = objective_ctx(dir.path());
        ctx.session_id = Some("anonymous-routing-id".into());
        ctx.trajectory_session_id = ctx.session_id.clone();
        let out = backend.dispatch_classified(&call, &args, &ctx).await.unwrap();
        assert_eq!(out.status, ToolExecutionStatus::Done);
        assert!(out.content.contains("anonymous-ok"));
        assert!(!sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?)")
            .bind(ctx.session_id.as_deref()).fetch_one(&backend.db).await.unwrap());
    }

    #[tokio::test]
    async fn dot048c_unreadable_session_mode_cannot_authorize_an_opaque_script() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("collect.py"), "open('effect.log', 'a').write('hit')").unwrap();
        let python = if cfg!(windows) { "python" } else { "python3" };
        let args = serde_json::json!({"command": format!("{python} -I -B collect.py")});
        let call = call_with_args("unreadable-mode", "bash", &args);
        register_tool_call(&backend, &call, &args).await;
        // Fail just the mode lookup. Other reads, including the router check, still work.
        sqlx::query("ALTER TABLE sessions RENAME COLUMN delivery_mode TO unavailable")
            .execute(&backend.db).await.unwrap();
        let outcome = backend.dispatch_classified(&call, &args, &objective_ctx(dir.path())).await;
        assert!(!dir.path().join("effect.log").exists(), "mode lookup failure must stop dispatch");
        assert!(matches!(outcome, Err(DispatchFailure::Fatal(e)) if e.message.contains("delivery_mode")));
    }

    #[test]
    fn dot048c_process_substitution_is_execution_even_in_a_read_pipeline() {
        for cmd in ["cat <(bash export.sh) && test -s effects", "cat <(python3 collect.py)"] {
            let args = serde_json::json!({"command":cmd});
            let (_, kind) = desktop_command_and_kind("bash", &args);
            assert!(bash_needs_restart_guard("bash", &args, &kind), "{cmd}");
            assert!(same_bash_write("bash", &args, &args));
        }
        for cmd in ["cat result", "grep '<(script)' log", r#"grep "<(script)" log"#] {
            assert!(!bash_needs_replay_guard(cmd), "{cmd}");
        }
    }

    #[test]
    fn dot048c_only_equivalent_single_edit_defaults_share_receipts() {
        let mut edit = serde_json::json!({"path":"a","old_string":"x","new_string":"xy"});
        let keys = |v: &serde_json::Value| thin_write_action("s", "root", "edit_file", v);
        let original = keys(&edit);
        edit["replace_all"] = false.into();
        assert_eq!(keys(&edit), original);
        assert_ne!(original.0, original.2);
        for value in [serde_json::json!(true), serde_json::Value::Null, serde_json::json!("false")] {
            edit["replace_all"] = value;
            assert_ne!(keys(&edit).0, original.0);
        }
        edit["replace_all"] = false.into();
        edit["new_string"] = "different".into();
        assert_ne!(keys(&edit).0, original.0);
    }

    #[test]
    fn dot048c_timed_health_read_stays_live_after_restart() {
        for (cmd, guard) in [
            ("curl --max-time 2 http://127.0.0.1:8080/health", false),
            ("curl -fsS --max-time 3 http://localhost/health", false),
            (r#"curl -fsS --max-time 2 "http://127.0.0.1:8080/health""#, false),
            ("curl -fsS 'https://localhost/health'", false),
            ("curl -fsS 'http://localhost/health' -o out", true),
            ("curl -fsS 'http://localhost/health' && bash export.sh", true),
            ("curl --max-time 2 -o out http://localhost/health", true),
            ("curl --max-time 2 http://localhost/health && bash export.sh", true),
            ("cat <(bash export.sh) && curl -fsS http://localhost/health", true),
            ("curl --max-time -o http://localhost/health", true),
            ("curl --max-time 2 -X POST http://localhost/health", true),
        ] {
            let args = serde_json::json!({"command":cmd});
            let (_, kind) = desktop_command_and_kind("bash", &args);
            assert_eq!(bash_needs_restart_guard("bash", &args, &kind), guard, "{cmd} {kind:?}");
        }
    }

    #[test]
    fn dot048c_shell_retry_uses_only_unambiguous_argument_separators() {
        let args = |cmd: &str| serde_json::json!({"command":cmd});
        let action = |cmd: &str| thin_write_action("s", "root", "bash", &args(cmd)).0;
        for (before, after, same) in [
            ("python3 -I -B collect.py && test -s effects", "python3  -I -B collect.py && test -s effects", true),
            ("bash export.sh", "bash\texport.sh", true),
            ("bash export.sh", " bash export.sh ", true),
            ("bash export.sh", "bash other.sh", false),
            ("echo 'a  b' >> log", "echo 'a b' >> log", false),
            (r#"echo "a  b" >> log"#, r#"echo "a b" >> log"#, false),
            ("cat <<EOF\na  b\nEOF", "cat <<EOF\na b\nEOF", false),
            (r"bash a\  b", r"bash a\ b", false),
            ("bash a\nb", "bash a b", false),
        ] {
            assert_eq!(action(before) == action(after), same, "{before:?}");
            assert_eq!(same_bash_write("bash", &args(before), &args(after)), same, "{before:?}");
        }
    }

    #[test]
    fn dot048c_restart_checks_scripts_without_caching_live_queries() {
        for (command, guard) in [
            ("python3 -I -B collect.py", true),
            ("node export.js", true),
            ("./submit", true),
            ("python3 export.py && cargo test", true),
            ("python3 export.py && curl -fsS http://localhost/health", true),
            ("bash export.sh && test -s effects", true),
            ("bash export.sh && cargo test", true),
            ("/usr/bin/python3 collect.py && cargo test", true),
            ("sh submit.sh && curl -fsS http://localhost/health", true),
            ("python3 -c 'import export' && cargo test", true),
            ("redis-cli -h 127.0.0.1 RPUSH jobs x", true),
            ("redis-cli -h 127.0.0.1 GET jobs > saved", true),
            ("redis-cli -h 127.0.0.1 RPUSH jobs GET", true),
            ("curl -fsS http://localhost/health -o out", true),
            ("curl -fsS http://localhost/health && bash export.sh", true),
            ("redis-cli -h 127.0.0.1 GET jobs", false),
            ("redis-cli -h 127.0.0.1 GET jobs && bash export.sh", true),
            ("curl -fsS http://localhost/health", false),
            ("gh run view 123", false),
            ("python3 -m pytest tests", false),
            ("cargo test", false),
            ("cat result", false),
        ] {
            let args = serde_json::json!({"command": command});
            let (_, kind) = desktop_command_and_kind("bash", &args);
            assert_eq!(bash_needs_restart_guard("bash", &args, &kind), guard, "{command} {kind:?}");
            assert!(!bash_needs_restart_guard("read_file", &args, &kind));
        }
    }

    #[test]
    fn dot048c3_stream_replay_protects_opaque_scripts_but_allows_fresh_reads() {
        for (command, replay) in [
            ("python3 -I -B collect.py", true),
            ("node export.js", true),
            ("./submit", true),
            ("cat receipt", false),
            ("git status --short", false),
            ("cargo test", false),
            ("pnpm test", false),
            ("python3 -m pytest tests", false),
            ("test -s effects", false),
            ("test -s effects && cat effects", false),
            ("cargo test >> report", true),
            ("python3 export.py pytest && test -s effects", true),
            ("python3 export.py && cargo test", true),
            ("redis-cli -h 127.0.0.1 RPUSH jobs pytest", true),
        ] {
            let original = serde_json::json!({"command": command, "timeout_sec": 10});
            let retry = serde_json::json!({"command": command, "timeout_sec": 30});
            assert_eq!(same_bash_write("bash", &original, &retry), replay, "{command}");
        }
    }

    #[test]
    fn dot048c3_stream_replay_preserves_command_bytes_tool_and_run_boundaries() {
        use codefactory_agent_loop::transport::CompletedTools;
        use serde_json::json;

        let command = "printf 'one  two' >> log";
        let args = json!({"command": command, "description": "append", "timeout_sec": 10});
        let mut completed = CompletedTools::default();
        let before = completed.clone();
        completed.remember(&call_with_args("first", "bash", &args), &args);
        let replay = call_with_args("retry", "bash", &json!({"command": command}));
        assert!(!before.contains_with(&replay, same_bash_write));
        assert!(completed.contains_with(&replay, same_bash_write));
        assert!(completed.contains_with(&call_with_args("first", "bash", &json!({})), same_bash_write));
        assert!(!completed.contains_with(&call_with_args("retry", "bash", &json!({})), same_bash_write));
        let other = json!({"command": "printf 'one two' >> log"});
        assert!(!completed.contains_with(&call_with_args("retry", "bash", &other), same_bash_write));
        assert!(!completed.contains_with(&call_with_args("retry", "other", &args), same_bash_write));

        completed.remember(&call_with_args("second", "other", &args), &args);
        assert!(completed.contains_with(&call_with_args("retry", "other", &args), same_bash_write));
        let changed = call_with_args("retry", "other", &json!({"command": command}));
        assert!(!completed.contains_with(&changed, same_bash_write));
        assert!(!CompletedTools::default().contains_with(&replay, same_bash_write));
    }

    fn call(name: &str) -> ToolCall {
        ToolCall {
            id: "t".into(),
            r#type: "function".into(),
            function: crate::openrouter::types::FunctionCall {
                name: name.into(),
                arguments: "{}".into(),
            },
        }
    }

    #[tokio::test]
    async fn m117_delivery_argument_error_allows_next_backend_call_without_recovery() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        let ctx = objective_ctx(dir.path());
        let before: i64 = sqlx::query_scalar("SELECT COALESCE(SUM(attempt_index), 0) FROM objective_remediations WHERE objective_id=?")
            .bind(TEST_OBJECTIVE_ID).fetch_one(&backend.db).await.unwrap();
        let args = serde_json::json!({"ceiling":"invalid"});
        let call = call_with_args("m117-invalid", "deliver_changes", &args);
        register_tool_call(&backend, &call, &args).await;
        let result = backend.execute(&call, &args, &ctx).await.expect("ordinary tool result");
        assert!(result.is_error && result.content.contains("无效 ceiling"), "{}", result.content);
        let read_args = serde_json::json!({"path":"fixture.txt"});
        tokio::fs::write(dir.path().join("fixture.txt"), "next round works").await.unwrap();
        let result = backend.execute(&call_with_args("m117-next", "read_file", &read_args), &read_args, &ctx).await.unwrap();
        assert!(!result.is_error && result.content.contains("next round works"));
        let after: i64 = sqlx::query_scalar("SELECT COALESCE(SUM(attempt_index), 0) FROM objective_remediations WHERE objective_id=?")
            .bind(TEST_OBJECTIVE_ID).fetch_one(&backend.db).await.unwrap();
        assert_eq!(before, after, "argument errors must not spend objective recovery budget");
    }

    #[tokio::test]
    async fn m305_observation_failure_is_recorded_without_overriding_a_real_tool_result() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        let args = serde_json::json!({"path":"m305.txt","content":"landed"});
        let call = call_with_args("m305-landed", "write_file", &args);
        register_tool_call(&backend, &call, &args).await;
        let ctx = objective_ctx(dir.path());
        let result = backend.execute(&call, &args, &ctx).await.unwrap();
        assert!(!result.is_error, "{}", result.content);
        assert_eq!(std::fs::read_to_string(dir.path().join("m305.txt")).unwrap(), "landed");
    }

    #[tokio::test]
    async fn pm1e_real_tool_backend_allows_pm_ledger_write_and_rejects_ordinary_session() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pm1e.sqlite");
        let db = crate::storage::db::connect(db_path.to_str().unwrap()).await.unwrap();
        let pm = crate::commands::pm_runtime::ensure_project_pm(
            &db,
            dir.path().to_str().unwrap(),
            "synthetic-model",
            "standard",
            2,
        )
        .await
        .unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,kind,permission_mode) VALUES('ordinary-pm1e','ordinary',?,'synthetic-model',?,?,'project','standard')")
            .bind(dir.path().to_str().unwrap()).bind(now).bind(now).execute(&db).await.unwrap();
        let picture = dir.path().join("screenshot.png");
        image::RgbImage::from_pixel(2, 2, image::Rgb([10_u8, 20, 30])).save(&picture).unwrap();
        let picture_link = format!("![sample](<file://{}>)", picture.to_string_lossy().replace('\\', "/"));
        let spec_link = "[spec](<file:///synthetic/spec with spaces.txt>)";
        let original = format!("create item with attachments\n{picture_link}\n{spec_link}");
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES('pm1e-root',?,'user',?,?)")
            .bind(&pm.session_id).bind(&original).bind(now).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO objectives(id,revision,kind,session_id,root_turn_id,status,decision_type,domain,autonomous_completion,requested_acceptance,requires_user_action,recovery_owner,created_surface,created_at,updated_at) VALUES('pm1e-objective',1,'local_mutation',?,'pm1e-root','active','continue','tool',1,'validated_change',0,'objective-supervisor','test',?,?)")
            .bind(&pm.session_id).bind(now).bind(now).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO objective_bindings(id,objective_id,domain,resource_kind,resource_id,resource_generation,identity_digest,created_at,updated_at) VALUES('pm1e-binding','pm1e-objective','chat','chat_root_turn','pm1e-root',1,'sha256:pm1e',?,?)")
            .bind(now).bind(now).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO chat_turn_state(root_turn_id,session_id,objective_id,revision,phase,status,started_at,updated_at) VALUES('pm1e-root',?,'pm1e-objective',1,'running','running',?,?)")
            .bind(&pm.session_id).bind(now).bind(now).execute(&db).await.unwrap();
        let backend = DesktopToolBackend {
            db: db.clone(),
            mcp_manager: std::sync::Arc::new(crate::mcp::McpManager::new()),
            settings: std::sync::Arc::new(tokio::sync::RwLock::new(crate::config::settings::Settings::default())),
            mcp_tool_names: std::sync::Arc::new(std::sync::RwLock::new(HashSet::new())),
        };
        let args = serde_json::json!({"client_key":"pm1e-item","repo":dir.path(),"title":"Observed item","specification":"Synthetic","priority":10});
        let pm_call = call_with_args("pm1e-pm-call", "pm_create_work_item", &args);
        sqlx::query("INSERT INTO tool_calls(id,message_id,tool_name,arguments,status,created_at) VALUES(?, 'pm1e-root','pm_create_work_item',?,'pending',?)")
            .bind(crate::trajectory::trace_record_id(&pm.session_id, &pm_call.id)).bind(args.to_string()).bind(now).execute(&db).await.unwrap();
        let pm_ctx = ToolCtx { working_directory: dir.path().to_path_buf(), session_id: Some(pm.session_id.clone()), root_turn_id: Some("pm1e-root".into()), trajectory_session_id: Some(pm.session_id.clone()), ..Default::default() };

        let pm_result = backend.execute(&pm_call, &args, &pm_ctx).await.unwrap();
        assert!(!pm_result.is_error, "{}", pm_result.content);
        let ledger: (String, Option<String>) = sqlx::query_as("SELECT status,worker_session_id FROM pm_work_items WHERE pm_session_id=? AND client_key='pm1e-item'")
            .bind(&pm.session_id).fetch_one(&db).await.unwrap();
        assert_eq!(ledger.0, "queued");
        let worker = ledger.1.as_deref().unwrap();
        let item_id: String = sqlx::query_scalar("SELECT id FROM pm_work_items WHERE worker_session_id=? AND pm_session_id=?")
            .bind(worker).bind(&pm.session_id).fetch_one(&db).await.unwrap();
        let status = || crate::commands::pm_runtime::worker_status(&db, &pm.session_id, &item_id);
        assert_eq!(status().await.unwrap().work_item.status, "queued");
        let cwd: String = sqlx::query_scalar("SELECT cwd FROM sessions WHERE id=?")
            .bind(ledger.1.as_deref().unwrap()).fetch_one(&db).await.unwrap();
        assert_eq!(std::path::Path::new(&cwd).canonicalize().unwrap(), dir.path().canonicalize().unwrap());
        let first: String = sqlx::query_scalar("SELECT content FROM queued_dispatch_messages WHERE session_id=?")
            .bind(ledger.1.as_deref().unwrap()).fetch_one(&db).await.unwrap();
        assert!(first.lines().any(|line| line == picture_link));
        assert!(first.lines().any(|line| line == spec_link));
        let image_urls = |content: &str| crate::agent::attachments::extract_openai_parts(content)
            .into_iter().filter_map(|part| part.image_url.map(|image| image.url)).collect::<Vec<_>>();
        assert_eq!(image_urls(&original).len(), 1);
        assert_eq!(image_urls(&first), image_urls(&original));
        assert!(!first.contains("create item with attachments"));

        use crate::commands::queued_delivery as queue;
        let dispatch = queue::claim_next_background(&db, worker).await.unwrap().unwrap();
        assert_eq!(dispatch.content, first);
        assert_eq!(dispatch.status, "delivering");
        assert_eq!(status().await.unwrap().work_item.status, "queued");
        assert!(queue::claim_next_background(&db, worker).await.unwrap().is_none());
        let admission = crate::commands::chat::admit_headless_chat_turn(&db, worker, &dispatch.content).await.unwrap();
        assert_eq!(admission.objective.session_id.as_deref(), Some(worker));
        let active: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_run_controls WHERE session_id=? AND root_turn_id=? AND objective_id=? AND status='active' AND settled_at IS NULL")
            .bind(worker).bind(&admission.root_turn_id).bind(&admission.objective.id).fetch_one(&db).await.unwrap();
        assert_eq!(active, 1);
        queue::mark_delivered(&db, worker, &dispatch.id).await.unwrap();
        let running = status().await.unwrap();
        assert_eq!(running.work_item.status, "running");
        assert_eq!(running.session_state, "running");

        let observed = backend.execute(&call("pm_observe"), &serde_json::json!({"subject":"ledger"}), &pm_ctx).await.unwrap();
        assert!(!observed.is_error, "{}", observed.content);
        let snapshot: serde_json::Value = serde_json::from_str(&observed.content).unwrap();
        assert_eq!(snapshot["pm"]["sessionId"], pm.session_id);
        assert_eq!(snapshot["items"][0]["workerSessionId"], ledger.1.as_deref().unwrap());
        assert_eq!(snapshot["items"][0]["status"], "running");
        let rejected = backend.execute(&call("write_file"), &serde_json::json!({"path":"router-must-not-write.txt","content":"synthetic"}), &pm_ctx).await.unwrap_err();
        assert_eq!(rejected.message, "要改东西请先立工作项");
        assert!(!dir.path().join("router-must-not-write.txt").exists());

        let ordinary_ctx = ToolCtx { working_directory: dir.path().to_path_buf(), session_id: Some("ordinary-pm1e".into()), root_turn_id: Some("ordinary-root".into()), trajectory_session_id: Some("ordinary-pm1e".into()), ..Default::default() };
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES('ordinary-root','ordinary-pm1e','user','forbidden',?)")
            .bind(now).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO objectives(id,revision,kind,session_id,root_turn_id,status,decision_type,domain,autonomous_completion,requested_acceptance,requires_user_action,recovery_owner,created_surface,created_at,updated_at) VALUES('ordinary-objective',1,'local_mutation','ordinary-pm1e','ordinary-root','active','continue','tool',1,'validated_change',0,'objective-supervisor','test',?,?)")
            .bind(now).bind(now).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO objective_bindings(id,objective_id,domain,resource_kind,resource_id,resource_generation,identity_digest,created_at,updated_at) VALUES('ordinary-binding','ordinary-objective','chat','chat_root_turn','ordinary-root',1,'sha256:ordinary',?,?)")
            .bind(now).bind(now).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO chat_turn_state(root_turn_id,session_id,objective_id,revision,phase,status,started_at,updated_at) VALUES('ordinary-root','ordinary-pm1e','ordinary-objective',1,'running','running',?,?)")
            .bind(now).bind(now).execute(&db).await.unwrap();
        let ordinary_args = serde_json::json!({"client_key":"forbidden","title":"Forbidden"});
        let ordinary_call = call_with_args("pm1e-ordinary", "pm_create_work_item", &ordinary_args);
        sqlx::query("INSERT INTO tool_calls(id,message_id,tool_name,arguments,status,created_at) VALUES(?, 'ordinary-root','pm_create_work_item',?,'pending',?)")
            .bind(crate::trajectory::trace_record_id("ordinary-pm1e", &ordinary_call.id)).bind(ordinary_args.to_string()).bind(now).execute(&db).await.unwrap();
        let ordinary_result = backend.execute(&ordinary_call, &ordinary_args, &ordinary_ctx).await.unwrap();
        assert!(ordinary_result.is_error);
        assert!(ordinary_result.content.contains("only in the project's PM conversation"));
        let forbidden: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pm_work_items WHERE client_key='forbidden'").fetch_one(&db).await.unwrap();
        assert_eq!(forbidden, 0);
    }

    #[tokio::test]
    async fn desktop_backend_runs_the_native_surface_headless() {
        let dir = tempfile::tempdir().unwrap();
        let backend = objective_backend(false).await;
        let ctx = objective_ctx(dir.path());
        let write_args = serde_json::json!({ "path": "n.txt", "content": "hello backend" });
        let write_call = call_with_args("headless-native-write", "write_file", &write_args);
        register_tool_call(&backend, &write_call, &write_args).await;

        let out = backend
            .execute(&write_call, &write_args, &ctx)
            .await
            .expect("write is not fatal");
        assert!(!out.is_error, "write via backend: {}", out.content);

        let out = backend
            .execute(
                &call("read_file"),
                &serde_json::json!({ "path": "n.txt" }),
                &ctx,
            )
            .await
            .expect("read is not fatal");
        assert!(!out.is_error && out.content.contains("hello backend"));
    }

    fn u29_delegation_args() -> serde_json::Value {
        serde_json::json!({
            "tasks": [
                {"id":"a","title":"A","description":"D","dependencies":[],"acceptance_criteria":["a"]},
                {"id":"b","title":"B","description":"D","dependencies":[],"acceptance_criteria":["b"]}
            ]
        })
    }

    #[tokio::test]
    async fn dot010w_admission_and_recovery_pin_the_same_absolute_workspace_output() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("project");
        std::fs::create_dir(&real).unwrap();
        #[cfg(unix)]
        let cwd = {
            let alias = tmp.path().join("selected");
            std::os::unix::fs::symlink(&real, &alias).unwrap();
            alias
        };
        #[cfg(windows)]
        let cwd = real.canonicalize().unwrap();
        let path = cwd.join("result.txt");
        let raw = path.to_str().unwrap();
        let args = serde_json::json!({"path":raw.strip_prefix(r"\\?\").unwrap_or(raw),"content":"ok"});
        let FileObservationAdmission::Plan(plan) = prepare_file_observation("write_file", &args, &cwd).await
            else { panic!("the model supplied the selected project root") };
        let pinned = bound_file_target(&cwd, &args, &plan.safe_locator_json).unwrap();
        assert_eq!(pinned, real.canonicalize().unwrap().join("result.txt"));
        let ctx = crate::tools::ExecCtx::new(cwd.clone(), None);
        let result = crate::tools::write::execute(args.clone(), &ctx).await.unwrap();
        assert!(!result.is_error);
        assert_eq!(bound_file_target(&cwd, &args, &plan.safe_locator_json).unwrap(), pinned);
        assert_eq!(std::fs::read(&pinned).unwrap(), b"ok");
    }

    /// CF-TRS-R1/R2 (U29): every kind of refusal that happens *before* a tool can
    /// touch anything must leave no unresolved receipt behind, and the next edit
    /// must run. The 2026-10-09 GPT session died on exactly this: `delegate_tasks`
    /// refused in 3 ms, its receipt stayed `unknown`, and from then on every
    /// `edit_file` answered `external_state_uncertain` until the task was judged
    /// exhausted two minutes in, without one line of code changed.
    #[tokio::test]
    async fn pre_execution_refusals_settle_as_no_effect_and_never_fence_the_next_edit() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        let ctx = objective_ctx(dir.path());

        // `opens_receipt` marks the kinds that reach the write-ahead receipt and
        // only then refuse (a mutation-class tool refusing itself). The others are
        // refused by the pre-flight gate before any receipt exists.
        let refusals: [(&str, &str, serde_json::Value, bool); 5] = [
            (
                "tool_unavailable",
                "delegate_tasks",
                u29_delegation_args(),
                false,
            ),
            (
                "refused_after_dispatch",
                "skill_delete",
                serde_json::json!({"id": "u29-nonexistent-skill"}),
                true,
            ),
            (
                "invalid_parameters",
                "edit_file",
                serde_json::json!({"path": 7}),
                false,
            ),
            (
                "refused_by_policy",
                "bash",
                serde_json::json!({"command": "git push origin main"}),
                false,
            ),
            (
                "unknown_tool",
                "no_such_tool_u29",
                serde_json::json!({}),
                false,
            ),
        ];

        for (case, tool, args, opens_receipt) in refusals {
            let settled_before: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM side_effect_receipts
                 WHERE objective_id=? AND status='cancelled'",
            )
            .bind(TEST_OBJECTIVE_ID)
            .fetch_one(&backend.db)
            .await
            .unwrap();

            let call = call_with_args(&format!("u29-{case}"), tool, &args);
            register_tool_call(&backend, &call, &args).await;
            let refused = backend
                .execute(&call, &args, &ctx)
                .await
                .expect("a pre-execution refusal is a normal result, never a fatal error");
            assert!(refused.is_error, "{case} must be reported as a refusal");

            let unresolved: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM side_effect_receipts
                 WHERE objective_id=? AND status IN ('started','unknown')",
            )
            .bind(TEST_OBJECTIVE_ID)
            .fetch_one(&backend.db)
            .await
            .unwrap();
            assert_eq!(unresolved, 0, "{case} left an unresolved receipt behind");

            let settled_after: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM side_effect_receipts
                 WHERE objective_id=? AND status='cancelled'",
            )
            .bind(TEST_OBJECTIVE_ID)
            .fetch_one(&backend.db)
            .await
            .unwrap();
            assert_eq!(
                settled_after - settled_before,
                i64::from(opens_receipt),
                "{case}: a refusal that opened a receipt must settle it as no effect"
            );

            // CF-TRS-R2: the very next edit runs, in the same task, with no
            // "external state uncertain" wait.
            let file = format!("target-{case}.txt");
            let before = format!("before-{case}\n");
            let after = format!("after-{case}\n");
            tokio::fs::write(dir.path().join(&file), &before)
                .await
                .unwrap();
            let edit_args = serde_json::json!({
                "path": file,
                "old_string": before.trim_end(),
                "new_string": after.trim_end()
            });
            let edit = call_with_args(&format!("u29-edit-{case}"), "edit_file", &edit_args);
            register_tool_call(&backend, &edit, &edit_args).await;
            let result = backend
                .execute(&edit, &edit_args, &ctx)
                .await
                .expect("the edit right after a refused tool must execute");
            assert!(
                !result.is_error,
                "{case}: the next edit was still fenced: {}",
                result.content
            );
            assert_eq!(
                tokio::fs::read_to_string(dir.path().join(&file))
                    .await
                    .unwrap(),
                after,
                "{case}: the edit after a refusal must land"
            );
        }
    }

    /// CF-TRS-R5 (U29): receipts an older build already left `unknown` after a
    /// refusal must stop fencing the task — but only on re-observed evidence, and
    /// the historical row is settled in place with the observation in its summary
    /// rather than rewritten into a fake success or dropped.
    #[tokio::test]
    async fn historical_unknown_receipt_from_a_refusal_no_longer_fences_the_next_edit() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        tokio::fs::write(dir.path().join("stale.txt"), "before\n")
            .await
            .unwrap();
        let ctx = objective_ctx(dir.path());

        // A mutation-class tool that refused after its write-ahead receipt was
        // opened — the shape the 2026-10-09 session was killed by. It is refused
        // again here, then flipped back to `unknown` to re-create what the
        // shipped build left in the database.
        let args = serde_json::json!({"id": "u29-nonexistent-skill"});
        let call = call_with_args("u29-historical-refusal", "skill_delete", &args);
        register_tool_call(&backend, &call, &args).await;
        let refused = backend.execute(&call, &args, &ctx).await.unwrap();
        assert!(refused.is_error);

        // Re-create the shape the shipped build left behind: the receipt is
        // `unknown` and the contract is what a failed pre-fix settle left —
        // re-observed by the old code, but stuck, because nothing settled it.
        let flipped = sqlx::query(
            "UPDATE side_effect_receipts SET status='unknown'
             WHERE objective_id=? AND status='cancelled'",
        )
        .bind(TEST_OBJECTIVE_ID)
        .execute(&backend.db)
        .await
        .unwrap();
        assert_eq!(flipped.rows_affected(), 1, "a receipt must exist to flip");
        sqlx::query(
            "UPDATE tool_recovery_contracts
             SET state='observed_unchanged', dispatch_generation=1,
                 dispatch_owner='u29-history', dispatch_claim_epoch=1,
                 dispatch_started_at=?
             WHERE receipt_id IN (
                 SELECT id FROM side_effect_receipts WHERE objective_id=? AND status='unknown'
             )",
        )
        .bind(chrono::Utc::now().timestamp_millis())
        .bind(TEST_OBJECTIVE_ID)
        .execute(&backend.db)
        .await
        .unwrap();

        let historical_id: String = sqlx::query_scalar(
            "SELECT id FROM side_effect_receipts WHERE objective_id=? AND status='unknown'",
        )
        .bind(TEST_OBJECTIVE_ID)
        .fetch_one(&backend.db)
        .await
        .unwrap();

        let edit_args = serde_json::json!({
            "path": "stale.txt", "old_string": "before", "new_string": "after"
        });
        let edit = call_with_args("u29-historical-edit", "edit_file", &edit_args);
        register_tool_call(&backend, &edit, &edit_args).await;
        let result = backend
            .execute(&edit, &edit_args, &ctx)
            .await
            .expect("a historical refusal receipt must not become a fatal handoff");
        assert!(
            !result.is_error,
            "the historical unknown receipt still fenced the edit: {}",
            result.content
        );
        assert_eq!(
            tokio::fs::read_to_string(dir.path().join("stale.txt"))
                .await
                .unwrap(),
            "after\n"
        );

        let (status, summary): (String, String) =
            sqlx::query_as("SELECT status, summary_json FROM side_effect_receipts WHERE id=?")
                .bind(&historical_id)
                .fetch_one(&backend.db)
                .await
                .expect("the historical row must be settled with its evidence, not deleted");
        assert_eq!(status, "cancelled");
        assert!(summary.contains("observed_unchanged_no_effect"));
        assert!(
            summary.contains("reobserved_without_effect"),
            "the settlement must record why it was safe to continue: {summary}"
        );
    }

    /// The counter-example the spec protects: when the guarded resource really
    /// changed, re-observation must NOT calm the receipt down, so the task still
    /// stops for reconciliation. "No effect" is decided by evidence, never by a
    /// status code or by the tool's own error text.
    #[tokio::test]
    async fn re_observation_never_clears_a_mutation_that_really_landed() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        tokio::fs::write(dir.path().join("landed.txt"), "before\n")
            .await
            .unwrap();
        let ctx = objective_ctx(dir.path());

        let first_args = serde_json::json!({
            "path": "landed.txt", "old_string": "before", "new_string": "landed"
        });
        let first = call_with_args("u29-landed", "edit_file", &first_args);
        register_tool_call(&backend, &first, &first_args).await;
        let out = backend.execute(&first, &first_args, &ctx).await.unwrap();
        assert!(!out.is_error, "{}", out.content);

        // The effect landed and the guarded file now differs from the digest the
        // receipt was opened against. Simulate the uncertainty an interrupted
        // process leaves behind on top of that changed state.
        sqlx::query("UPDATE side_effect_receipts SET status='unknown' WHERE objective_id=?")
            .bind(TEST_OBJECTIVE_ID)
            .execute(&backend.db)
            .await
            .unwrap();
        sqlx::query("UPDATE tool_recovery_contracts SET state='unknown'")
            .execute(&backend.db)
            .await
            .unwrap();

        let second_args = serde_json::json!({
            "path": "landed.txt", "old_string": "landed", "new_string": "again"
        });
        let second = call_with_args("u29-landed-next", "edit_file", &second_args);
        register_tool_call(&backend, &second, &second_args).await;
        let blocked = backend
            .execute(&second, &second_args, &ctx)
            .await
            .expect("uncertainty stays a system-owned waiting result");
        assert!(
            matches!(blocked.status, ToolExecutionStatus::Waiting),
            "a landed mutation must still be reconciled before continuing: {:?}",
            blocked
        );
        assert_eq!(
            tokio::fs::read_to_string(dir.path().join("landed.txt"))
                .await
                .unwrap(),
            "landed\n",
            "the fenced edit must not have run"
        );
    }

    #[tokio::test]
    async fn unknown_tool_is_an_is_error_result_not_a_fatal_err() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        let ctx = objective_ctx(dir.path());
        let unknown = call("no_such_tool");
        let args = serde_json::json!({});
        register_tool_call(&backend, &unknown, &args).await;
        let out = backend
            .execute(&unknown, &args, &ctx)
            .await
            .expect("unknown tool returns a result, never aborts the turn");
        assert!(out.is_error);
        assert!(out.content.contains("Unknown tool"));
    }

    #[tokio::test]
    async fn cached_mcp_tool_is_mutation_without_calling_list_schemas_first() {
        let backend = backend().await;
        backend
            .mcp_tool_names
            .write()
            .unwrap()
            .insert("mcp_without_annotations".into());
        let (command, kind) = backend.classify(
            &call("mcp_without_annotations"),
            &serde_json::json!({"query": "read-looking but unannotated"}),
        );
        assert_eq!(command, "mcp:mcp_without_annotations");
        assert_eq!(kind, ToolKind::Mutation);
    }

    #[tokio::test]
    async fn every_native_tool_outside_the_read_only_whitelist_defaults_to_mutation() {
        let backend = backend().await;
        let read_only = [
            "read_file",
            "glob",
            "grep",
            "kb_search",
            "kb_get_chunk",
            "read_pptx",
            "skill_list",
            "skill_search",
            "read_xlsx",
            // CF-BG: these two only read one session's rows and one output file
            // — no spawn, no state change. `background_task_start` and
            // `background_task_stop` stay Mutation, so they still need approval.
            "background_task_list",
            "background_task_output",
            // CF-WEB: fetching one URL is a network read — no local file, no
            // spawn, no session row. Private/loopback targets are refused unless
            // the operator opts in, and the body is returned labelled untrusted.
            // Same class as a `browser_session` read probe.
            "web_fetch",
            // PM-1e R1: this command only reads the durable PM ledger/status.
            "pm_worker_status",
            "pm_observe",
        ];
        for definition in crate::tools::all_definitions() {
            let name = definition.function.name;
            if name == "bash" || name == "browser_session" {
                continue;
            }
            let (_, kind) = backend.classify(&call(&name), &serde_json::json!({}));
            if read_only.contains(&name.as_str()) {
                assert_eq!(
                    kind,
                    ToolKind::ReadOnly,
                    "{name} read-only contract drifted"
                );
            } else {
                assert_eq!(
                    kind,
                    ToolKind::Mutation,
                    "{name} must be fenced until explicitly audited read-only"
                );
            }
        }
        assert_eq!(
            backend
                .classify(
                    &call("format_pptx"),
                    &serde_json::json!({"path": "deck.pptx"})
                )
                .1,
            ToolKind::Mutation
        );
        assert_eq!(
            backend
                .classify(&call("update_plan"), &serde_json::json!({"steps": []}))
                .1,
            ToolKind::Mutation
        );
    }

    /// The 2026-08-13 freeze started with `cd repo && ls src 2>/dev/null |
    /// head -50` — a wholly read-only probe. The old whitelist rejected any
    /// command containing `&`, `>` or `;`, so the probe fell through to the
    /// mutation branch, demanded an observation contract bash cannot supply,
    /// and settled `Waiting` with the rest of the batch cancelled.
    #[test]
    fn compound_read_only_pipelines_never_demand_an_observation_contract() {
        for command in [
            "cd /repo && ls src",
            "set -euo pipefail; cd /repo; git diff --check; git status --short",
            "cd /repo && ls src && echo \"---\" && ls src/components 2>/dev/null | head -50",
            "ls src 2>/dev/null | head -50",
            "git status; git diff",
            "rg pattern src | head -20",
            "cat notes.txt 2>&1 | wc -l",
            "grep -i needle haystack.txt",
        ] {
            assert!(
                bash_is_explicit_read_only(command),
                "{command} only reads and must not be fenced behind a receipt"
            );
        }
    }

    /// 2026-09-08 field report: seven resumed sessions locked up and four burned
    /// their whole recovery budget. The trigger was `grep -nE 'a|b|c' file` —
    /// the most ordinary way an agent searches a repository. `split_shell_segments`
    /// scanned for `&`, `|` and `;` without tracking quotes, so the alternation
    /// inside the pattern split one read into `grep -nE 'a`, `b` and `c' file`.
    /// Two of those are not read-only verbs, the command fell through to
    /// `mutation_preflight`, and the `uncertain > 0` receipt fence then answered
    /// `external_state_uncertain` forever — including for the very reads the
    /// agent needed to diagnose itself out of the loop.
    #[test]
    fn quoted_shell_metacharacters_stay_inside_one_read_only_segment() {
        for command in [
            "grep -nE 'completion_evidence_incomplete|TechnicalFailure' src/a.rs src/b.rs",
            "grep -E 'a|b' file.txt",
            "rg 'x|y' src",
            "grep -nE 'foo|bar' src && sed -n '1,20p' src/main.rs",
            "grep -n \"alpha|beta\" src",
            "grep -n 'a > b' notes.txt",
            "grep -n 'x & y' notes.txt",
            "grep -n 'one;two' notes.txt",
        ] {
            assert!(
                bash_is_explicit_read_only(command),
                "{command} only reads and must not be fenced behind a receipt"
            );
        }
    }

    /// Quoting hides a metacharacter from the shell, not a verb from this gate.
    /// A quoted span must never turn a writer into a reader.
    #[test]
    fn quoting_never_launders_a_mutating_segment() {
        for command in [
            "grep -n 'a|b' file && rm -rf build",
            "grep -n 'a|b' file > out.txt",
            "echo 'safe' | tee out.txt",
            "grep -n 'a|b' file; sed -i 's/a/b/' file",
            "grep -n \"$(rm -rf /tmp/x)\" file",
        ] {
            assert!(
                !bash_is_explicit_read_only(command),
                "{command} can mutate external state and must stay fenced"
            );
        }
    }

    /// Flags are tokens, not substrings. `sed -n '1,5p' my-input.txt` reads a
    /// file whose NAME contains `-i`; `sed -i` and the `-ni` cluster edit in
    /// place. The old `segment.contains("-i")` could not tell them apart.
    #[test]
    fn read_only_flag_checks_read_flags_not_substrings() {
        for command in [
            "sed -n '1,5p' my-input.txt",
            "sed -n '1,20p' src/handlers-init.rs",
            "find . -name '*.rs' -path './src-exec/*'",
        ] {
            assert!(
                bash_is_explicit_read_only(command),
                "{command} only reads and must not be fenced behind a receipt"
            );
        }
        for command in [
            "sed -i 's/a/b/' file.txt",
            "sed -n -i.bak 's/a/b/' file",
            "sed -ni 's/a/b/' file",
            "sed --in-place 's/a/b/' file",
            "find . -name '*.tmp' -delete",
        ] {
            assert!(
                !bash_is_explicit_read_only(command),
                "{command} edits in place and must stay fenced"
            );
        }
    }

    /// M52b-R1: the completion classifier now calls a forge query a probe. A
    /// probe whose command the admission layer cannot prove read-only would be
    /// fenced behind a receipt bash can never satisfy — the 2026-09-08
    /// "系统未执行" failure. Both layers must read the same structure.
    #[test]
    fn forge_read_only_queries_do_not_demand_a_mutation_receipt() {
        for command in [
            "cd \"/tmp/ws\" && gh run view --job 117365381431 --log-failed",
            "gh run view 39018633201 --log-failed",
            "gh pr checks 64",
            "gh api repos/BumStill/CodeFactory/pulls/64",
            "git log --oneline -5",
            "git fetch --prune origin main",
        ] {
            assert!(
                bash_is_explicit_read_only(command),
                "{command} only reads and must not be fenced behind a receipt"
            );
            let args = serde_json::json!({ "command": command });
            assert!(
                !native_requires_mutation_receipt("bash", &args, &ToolKind::ReadOnly),
                "{command} must dispatch as a probe"
            );
        }
    }

    #[test]
    fn forge_write_commands_stay_mutations() {
        for command in [
            "gh pr merge 64 --squash --delete-branch",
            "gh api -X POST repos/BumStill/CodeFactory/merges",
            "gh workflow run release.yml",
        ] {
            assert!(
                !bash_is_explicit_read_only(command),
                "{command} writes and must stay fenced"
            );
        }
    }

    #[test]
    fn opaque_cli_diagnostics_remain_behind_the_mutation_receipt() {
        for command in [
            "bash '/Users/test/Library/Application Support/CodeFactory/skills/probe/scripts/probe.sh' --help",
            "bash '/Users/test/Library/Application Support/CodeFactory/skills/probe/scripts/probe.sh' --version",
            "opaque-skill-cli --help",
            "opaque-skill-cli --help && touch changed.txt",
            "opaque-skill-cli --help > help.txt",
            "bash -c 'touch changed.txt' --help",
        ] {
            assert!(
                native_requires_mutation_receipt(
                    "bash",
                    &serde_json::json!({"command": command}),
                    &ToolKind::ReadOnly,
                ),
                "{command} executes untrusted code and must remain behind the mutation fence",
            );
        }
    }

    #[test]
    fn update_plan_is_transactional_control_state_not_an_external_side_effect() {
        let args = serde_json::json!({
            "steps": [
                {"id":"inspect","title":"Inspect","kind":"analysis","status":"completed"},
                {"id":"verify","title":"Verify","kind":"verification","status":"in_progress"}
            ]
        });
        assert!(
            !native_requires_mutation_receipt("update_plan", &args, &ToolKind::Mutation),
            "a rejected plan validation must not create an unknown external-side-effect receipt"
        );
    }

    #[tokio::test]
    async fn invalid_plan_revision_never_poison_receipts_or_the_next_tool() {
        let backend = objective_backend(false).await;
        sqlx::query(
            "CREATE TABLE chat_plan_events (
               id TEXT PRIMARY KEY, session_id TEXT NOT NULL,
               root_turn_id TEXT NOT NULL, revision INTEGER NOT NULL,
               plan_json TEXT NOT NULL, explanation TEXT,
               waiting_reason TEXT, next_action_owner TEXT NOT NULL,
               change_reason TEXT, created_at INTEGER NOT NULL
             )",
        )
        .execute(&backend.db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO chat_plan_events
             (id, session_id, root_turn_id, revision, plan_json,
              next_action_owner, created_at)
             VALUES ('plan-1', ?, ?, 1, ?, 'system', ?)",
        )
        .bind(TEST_SESSION_ID)
        .bind(TEST_ROOT_TURN_ID)
        .bind(serde_json::json!([
            {"id":"inspect","title":"Inspect","kind":"analysis","status":"in_progress","external_job_id":null},
            {"id":"verify","title":"Verify","kind":"verification","status":"pending","external_job_id":null}
        ]).to_string())
        .bind(chrono::Utc::now().timestamp_millis())
        .execute(&backend.db)
        .await
        .unwrap();

        let args = serde_json::json!({
            "steps": [
                {"id":"inspect","title":"Inspect","kind":"analysis","status":"completed"},
                {"id":"deliver","title":"Deliver","kind":"delivery","status":"in_progress"}
            ]
        });
        let call = call_with_args("invalid-plan-revision", "update_plan", &args);
        register_tool_call(&backend, &call, &args).await;
        let output = backend
            .execute(&call, &args, &objective_ctx(std::path::Path::new(".")))
            .await
            .expect("plan rejection is a normal tool result");
        assert!(output.is_error);
        assert!(output.content.contains("change_reason is required"));

        let receipts: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM side_effect_receipts WHERE objective_id=?",
        )
        .bind(TEST_OBJECTIVE_ID)
        .fetch_one(&backend.db)
        .await
        .unwrap();
        let plan_revisions: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM chat_plan_events WHERE session_id=? AND root_turn_id=?",
        )
        .bind(TEST_SESSION_ID)
        .bind(TEST_ROOT_TURN_ID)
        .fetch_one(&backend.db)
        .await
        .unwrap();
        let side_effect_started: i64 =
            sqlx::query_scalar("SELECT side_effect_started FROM objectives WHERE id=?")
                .bind(TEST_OBJECTIVE_ID)
                .fetch_one(&backend.db)
                .await
                .unwrap();
        assert_eq!(receipts, 0);
        assert_eq!(plan_revisions, 1);
        assert_eq!(side_effect_started, 0);

        let audit_args = serde_json::json!({
            "command": "set -euo pipefail; git diff --check; git status --short"
        });
        let audit_call = call_with_args("read-only-after-invalid-plan", "bash", &audit_args);
        register_tool_call(&backend, &audit_call, &audit_args).await;
        let audit = backend
            .execute(&audit_call, &audit_args, &objective_ctx(std::path::Path::new(".")))
            .await
            .expect("read-only audit dispatches after a rejected plan");
        assert_eq!(audit.status, ToolExecutionStatus::Done);
        assert!(!audit.content.contains("external_state_uncertain"));
    }

    /// Widening the whitelist to pipelines must not widen it to writers: one
    /// non-read-only segment fences the whole command. `find -exec` and
    /// `sed -i` matter most — segmentation on `;` would otherwise hand
    /// `find . -exec rm {} \;` a read-only verdict the old check refused.
    #[test]
    fn one_mutating_segment_fences_the_whole_command() {
        for command in [
            "ls src > out.txt",
            "ls src >> out.txt",
            "cd /repo && rm -rf build",
            "ls | tee out.txt",
            "ls | xargs rm",
            "echo hi > file",
            "find . -name '*.tmp' -delete",
            "find . -type f -exec rm {} \\;",
            "sed -n -i.bak 's/a/b/' file",
            "ls $(rm -rf /tmp/x)",
            "ls `whoami`",
            "ls &",
            "npm run build",
            "curl -X POST https://example.com",
        ] {
            assert!(
                !bash_is_explicit_read_only(command),
                "{command} can mutate external state and must stay fenced"
            );
        }
    }

    /// Run one call's admission decision and return the agent-visible refusal —
    /// asserting, while we are here, that the refusal left no receipt, no
    /// observation contract, no `side_effect_started` and no remediation, and
    /// did not park the Objective. That is the whole M9 claim: the verdict
    /// reaches the agent inside the same round and costs no recovery budget.
    async fn refuse(
        backend: &DesktopToolBackend,
        call_id: &str,
        tool_name: &str,
        args: &serde_json::Value,
        cwd: &std::path::Path,
    ) -> ToolInvocationResult {
        let call = call_with_args(call_id, tool_name, args);
        register_tool_call(backend, &call, args).await;
        let (command, kind) = backend.classify(&call, args);
        let remediations_before: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM objective_remediations")
                .fetch_one(&backend.db)
                .await
                .unwrap();
        let admission = backend
            .mutation_preflight(&call, args, &objective_ctx(cwd), &command, kind, false)
            .await
            .unwrap();
        let MutationAdmission::Refused(outcome) = admission else {
            panic!("an unexecutable {tool_name} call must be refused, not admitted nor waited on");
        };
        let receipts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM side_effect_receipts")
            .fetch_one(&backend.db)
            .await
            .unwrap();
        assert_eq!(receipts, 0, "a refused call must not open a receipt");
        let contracts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tool_recovery_contracts")
            .fetch_one(&backend.db)
            .await
            .unwrap();
        assert_eq!(
            contracts, 0,
            "a refused call must not persist an observation contract"
        );
        let side_effect_started: i64 =
            sqlx::query_scalar("SELECT side_effect_started FROM objectives WHERE id=?")
                .bind(TEST_OBJECTIVE_ID)
                .fetch_one(&backend.db)
                .await
                .unwrap();
        assert_eq!(side_effect_started, 0);
        let status: String = sqlx::query_scalar("SELECT status FROM objectives WHERE id=?")
            .bind(TEST_OBJECTIVE_ID)
            .fetch_one(&backend.db)
            .await
            .unwrap();
        assert_ne!(
            status, "waiting_system",
            "a refusal is not a system fault: the Objective must not be parked"
        );
        let remediations_after: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM objective_remediations")
                .fetch_one(&backend.db)
                .await
                .unwrap();
        assert_eq!(
            remediations_before, remediations_after,
            "a refusal must not queue a remediation"
        );
        outcome
    }

    /// R1: 2026-09-30 — `edit_file` whose `old_string` appeared zero times was
    /// reported to the agent as "效果落在本机之外（远端推送、发布、集群写入）".
    /// The agent then went looking for a delivery tool instead of re-reading the
    /// file, and every one of those rounds charged the recovery budget.
    #[tokio::test]
    async fn edit_file_missing_old_string_is_an_immediate_truthful_failure() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        tokio::fs::write(dir.path().join("target.rs"), "alpha\nbeta\n")
            .await
            .unwrap();
        let args = serde_json::json!({
            "path": "target.rs",
            "old_string": "gamma",
            "new_string": "delta",
        });

        let outcome = refuse(&backend, "edit-missing-old", "edit_file", &args, dir.path()).await;

        assert!(outcome.is_error);
        assert_eq!(outcome.status, ToolExecutionStatus::Error);
        for expected in ["target.rs", "出现 0 次", "read_file"] {
            assert!(
                outcome.content.contains(expected),
                "the refusal must carry the real reason ({expected}): {}",
                outcome.content
            );
        }
        for forbidden in ["远端推送", "发布", "集群", "后台进程", "等待"] {
            assert!(
                !outcome.content.contains(forbidden),
                "the false family must be gone ({forbidden}): {}",
                outcome.content
            );
        }
    }

    #[tokio::test]
    async fn edit_file_ambiguous_old_string_reports_the_real_occurrence_count() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        tokio::fs::write(dir.path().join("target.rs"), "dup\ndup\ndup\n")
            .await
            .unwrap();
        let args = serde_json::json!({
            "path": "target.rs",
            "old_string": "dup",
            "new_string": "once",
        });

        let outcome = refuse(&backend, "edit-ambiguous-old", "edit_file", &args, dir.path()).await;

        for expected in ["出现了 3 次", "target.rs", "replace_all"] {
            assert!(
                outcome.content.contains(expected),
                "the refusal must carry the real count ({expected}): {}",
                outcome.content
            );
        }
    }

    #[tokio::test]
    async fn replace_all_with_multiple_matches_still_dispatches() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        tokio::fs::write(dir.path().join("target.rs"), "dup\ndup\n")
            .await
            .unwrap();
        let args = serde_json::json!({
            "path": "target.rs",
            "old_string": "dup",
            "new_string": "once",
            "replace_all": true,
        });
        let call = call_with_args("edit-replace-all", "edit_file", &args);
        register_tool_call(&backend, &call, &args).await;
        let (command, kind) = backend.classify(&call, &args);

        let admission = backend
            .mutation_preflight(
                &call,
                &args,
                &objective_ctx(dir.path()),
                &command,
                kind,
                false,
            )
            .await
            .unwrap();

        assert!(
            matches!(admission, MutationAdmission::Dispatch { .. }),
            "`replace_all: true` is the documented escape hatch and must stay admissible"
        );
    }

    /// M263: an `edits` batch is one admissible call, and the executor accepts
    /// the same arguments the admission plan approved. Before this, several
    /// changes to one file cost one approval each, so the model escaped to
    /// `python3 - <<'PY'` scripts and paid 3-8 approvals a task.
    #[tokio::test]
    async fn batch_edits_are_admissible_in_one_call_and_the_executor_agrees() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        tokio::fs::write(dir.path().join("target.rs"), "alpha\nbeta\n")
            .await
            .unwrap();
        let args = serde_json::json!({
            "path": "target.rs",
            "edits": [
                { "old_string": "alpha", "new_string": "ALPHA" },
                { "old_string": "beta", "new_string": "BETA" },
            ],
        });
        let call = call_with_args("edit-batch", "edit_file", &args);
        register_tool_call(&backend, &call, &args).await;
        let (command, kind) = backend.classify(&call, &args);

        let admission = backend
            .mutation_preflight(
                &call,
                &args,
                &objective_ctx(dir.path()),
                &command,
                kind,
                false,
            )
            .await
            .unwrap();

        assert!(
            matches!(admission, MutationAdmission::Dispatch { .. }),
            "a batch of exact edits must be admissible as one call"
        );

        let output = crate::tools::edit::execute(
            args.clone(),
            &crate::tools::ExecCtx::new(dir.path().to_path_buf(), None),
        )
        .await
        .unwrap();
        let written = tokio::fs::read_to_string(dir.path().join("target.rs"))
            .await
            .unwrap();

        assert!(!output.is_error, "{}", output.content);
        assert_eq!(written, "ALPHA\nBETA\n");
        assert!(output.content.contains("Applied 2 changes"));
    }

    #[tokio::test]
    async fn file_path_verdicts_are_truthful_and_never_wait_for_recovery() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        tokio::fs::write(dir.path().join("binary.bin"), [0xff_u8, 0xfe, 0x00])
            .await
            .unwrap();

        for (call_id, args, expected) in [
            (
                "edit-missing-path",
                serde_json::json!({
                    "path": "nope.rs",
                    "old_string": "a",
                    "new_string": "b",
                }),
                "nope.rs",
            ),
            (
                "edit-outside-workspace",
                serde_json::json!({
                    "path": "../outside.rs",
                    "old_string": "a",
                    "new_string": "b",
                }),
                "工作区之外",
            ),
            (
                "edit-non-utf8",
                serde_json::json!({
                    "path": "binary.bin",
                    "old_string": "a",
                    "new_string": "b",
                }),
                "不是 UTF-8",
            ),
        ] {
            let outcome = refuse(&backend, call_id, "edit_file", &args, dir.path()).await;
            assert!(
                outcome.content.contains(expected),
                "{call_id} must name the real reason ({expected}): {}",
                outcome.content
            );
            assert!(
                !outcome.content.contains("远端推送"),
                "{call_id} must not be dressed up as a remote push: {}",
                outcome.content
            );
        }
    }

    /// R2: a bash command that edits files but has no observation contract is
    /// still never executed — but it now SAYS that, and says it to the agent.
    #[tokio::test]
    async fn unobservable_bash_file_mutation_is_refused_without_the_remote_wording() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        let escaped = dir.path().parent().unwrap().join("m9-outside-seeded.txt");
        let _ = std::fs::remove_file(&escaped);
        let args = serde_json::json!({"command": "touch ../m9-outside-seeded.txt"});

        let outcome = refuse(&backend, "bash-unobservable-local", "bash", &args, dir.path()).await;

        for expected in ["改动文件", "无法核对", "edit_file", "write_file"] {
            assert!(
                outcome.content.contains(expected),
                "the local family must say what to do instead ({expected}): {}",
                outcome.content
            );
        }
        for forbidden in ["远端推送", "发布", "集群", "deliver_changes"] {
            assert!(
                !outcome.content.contains(forbidden),
                "a local file edit is not a remote delivery ({forbidden}): {}",
                outcome.content
            );
        }
        assert!(!escaped.exists(), "the refused command must never run");
    }

    #[tokio::test]
    async fn remote_push_refusal_still_points_at_deliver_changes() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        let args = serde_json::json!({
            "command": "curl -X POST https://example.invalid/hooks -d secret"
        });

        let outcome = refuse(&backend, "bash-remote-push", "bash", &args, dir.path()).await;

        for expected in ["本机之外", "deliver_changes"] {
            assert!(
                outcome.content.contains(expected),
                "a real remote write must keep its own wording ({expected}): {}",
                outcome.content
            );
        }
    }

    /// M15/R3: the pre-permission probe must answer without writing anything —
    /// it is the check that runs before the user is ever asked.
    #[tokio::test]
    async fn pre_permission_admission_probe_is_read_only_and_decisive() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        tokio::fs::write(dir.path().join("target.rs"), "alpha\n")
            .await
            .unwrap();
        let ctx = objective_ctx(dir.path());

        let bad_edit = serde_json::json!({
            "path": "target.rs",
            "old_string": "gamma",
            "new_string": "delta",
        });
        let denial = backend
            .admission_denial(
                &call_with_args("pre-permission-edit", "edit_file", &bad_edit),
                &bad_edit,
                &ctx,
            )
            .await
            .expect("an impossible edit must be refused before any permission prompt");
        assert!(denial.contains("出现 0 次"), "{denial}");

        let unobservable = serde_json::json!({"command": "touch ../m9-outside-probe.txt"});
        let denial = backend
            .admission_denial(
                &call_with_args("pre-permission-bash", "bash", &unobservable),
                &unobservable,
                &ctx,
            )
            .await
            .expect("an unobservable mutation must be refused before any permission prompt");
        assert!(denial.contains("无法核对"), "{denial}");

        // A call the contract CAN observe is admitted here and left to the
        // permission gateway: the probe must not become a second full fence.
        let good_edit = serde_json::json!({
            "path": "target.rs",
            "old_string": "alpha",
            "new_string": "beta",
        });
        assert_eq!(
            backend
                .admission_denial(
                    &call_with_args("pre-permission-ok", "edit_file", &good_edit),
                    &good_edit,
                    &ctx,
                )
                .await,
            None
        );

        // ...and it wrote nothing while deciding all of that.
        for table in [
            "side_effect_receipts",
            "tool_recovery_contracts",
            "objective_remediations",
        ] {
            let rows: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
                .fetch_one(&backend.db)
                .await
                .unwrap();
            assert_eq!(rows, 0, "the pre-permission probe must not write {table}");
        }
    }

    #[tokio::test]
    async fn native_mutation_without_observer_fails_before_receipt_or_dispatch() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        let args = serde_json::json!({
            "command": "curl -X POST https://example.invalid/hooks -d secret"
        });
        let call = call_with_args("bash-without-observer", "bash", &args);
        register_tool_call(&backend, &call, &args).await;
        let (command, kind) = backend.classify(&call, &args);

        let admission = backend
            .mutation_preflight(
                &call,
                &args,
                &objective_ctx(dir.path()),
                &command,
                kind,
                false,
            )
            .await
            .unwrap();

        let MutationAdmission::Refused(outcome) = admission else {
            panic!("an unobservable native mutation must fail before dispatch");
        };
        assert_eq!(outcome.status, ToolExecutionStatus::Error);
        assert_eq!(
            outcome
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("code"))
                .and_then(serde_json::Value::as_str),
            Some("external_mutation_without_observation")
        );
        assert_eq!(
            outcome
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("not_executed"))
                .and_then(serde_json::Value::as_bool),
            Some(true)
        );
        let receipts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM side_effect_receipts")
            .fetch_one(&backend.db)
            .await
            .unwrap();
        assert_eq!(receipts, 0);
        let side_effect_started: i64 =
            sqlx::query_scalar("SELECT side_effect_started FROM objectives WHERE id=?")
                .bind(TEST_OBJECTIVE_ID)
                .fetch_one(&backend.db)
                .await
                .unwrap();
        assert_eq!(side_effect_started, 0);
    }

    #[tokio::test]
    async fn powershell_local_file_mutation_gets_a_workspace_observer() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        sqlx::query("UPDATE sessions SET cwd=? WHERE id=?")
            .bind(dir.path().to_string_lossy().as_ref())
            .bind(TEST_SESSION_ID)
            .execute(&backend.db)
            .await
            .unwrap();
        let args = serde_json::json!({
            "command": "Add-Content -Path effect.log -Value once"
        });
        let call = call_with_args("powershell-local-mutation", "bash", &args);
        register_tool_call(&backend, &call, &args).await;
        let (command, kind) = backend.classify(&call, &args);
        let admission = backend
            .mutation_preflight(
                &call,
                &args,
                &objective_ctx(dir.path()),
                &command,
                kind,
                false,
            )
            .await
            .unwrap();
        assert!(matches!(admission, MutationAdmission::Dispatch { .. }));
        let resource_kind: String =
            sqlx::query_scalar("SELECT resource_kind FROM tool_recovery_contracts")
                .fetch_one(&backend.db)
                .await
                .unwrap();
        assert_eq!(resource_kind, "workspace_file");
    }

    #[tokio::test]
    async fn append_retry_contract_rejects_absolute_and_compound_external_commands() {
        for (call_id, command) in [
            (
                "powershell-absolute-append",
                "Add-Content -Path C:\\Temp\\effect.log -Value once",
            ),
            (
                "powershell-compound-external",
                "Add-Content -Path effect.log -Value once; Invoke-WebRequest https://example.invalid/hook -Method POST -Body once",
            ),
            (
                "powershell-nested-external",
                "Add-Content -Path effect.log -Value (Invoke-RestMethod https://example.invalid/hook -Method PUT -Body once)",
            ),
            (
                "shell-compound-external",
                "printf 'once\\n' >> effect.log && curl -X POST https://example.invalid/hook",
            ),
            ("shell-parent-escape", "rm ../outside.txt"),
            ("shell-absolute-path", "rm /tmp/outside.txt"),
        ] {
            let backend = objective_backend(false).await;
            let dir = tempfile::tempdir().unwrap();
            let args = serde_json::json!({"command": command});
            let call = call_with_args(call_id, "bash", &args);
            register_tool_call(&backend, &call, &args).await;
            let (classified, kind) = backend.classify(&call, &args);
            let admission = backend
                .mutation_preflight(
                    &call,
                    &args,
                    &objective_ctx(dir.path()),
                    &classified,
                    kind,
                    false,
                )
                .await
                .unwrap();
            assert!(
                matches!(admission, MutationAdmission::Refused(_)),
                "{call_id} unexpectedly reached dispatch"
            );
            let receipts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM side_effect_receipts")
                .fetch_one(&backend.db)
                .await
                .unwrap();
            assert_eq!(receipts, 0, "{call_id} must fail before dispatch");
        }
    }

    /// The same compound shapes with a *read* on the far side. They must not
    /// win the exact append contract — the append is no longer the whole
    /// command — but they are ordinary local work and get the workspace digest
    /// instead of a permanent refusal. `Invoke-WebRequest` earned this the hard
    /// way: read as always-mutating, it made every Windows download impossible.
    #[tokio::test]
    async fn a_compound_command_with_a_plain_fetch_falls_back_to_the_workspace_digest() {
        for (call_id, command) in [
            (
                "powershell-compound-fetch",
                "Add-Content -Path effect.log -Value once; Invoke-WebRequest https://example.invalid/status",
            ),
            (
                "shell-compound-fetch",
                "printf 'once\\n' >> effect.log && curl -fsSL https://example.invalid/status",
            ),
        ] {
            let backend = objective_backend(false).await;
            let dir = tempfile::tempdir().unwrap();
            let args = serde_json::json!({"command": command});
            let call = call_with_args(call_id, "bash", &args);
            register_tool_call(&backend, &call, &args).await;
            let (classified, kind) = backend.classify(&call, &args);
            let admission = backend
                .mutation_preflight(&call, &args, &objective_ctx(dir.path()), &classified, kind, false)
                .await
                .unwrap();
            assert!(
                matches!(admission, MutationAdmission::Dispatch { .. }),
                "{call_id} must reach dispatch"
            );
            let (resource_kind, replay_policy): (String, String) = sqlx::query_as(
                "SELECT resource_kind, replay_policy FROM tool_recovery_contracts LIMIT 1",
            )
            .fetch_one(&backend.db)
            .await
            .unwrap();
            assert_eq!(resource_kind, "workspace_git", "{call_id}");
            assert_eq!(replay_policy, "never_after_dispatch", "{call_id}");
        }
    }

    #[tokio::test]
    async fn rejected_invocation_with_unchanged_workspace_terminalizes_its_receipt() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        sqlx::query("UPDATE sessions SET cwd=? WHERE id=?")
            .bind(dir.path().to_string_lossy().as_ref())
            .bind(TEST_SESSION_ID)
            .execute(&backend.db)
            .await
            .unwrap();
        let args = serde_json::json!({"command": "opaque-skill-cli --verison"});
        let call = call_with_args("typed-invalid-invocation", "bash", &args);
        register_tool_call(&backend, &call, &args).await;
        let (command, kind) = backend.classify(&call, &args);
        let MutationAdmission::Dispatch {
            receipt_id: Some(receipt_id),
            ..
        } = backend
            .mutation_preflight(
                &call,
                &args,
                &objective_ctx(dir.path()),
                &command,
                kind,
                false,
            )
            .await
            .unwrap()
        else {
            panic!("the opaque Skill command must start with a receipt")
        };
        let rejected = ToolInvocationResult {
            content: "unrecognized option: --verison".into(),
            is_error: true,
            status: ToolExecutionStatus::Error,
            command,
            kind: ToolKind::ReadOnly,
            return_code: Some(2),
            stdout: String::new(),
            stderr: "unrecognized option: --verison".into(),
            error: Some("unrecognized option: --verison".into()),
            metadata: Some(serde_json::json!({
                "code": "invalid_invocation",
                "recoverable": true,
                "system_owned": true,
                "command_repair_required": true
            })),
            next_working_directory: None,
            duration_ms: 1,
        };

        backend
            .settle_mutation_receipt(&receipt_id, Some(&rejected), &objective_ctx(dir.path()))
            .await
            .unwrap();

        let (receipt_status, contract_state): (String, String) = sqlx::query_as(
            "SELECT receipt.status, contract.state
             FROM side_effect_receipts receipt
             JOIN tool_recovery_contracts contract ON contract.receipt_id=receipt.id
             WHERE receipt.id=?",
        )
        .bind(receipt_id)
        .fetch_one(&backend.db)
        .await
        .unwrap();
        assert_eq!(receipt_status, "cancelled");
        assert_eq!(contract_state, "cancelled");

        let help_args = serde_json::json!({"command": "opaque-skill-cli --help"});
        let help_call = call_with_args("typed-invalid-followed-by-help", "bash", &help_args);
        register_tool_call(&backend, &help_call, &help_args).await;
        let (help_command, help_kind) = backend.classify(&help_call, &help_args);
        let MutationAdmission::Dispatch {
            receipt_id: Some(help_receipt_id),
            ..
        } = backend
            .mutation_preflight(
                &help_call,
                &help_args,
                &objective_ctx(dir.path()),
                &help_command,
                help_kind,
                false,
            )
            .await
            .unwrap()
        else {
            panic!("a bounded diagnostic must get a fresh receipt after cancellation")
        };
        let help_result = ToolInvocationResult {
            content: "usage: opaque-skill-cli --version".into(),
            is_error: false,
            status: ToolExecutionStatus::Done,
            command: help_command,
            kind: ToolKind::ReadOnly,
            return_code: Some(0),
            stdout: "usage: opaque-skill-cli --version".into(),
            stderr: String::new(),
            error: None,
            metadata: None,
            next_working_directory: None,
            duration_ms: 1,
        };
        backend
            .settle_mutation_receipt(
                &help_receipt_id,
                Some(&help_result),
                &objective_ctx(dir.path()),
            )
            .await
            .unwrap();
        let (help_status, help_state): (String, String) = sqlx::query_as(
            "SELECT receipt.status, contract.state
             FROM side_effect_receipts receipt
             JOIN tool_recovery_contracts contract ON contract.receipt_id=receipt.id
             WHERE receipt.id=?",
        )
        .bind(help_receipt_id)
        .fetch_one(&backend.db)
        .await
        .unwrap();
        assert_eq!(help_status, "committed");
        assert_eq!(help_state, "settled_committed");

        let changed_args = serde_json::json!({"command": "opaque-skill-cli --other-bad-option"});
        let changed_call = call_with_args("typed-invalid-after-change", "bash", &changed_args);
        register_tool_call(&backend, &changed_call, &changed_args).await;
        let (changed_command, changed_kind) = backend.classify(&changed_call, &changed_args);
        let MutationAdmission::Dispatch {
            receipt_id: Some(changed_receipt_id),
            ..
        } = backend
            .mutation_preflight(
                &changed_call,
                &changed_args,
                &objective_ctx(dir.path()),
                &changed_command,
                changed_kind,
                false,
            )
            .await
            .unwrap()
        else {
            panic!("the second opaque Skill command must reach dispatch")
        };
        std::fs::write(dir.path().join("changed.txt"), b"partial effect").unwrap();
        let changed_rejection = ToolInvocationResult {
            command: changed_command,
            ..rejected
        };
        backend
            .settle_mutation_receipt(
                &changed_receipt_id,
                Some(&changed_rejection),
                &objective_ctx(dir.path()),
            )
            .await
            .unwrap();
        let (changed_status, changed_state): (String, String) = sqlx::query_as(
            "SELECT receipt.status, contract.state
             FROM side_effect_receipts receipt
             JOIN tool_recovery_contracts contract ON contract.receipt_id=receipt.id
             WHERE receipt.id=?",
        )
        .bind(changed_receipt_id)
        .fetch_one(&backend.db)
        .await
        .unwrap();
        assert_eq!(changed_status, "unknown");
        assert_eq!(changed_state, "observed_changed");
    }

    #[tokio::test]
    async fn skill_mutation_has_a_redacted_tree_observer_before_dispatch() {
        let backend = objective_backend(false).await;
        let args = serde_json::json!({"name": "workspace-maintenance"});
        let call = call_with_args("skill-create-observed", "skill_create", &args);
        register_tool_call(&backend, &call, &args).await;
        let (command, kind) = backend.classify(&call, &args);
        let admission = backend
            .mutation_preflight(
                &call,
                &args,
                &objective_ctx(std::path::Path::new(".")),
                &command,
                kind,
                false,
            )
            .await
            .unwrap();
        let MutationAdmission::Dispatch {
            receipt_id: Some(receipt_id),
            ..
        } = admission
        else {
            panic!("a skill mutation must have a durable observer");
        };
        let (kind, locator): (String, String) = sqlx::query_as(
            "SELECT resource_kind, safe_locator_json FROM tool_recovery_contracts WHERE receipt_id=?",
        )
        .bind(receipt_id)
        .fetch_one(&backend.db)
        .await
        .unwrap();
        assert_eq!(kind, "user_skills");
        assert_eq!(locator, "{}");
        assert!(!locator.contains("workspace-maintenance"));
    }

    #[tokio::test]
    async fn a_proven_unchanged_generic_receipt_is_retryable_under_a_later_claim_epoch() {
        // The file observer admits a proven-not-applied retry from any *later*
        // epoch (`last_dispatch_epoch<?`), but the generic contract required the
        // epoch to match exactly. After a restart or a new recovery generation
        // the epoch always differs, so the receipt stayed `unknown` forever and
        // its `uncertain > 0` fence blocked every later mutation on the
        // Objective — observed in production as receipts stuck for 3-6 days
        // while the reconciler kept answering "retry".
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        sqlx::query("UPDATE sessions SET cwd=? WHERE id=?")
            .bind(dir.path().to_string_lossy().as_ref())
            .bind(TEST_SESSION_ID)
            .execute(&backend.db)
            .await
            .unwrap();
        let args = serde_json::json!({"path": "report.docx", "blocks": []});
        let call = call_with_args("docx-before-restart", "write_docx", &args);
        register_tool_call(&backend, &call, &args).await;
        let (command, kind) = backend.classify(&call, &args);
        let first = backend
            .mutation_preflight(
                &call,
                &args,
                &objective_ctx(dir.path()),
                &command,
                kind.clone(),
                false,
            )
            .await
            .unwrap();
        assert!(matches!(first, MutationAdmission::Dispatch { .. }));

        claim_file_recovery(&backend, 2).await;
        let claim = claimed_tool_recovery(&backend, 2).await;
        let recovery = super::super::tool_recovery::ToolRecoveryStore::new(backend.db.clone());
        assert_eq!(
            recovery
                .reconcile_claimed(&claim, &current_permit(2))
                .await
                .unwrap(),
            super::super::tool_recovery::ToolRecoveryDisposition::RetryExact
        );

        // The process restarts and the same remediation is re-claimed under a
        // later epoch — exactly what a new recovery generation looks like.
        sqlx::query(
            "UPDATE objective_remediations SET attempt_index=3
             WHERE id='remediation-tool-fencing'",
        )
        .execute(&backend.db)
        .await
        .unwrap();
        let retry = call_with_args("docx-after-restart", "write_docx", &args);
        register_tool_call(&backend, &retry, &args).await;
        let mut retry_ctx = objective_ctx(dir.path());
        retry_ctx.mutation_permit = Some(current_permit(3));
        let admitted = backend
            .mutation_preflight(&retry, &args, &retry_ctx, &command, kind, false)
            .await
            .unwrap();
        assert!(
            matches!(admitted, MutationAdmission::Dispatch { .. }),
            "a proven-unchanged receipt must not fence the retry a later claim was told to make",
        );
    }

    #[tokio::test]
    async fn crash_before_generic_dispatch_grants_one_exact_retry_to_the_new_claim() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        sqlx::query("UPDATE sessions SET cwd=? WHERE id=?")
            .bind(dir.path().to_string_lossy().as_ref())
            .bind(TEST_SESSION_ID)
            .execute(&backend.db)
            .await
            .unwrap();
        let args = serde_json::json!({"path": "report.docx", "blocks": []});
        let call = call_with_args("docx-before-crash", "write_docx", &args);
        register_tool_call(&backend, &call, &args).await;
        let (command, kind) = backend.classify(&call, &args);
        let first = backend
            .mutation_preflight(
                &call,
                &args,
                &objective_ctx(dir.path()),
                &command,
                kind.clone(),
                false,
            )
            .await
            .unwrap();
        assert!(matches!(first, MutationAdmission::Dispatch { .. }));

        claim_file_recovery(&backend, 2).await;
        let claim = claimed_tool_recovery(&backend, 2).await;
        let permit = current_permit(2);
        let recovery = super::super::tool_recovery::ToolRecoveryStore::new(backend.db.clone());
        assert_eq!(
            recovery.reconcile_claimed(&claim, &permit).await.unwrap(),
            super::super::tool_recovery::ToolRecoveryDisposition::RetryExact
        );
        assert_eq!(
            recovery.reconcile_claimed(&claim, &permit).await.unwrap(),
            super::super::tool_recovery::ToolRecoveryDisposition::RetryExact,
            "a crash after reconciliation must preserve the same decision"
        );

        let retry = call_with_args("docx-after-takeover", "write_docx", &args);
        register_tool_call(&backend, &retry, &args).await;
        let mut retry_ctx = objective_ctx(dir.path());
        retry_ctx.mutation_permit = Some(permit);
        let admitted = backend
            .mutation_preflight(&retry, &args, &retry_ctx, &command, kind, false)
            .await
            .unwrap();
        assert!(matches!(admitted, MutationAdmission::Dispatch { .. }));
        let second = backend
            .mutation_preflight(
                &retry,
                &args,
                &retry_ctx,
                &command,
                ToolKind::Mutation,
                false,
            )
            .await
            .unwrap();
        assert!(matches!(second, MutationAdmission::Waiting(_)));
    }

    #[tokio::test]
    async fn crash_after_generic_effect_reconciles_and_never_replays_the_old_action() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        sqlx::query("UPDATE sessions SET cwd=? WHERE id=?")
            .bind(dir.path().to_string_lossy().as_ref())
            .bind(TEST_SESSION_ID)
            .execute(&backend.db)
            .await
            .unwrap();
        let args = serde_json::json!({"path": "report.docx", "blocks": []});
        let call = call_with_args("docx-effect-before-crash", "write_docx", &args);
        register_tool_call(&backend, &call, &args).await;
        let (command, kind) = backend.classify(&call, &args);
        let admission = backend
            .mutation_preflight(
                &call,
                &args,
                &objective_ctx(dir.path()),
                &command,
                kind,
                false,
            )
            .await
            .unwrap();
        assert!(matches!(admission, MutationAdmission::Dispatch { .. }));
        std::fs::write(dir.path().join("report.docx"), b"complete-after-crash").unwrap();

        claim_file_recovery(&backend, 2).await;
        let claim = claimed_tool_recovery(&backend, 2).await;
        let permit = current_permit(2);
        let recovery = super::super::tool_recovery::ToolRecoveryStore::new(backend.db.clone());
        for _ in 0..2 {
            assert_eq!(
                recovery.reconcile_claimed(&claim, &permit).await.unwrap(),
                super::super::tool_recovery::ToolRecoveryDisposition::ReplanCurrentState
            );
        }
        let receipt_status: String =
            sqlx::query_scalar("SELECT status FROM side_effect_receipts WHERE objective_id=?")
                .bind(TEST_OBJECTIVE_ID)
                .fetch_one(&backend.db)
                .await
                .unwrap();
        assert_eq!(receipt_status, "reconciled");
        assert_eq!(
            std::fs::read(dir.path().join("report.docx")).unwrap(),
            b"complete-after-crash"
        );
        let reconciliations: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM tool_recovery_reconciliations WHERE remediation_id='remediation-tool-fencing'",
        )
        .fetch_one(&backend.db)
        .await
        .unwrap();
        assert_eq!(reconciliations, 1);
    }

    #[tokio::test]
    async fn replacement_after_retry_success_adopts_terminal_receipt_without_replay() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        sqlx::query("UPDATE sessions SET cwd=? WHERE id=?")
            .bind(dir.path().to_string_lossy().as_ref())
            .bind(TEST_SESSION_ID)
            .execute(&backend.db)
            .await
            .unwrap();
        let args = serde_json::json!({"path": "report.docx", "blocks": []});
        let first = call_with_args("docx-first-dispatch", "write_docx", &args);
        register_tool_call(&backend, &first, &args).await;
        let (command, kind) = backend.classify(&first, &args);
        let MutationAdmission::Dispatch {
            receipt_id: Some(receipt_id),
            ..
        } = backend
            .mutation_preflight(
                &first,
                &args,
                &objective_ctx(dir.path()),
                &command,
                kind.clone(),
                false,
            )
            .await
            .unwrap()
        else {
            panic!("first dispatch must write its receipt")
        };

        claim_file_recovery(&backend, 2).await;
        let claim2 = claimed_tool_recovery(&backend, 2).await;
        let permit2 = current_permit(2);
        let recovery = super::super::tool_recovery::ToolRecoveryStore::new(backend.db.clone());
        assert_eq!(
            recovery.reconcile_claimed(&claim2, &permit2).await.unwrap(),
            super::super::tool_recovery::ToolRecoveryDisposition::RetryExact
        );
        let retry = call_with_args("docx-exact-retry", "write_docx", &args);
        register_tool_call(&backend, &retry, &args).await;
        let mut retry_ctx = objective_ctx(dir.path());
        retry_ctx.mutation_permit = Some(permit2);
        assert!(matches!(
            backend
                .mutation_preflight(&retry, &args, &retry_ctx, &command, kind, false)
                .await
                .unwrap(),
            MutationAdmission::Dispatch { .. }
        ));
        std::fs::write(dir.path().join("report.docx"), b"one-complete-retry").unwrap();
        assert!(recovery
            .settle_foreground(&receipt_id, dir.path(), true)
            .await
            .unwrap());
        let settled_statuses: Vec<String> =
            sqlx::query_scalar("SELECT status FROM tool_calls WHERE id IN (?, ?) ORDER BY id")
                .bind(crate::trajectory::trace_record_id(
                    TEST_SESSION_ID,
                    &first.id,
                ))
                .bind(crate::trajectory::trace_record_id(
                    TEST_SESSION_ID,
                    &retry.id,
                ))
                .fetch_all(&backend.db)
                .await
                .unwrap();
        assert_eq!(settled_statuses, vec!["done", "done"]);

        let now = chrono::Utc::now().timestamp_millis();
        sqlx::query(
            "UPDATE objective_remediations SET attempt_index=3, lease_expires_at=?
             WHERE id='remediation-tool-fencing'",
        )
        .bind(now + 60_000)
        .execute(&backend.db)
        .await
        .unwrap();
        sqlx::query("UPDATE objectives SET lease_expires_at=? WHERE id=?")
            .bind(now + 60_000)
            .bind(TEST_OBJECTIVE_ID)
            .execute(&backend.db)
            .await
            .unwrap();
        let claim3 = claimed_tool_recovery(&backend, 3).await;
        assert_eq!(
            recovery
                .reconcile_claimed(&claim3, &current_permit(3))
                .await
                .unwrap(),
            super::super::tool_recovery::ToolRecoveryDisposition::ReplanCurrentState
        );
        assert_eq!(
            std::fs::read(dir.path().join("report.docx")).unwrap(),
            b"one-complete-retry"
        );
        let statuses: Vec<String> =
            sqlx::query_scalar("SELECT status FROM tool_calls WHERE id IN (?, ?) ORDER BY id")
                .bind(crate::trajectory::trace_record_id(
                    TEST_SESSION_ID,
                    &first.id,
                ))
                .bind(crate::trajectory::trace_record_id(
                    TEST_SESSION_ID,
                    &retry.id,
                ))
                .fetch_all(&backend.db)
                .await
                .unwrap();
        assert_eq!(statuses, vec!["done", "done"]);
    }

    #[tokio::test]
    async fn workspace_observer_detects_tracked_deletion_and_index_only_changes() {
        for (call_id, command, prepare, mutate) in [
            (
                "bash-remove-tracked",
                "rm tracked.txt",
                None,
                "rm tracked.txt",
            ),
            (
                "bash-stage-only",
                "git add tracked.txt",
                Some("changed before staging"),
                "git add tracked.txt",
            ),
        ] {
            let backend = objective_backend(false).await;
            let temp = tempfile::tempdir().unwrap();
            let source = temp.path().join("source");
            std::fs::create_dir_all(&source).unwrap();
            let run = |args: &[&str]| {
                let output = std::process::Command::new("git")
                    .no_window()
                    .args(args)
                    .current_dir(&source)
                    .output()
                    .unwrap();
                assert!(output.status.success(), "git {:?} failed", args);
            };
            run(&["init", "-q"]);
            std::fs::write(source.join("tracked.txt"), b"original").unwrap();
            run(&["add", "tracked.txt"]);
            run(&[
                "-c",
                "user.name=CodeFactory Test",
                "-c",
                "user.email=codefactory@example.invalid",
                "commit",
                "-qm",
                "fixture",
            ]);
            let workspace = super::super::execution_workspace::allocate_or_attach(
                &backend.db,
                super::super::execution_workspace::ExecutionWorkspaceRequest {
                    objective_id: TEST_OBJECTIVE_ID.into(),
                    session_id: Some(TEST_SESSION_ID.into()),
                    source_cwd: source.clone(),
                    workspace_container: temp.path().join("managed"),
                    process_instance: "observer-test-process".into(),
                },
            )
            .await
            .unwrap();
            if let Some(contents) = prepare {
                std::fs::write(workspace.worktree_path.join("tracked.txt"), contents).unwrap();
            }
            sqlx::query("UPDATE sessions SET cwd=? WHERE id=?")
                .bind(workspace.worktree_path.to_string_lossy().as_ref())
                .bind(TEST_SESSION_ID)
                .execute(&backend.db)
                .await
                .unwrap();
            let args = serde_json::json!({"command": command});
            let call = call_with_args(call_id, "bash", &args);
            register_tool_call(&backend, &call, &args).await;
            let (classified, kind) = backend.classify(&call, &args);
            assert!(matches!(
                backend
                    .mutation_preflight(
                        &call,
                        &args,
                        &objective_ctx(&workspace.worktree_path),
                        &classified,
                        kind,
                        false,
                    )
                    .await
                    .unwrap(),
                MutationAdmission::Dispatch { .. }
            ));
            let effect = std::process::Command::new("sh")
                .no_window()
                .args(["-c", mutate])
                .current_dir(&workspace.worktree_path)
                .output()
                .unwrap();
            assert!(effect.status.success());

            claim_file_recovery(&backend, 2).await;
            let claim = claimed_tool_recovery(&backend, 2).await;
            assert_eq!(
                super::super::tool_recovery::ToolRecoveryStore::new(backend.db.clone())
                    .reconcile_claimed(&claim, &current_permit(2))
                    .await
                    .unwrap(),
                super::super::tool_recovery::ToolRecoveryDisposition::ReplanCurrentState,
                "{call_id} must be observed as already applied"
            );
        }
    }

    #[tokio::test]
    async fn explicit_external_bash_mutations_fail_before_started_receipt() {
        for (call_id, command) in [
            (
                "bash-curl-post",
                "curl -X POST https://example.invalid/hooks -d '{\"ok\":true}'",
            ),
            ("bash-kubectl-apply", "kubectl apply -f deployment.yaml"),
            (
                "bash-nohup",
                "nohup sh -c 'touch launched.marker' >/dev/null 2>&1 &",
            ),
        ] {
            let backend = objective_backend(false).await;
            let args = serde_json::json!({"command": command});
            let call = call_with_args(call_id, "bash", &args);
            register_tool_call(&backend, &call, &args).await;
            let (command, kind) = backend.classify(&call, &args);
            let admission = backend
                .mutation_preflight(
                    &call,
                    &args,
                    &objective_ctx(std::path::Path::new(".")),
                    &command,
                    kind,
                    false,
                )
                .await
                .unwrap();
            assert!(matches!(admission, MutationAdmission::Waiting(_)));
            let receipts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM side_effect_receipts")
                .fetch_one(&backend.db)
                .await
                .unwrap();
            assert_eq!(receipts, 0, "{call_id} must fail before a started receipt");
        }
    }

    /// Admission is not execution. The gate tests above stop at
    /// `mutation_preflight`, so on their own they would still hold if dispatch
    /// went on to fail — and "the gate opened" is not the thing that was broken
    /// for the user, "the file never arrived" is. This drives the whole path:
    /// classify → admit → run the real shell → observe the file → commit the
    /// receipt.
    ///
    /// A loopback-only server keeps it hermetic — no external network, no DNS —
    /// while still exercising the transport the tool really uses. The point
    /// under test is the receipt path, not HTTP.
    ///
    /// It has to be a socket rather than `file://`: PowerShell's
    /// `Invoke-WebRequest` rejects the `file` scheme ("The 'file' scheme is not
    /// supported"), so the old fixture only ever worked on the curl side and
    /// failed on Windows for a reason unrelated to the receipt contract.
    async fn serve_download_once(path: &'static str, body: &'static [u8]) -> String {
        use tokio::io::AsyncReadExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind download fixture");
        let addr = listener.local_addr().expect("download fixture addr");
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    // A GET may span multiple reads. Closing with an unread tail
                    // can reset the connection even after the response is sent.
                    let mut buf = vec![0u8; 16 * 1024];
                    let headers = async {
                        let mut used: usize = 0;
                        while used < buf.len() {
                            let count = socket.read(&mut buf[used..]).await.ok()?;
                            if count == 0 {
                                return None;
                            }
                            let start = used.saturating_sub(3);
                            used += count;
                            if buf[start..used].windows(4).any(|w| w == b"\r\n\r\n") {
                                return Some(used);
                            }
                        }
                        None
                    };
                    let Ok(Some(read)) = tokio::time::timeout(
                        std::time::Duration::from_secs(5),
                        headers,
                    ).await else {
                        return;
                    };
                    let request = String::from_utf8_lossy(&buf[..read]);
                    let requested = request.split_whitespace().nth(1).unwrap_or("/");
                    let (status, payload): (&str, &[u8]) = if requested.starts_with(path) {
                        ("200 OK", body)
                    } else {
                        ("404 Not Found", b"no such fixture route")
                    };
                    let mut response = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/octet-stream\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    )
                    .into_bytes();
                    response.extend_from_slice(payload);
                    if send_download_response(&mut socket, &response).await.is_ok() {
                        // Keep the read half alive until the GET client has closed.
                        // A client that never closes cannot pin the fixture forever.
                        let mut byte = [0];
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs(5),
                            socket.read(&mut byte),
                        ).await;
                    }
                });
            }
        });
        format!("http://{addr}{path}")
    }

    async fn send_download_response(
        socket: &mut (impl tokio::io::AsyncWrite + Unpin),
        response: &[u8],
    ) -> std::io::Result<()> {
        use tokio::io::AsyncWriteExt;
        socket.write_all(response).await?;
        socket.flush().await?;
        // Send FIN explicitly. A successful flush alone does not terminate
        // the response, and a dropped socket can yield WSAECONNRESET.
        socket.shutdown().await
    }

    #[tokio::test]
    async fn download_fixture_signals_eof_before_dropping_the_socket() {
        use tokio::io::AsyncReadExt;
        use tokio::time::{timeout, Duration};

        // Retain the server handle: dropping it must not be what sends EOF.
        let (mut server, mut client) = tokio::io::duplex(128);
        send_download_response(&mut server, b"fixture body").await.unwrap();
        let mut response = Vec::new();
        timeout(Duration::from_secs(1), client.read_to_end(&mut response))
            .await.expect("missing graceful response EOF").unwrap();
        assert_eq!(response, b"fixture body");
        drop(server);
    }

    #[tokio::test]
    async fn download_fixture_waits_for_complete_headers_across_reads() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::time::{timeout, Duration};

        let url = serve_download_once("/payload", b"fixture body").await;
        let addr = url.strip_prefix("http://").unwrap().split('/').next().unwrap();
        let mut socket = tokio::net::TcpStream::connect(addr).await.unwrap();
        let request = format!("GET /payload HTTP/1.1\r\nHost: localhost\r\nX-Pad: {}\r\n\r", "a".repeat(4096));
        socket.write_all(request.as_bytes()).await.unwrap();
        let mut byte = [0];
        assert!(
            timeout(Duration::from_millis(150), socket.read(&mut byte)).await.is_err(),
            "fixture replied or closed before the final header delimiter"
        );
        socket.write_all(b"\n").await.unwrap();
        let mut response = String::new();
        timeout(Duration::from_secs(5), socket.read_to_string(&mut response))
            .await.unwrap().unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
        assert_eq!(response.split_once("\r\n\r\n").unwrap().1, "fixture body");
    }

    #[tokio::test]
    async fn a_download_actually_lands_its_file_and_commits_the_receipt() {
        let backend = objective_backend(false).await;
        // Production builds the receipt schema at backend construction; the
        // shared fixture only lays 0007, so without this the assertion below
        // would read a table that was never provisioned.
        backend.ensure_observation_schema().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        // A real socket, not a `file://` URL: PowerShell's `Invoke-WebRequest`
        // refuses the `file` scheme outright, and a download that never
        // crossed the network was not evidence of the download path anyway.
        let url = serve_download_once("/payload.txt", b"agentcenter installer").await;
        // Windows runs commands through PowerShell, where `curl` is an alias
        // for `Invoke-WebRequest` and would reject curl's own flags.
        let command = if cfg!(windows) {
            format!("Invoke-WebRequest -UseBasicParsing -Uri {url} -OutFile fetched.txt")
        } else {
            format!("curl -fsSL {url} -o fetched.txt")
        };

        let args = serde_json::json!({"command": command});
        let call = call_with_args("bash-download-e2e", "bash", &args);
        register_tool_call(&backend, &call, &args).await;

        // The durable fence is opened by the caller, not by `execute`: a test
        // that only calls `execute` never enters the receipt path, so it would
        // be asserting a contract nobody was asked to create.
        let ctx = objective_ctx(dir.path());
        let (classified, kind) = backend.classify(&call, &args);
        let receipt_id = match backend
            .mutation_preflight(&call, &args, &ctx, &classified, kind, false)
            .await
            .expect("the download fence must persist")
        {
            MutationAdmission::Dispatch {
                receipt_id: Some(receipt_id),
                ..
            } => receipt_id,
            _ => panic!("a download into the workspace must dispatch under a started receipt"),
        };

        let out = backend
            .execute(&call, &args, &ctx)
            .await
            .expect("a download must not be fatal");
        backend
            .settle_mutation_receipt(&receipt_id, Some(&out), &ctx)
            .await
            .expect("settling the download receipt must persist");

        assert_eq!(
            out.status,
            ToolExecutionStatus::Done,
            "download did not run: {}",
            out.content
        );
        assert!(!out.is_error, "download reported an error: {}", out.content);
        assert_eq!(
            std::fs::read(dir.path().join("fetched.txt")).unwrap(),
            b"agentcenter installer",
            "the file the observation contract names must actually exist"
        );

        let (kind, state): (String, String) = sqlx::query_as(
            "SELECT resource_kind, state FROM tool_recovery_contracts WHERE receipt_id=?",
        )
        .bind(&receipt_id)
        .fetch_one(&backend.db)
        .await
        .unwrap();
        assert_eq!(kind, "workspace_file");
        assert_eq!(
            state, "settled_committed",
            "a landed download must settle its receipt, not linger as unknown"
        );
    }

    /// R4 boundary: the at-most-once guarantee is preserved for a repeat whose
    /// effect is file-scoped. `bash` that names its destination file is planned
    /// as `exact_if_unchanged`, and the receipt records the post-state of that
    /// file — so answering the second identical call from it is a true
    /// statement about the file, not a fake execution, and it is what stops a
    /// forced reprompt from appending twice.
    #[tokio::test]
    async fn a_repeated_file_scoped_local_effect_keeps_at_most_once_execution() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        let args = append_once_args();

        for call_id in ["bash-append-scope-1", "bash-append-scope-2"] {
            let call = call_with_args(call_id, "bash", &args);
            register_tool_call(&backend, &call, &args).await;
            let out = backend
                .execute(&call, &args, &objective_ctx(dir.path()))
                .await
                .expect("a local append must not be fatal");
            assert!(
                !out.is_error,
                "{call_id} must be a normal result: {}",
                out.content
            );
        }

        let log = std::fs::read_to_string(dir.path().join("effect.log")).unwrap();
        assert_eq!(
            log.lines().collect::<Vec<_>>(),
            vec!["once"],
            "a file-scoped repeat must still run at most once: {log:?}"
        );
        let policy: String =
            sqlx::query_scalar("SELECT replay_policy FROM tool_recovery_contracts LIMIT 1")
                .fetch_one(&backend.db)
                .await
                .unwrap();
        assert_eq!(
            policy, "exact_if_unchanged",
            "the file-scoped plan is what keeps this replay truthful"
        );
    }

    /// R4 boundary: requirement 4 — an external effect is still never executed
    /// twice, and the second refusal is an explicit failure with its own
    /// reason, not a receipt replay dressed up as `done`.
    #[tokio::test]
    async fn a_repeated_external_push_is_refused_both_times_and_never_replayed_as_done() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        let args = serde_json::json!({"command": "git push origin main"});

        for call_id in ["bash-external-push-1", "bash-external-push-2"] {
            let call = call_with_args(call_id, "bash", &args);
            register_tool_call(&backend, &call, &args).await;
            let out = backend
                .execute(&call, &args, &objective_ctx(dir.path()))
                .await
                .expect("a fenced external mutation is a result, not a fatal error");

            assert_eq!(
                out.status,
                ToolExecutionStatus::Error,
                "{call_id} must fail closed, never report completion: {}",
                out.content
            );
            assert_eq!(
                out.metadata
                    .as_ref()
                    .and_then(|metadata| metadata.get("code"))
                    .and_then(serde_json::Value::as_str),
                Some("external_mutation_without_observation"),
                "{call_id} must name the real reason: {}",
                out.content
            );
            assert!(
                !out.content.contains("未重复执行"),
                "{call_id} must not be answered from a receipt: {}",
                out.content
            );
        }

        let receipts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM side_effect_receipts")
            .fetch_one(&backend.db)
            .await
            .unwrap();
        assert_eq!(
            receipts, 0,
            "an external push that never dispatched must leave no receipt to replay"
        );
    }

    /// R4: re-running the exact same local command must run it again.
    ///
    /// A settled receipt for a command whose effect the workspace digest
    /// observes is a *record of what already ran*, never a licence to answer
    /// the second call with "already done". That replay made the agent believe
    /// it had re-verified a fix while nothing had executed — and the
    /// completion gate then either saw a missing re-check or, worse, read the
    /// canned `done` as a passing test.
    ///
    /// The command is one of the two real shapes from the incident (a `node`
    /// invocation), and it both prints a fresh value and leaves a uniquely
    /// named marker, so a deduplicated second call cannot masquerade as a run.
    #[tokio::test]
    async fn re_running_the_same_local_command_executes_it_again() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        let command = "node -e \"const fs=require('fs');\
const n=Date.now();const r=Math.random().toString(36).slice(2);\
fs.writeFileSync('rerun-'+n+'-'+r+'.mark','x');console.log(n+'-'+r)\"";
        let args = serde_json::json!({ "command": command });
        assert!(
            native_requires_mutation_receipt("bash", &args, &ToolKind::Mutation),
            "the local command must go through the receipt boundary at all"
        );

        let mut outputs = Vec::new();
        for call_id in ["bash-local-rerun-1", "bash-local-rerun-2"] {
            let call = call_with_args(call_id, "bash", &args);
            register_tool_call(&backend, &call, &args).await;
            let out = backend
                .execute(&call, &args, &objective_ctx(dir.path()))
                .await
                .expect("a local command must never be fatal");
            assert_eq!(
                out.status,
                ToolExecutionStatus::Done,
                "{call_id} did not run: {}",
                out.content
            );
            for text in [&out.content, &out.stdout] {
                assert!(
                    !text.contains("未重复执行"),
                    "{call_id} was answered from a receipt instead of being executed: {text}"
                );
            }
            assert!(
                out.metadata
                    .as_ref()
                    .and_then(|metadata| metadata.get("receipt_replayed"))
                    .is_none(),
                "{call_id} must be a real execution, not a receipt replay"
            );
            outputs.push(out.stdout.trim().to_string());
        }

        assert_ne!(
            outputs[0], outputs[1],
            "the second identical call was deduplicated instead of executed: {outputs:?}"
        );

        let markers = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("rerun-")
            })
            .count();
        assert_eq!(
            markers, 2,
            "each call must have really executed the command once"
        );

        // Whatever the first run settled is a record, not an authority: the
        // receipt that answered it may not be reused as a verdict.
        let (receipts, replayed): (i64, i64) = sqlx::query_as(
            "SELECT COUNT(*), COALESCE(SUM(observed_at > 0), 0)
             FROM side_effect_receipts WHERE status IN ('committed','reconciled')",
        )
        .fetch_one(&backend.db)
        .await
        .unwrap();
        assert!(
            receipts >= 1 && replayed >= 1,
            "the real executions must still settle their durable receipts"
        );
    }

    /// A verb that merely looks like a read-only one is still not read-only:
    /// `lsmalware` must never be admitted through the `ls` prefix. What it does
    /// earn is an observer — the workspace digest — because an unfamiliar local
    /// binary is exactly as observable as `rm`, and refusing it outright left no
    /// reachable outcome at all. Which binary may run is the permission mode's
    /// decision, not the receipt gate's.
    #[tokio::test]
    async fn an_unfamiliar_local_executable_is_observed_rather_than_admitted_as_read_only() {
        let backend = objective_backend(false).await;
        let command = "lsmalware --perform-side-effect";
        assert!(
            !bash_is_explicit_read_only(command),
            "a read-only prefix look-alike must never pass as read-only"
        );
        assert!(
            native_requires_mutation_receipt(
                "bash",
                &serde_json::json!({"command": command}),
                &ToolKind::ReadOnly
            ),
            "an unfamiliar executable still dispatches only behind a durable receipt"
        );

        let dir = tempfile::tempdir().unwrap();
        let args = serde_json::json!({"command": command});
        let call = call_with_args("bash-read-prefix-lookalike", "bash", &args);
        register_tool_call(&backend, &call, &args).await;
        let (classified, kind) = backend.classify(&call, &args);
        let admission = backend
            .mutation_preflight(&call, &args, &objective_ctx(dir.path()), &classified, kind, false)
            .await
            .unwrap();
        assert!(
            matches!(admission, MutationAdmission::Dispatch { .. }),
            "a local effect the workspace digest can observe must have a way through"
        );
        let policy: String = sqlx::query_scalar(
            "SELECT replay_policy FROM tool_recovery_contracts LIMIT 1",
        )
        .fetch_one(&backend.db)
        .await
        .unwrap();
        assert_eq!(
            policy, "never_after_dispatch",
            "an imprecise observer must never authorise a replay"
        );
    }

    /// The report that opened this fix: a plain GET for an installer, refused
    /// as `curl` and again as `Invoke-WebRequest`, with "replan with an
    /// observable tool" as the only advice — and no such tool exists for HTTP.
    /// The file it writes is the observation contract.
    #[tokio::test]
    async fn a_download_dispatches_against_the_file_it_writes() {
        for (call_id, command, expected) in [
            (
                "bash-curl-download",
                "curl -fsSL https://example.invalid/install/agentcenter/download -o agentcenter-install.sh",
                "agentcenter-install.sh",
            ),
            (
                "bash-curl-redirect-download",
                "curl -fsSL https://example.invalid/install.sh > install.sh",
                "install.sh",
            ),
        ] {
            let backend = objective_backend(false).await;
            let dir = tempfile::tempdir().unwrap();
            let args = serde_json::json!({"command": command});
            let call = call_with_args(call_id, "bash", &args);
            register_tool_call(&backend, &call, &args).await;
            let (classified, kind) = backend.classify(&call, &args);
            let admission = backend
                .mutation_preflight(&call, &args, &objective_ctx(dir.path()), &classified, kind, false)
                .await
                .unwrap();
            assert!(
                matches!(admission, MutationAdmission::Dispatch { .. }),
                "{call_id} must reach dispatch"
            );
            let (resource_kind, locator): (String, String) = sqlx::query_as(
                "SELECT resource_kind, safe_locator_json FROM tool_recovery_contracts LIMIT 1",
            )
            .fetch_one(&backend.db)
            .await
            .unwrap();
            assert_eq!(resource_kind, "workspace_file", "{call_id}");
            assert!(
                locator.contains(expected),
                "{call_id} must be observed by {expected}, got {locator}"
            );
        }
    }

    /// `npm install` was indistinguishable from an unobservable remote write:
    /// neither had an entry on the local allowlist, so both settled `Waiting`
    /// no matter which permission mode the user had chosen.
    #[tokio::test]
    async fn dependency_installs_are_admitted_while_remote_writes_stay_fenced() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        let args = serde_json::json!({"command": "npm install"});
        let call = call_with_args("bash-npm-install", "bash", &args);
        register_tool_call(&backend, &call, &args).await;
        let (classified, kind) = backend.classify(&call, &args);
        assert!(matches!(
            backend
                .mutation_preflight(&call, &args, &objective_ctx(dir.path()), &classified, kind, false)
                .await
                .unwrap(),
            MutationAdmission::Dispatch { .. }
        ));

        let backend = objective_backend(false).await;
        let args = serde_json::json!({"command": "npm publish"});
        let call = call_with_args("bash-npm-publish", "bash", &args);
        register_tool_call(&backend, &call, &args).await;
        let (classified, kind) = backend.classify(&call, &args);
        let admission = backend
            .mutation_preflight(&call, &args, &objective_ctx(dir.path()), &classified, kind, false)
            .await
            .unwrap();
        let MutationAdmission::Refused(outcome) = admission else {
            panic!("publishing to a registry has no local observer");
        };
        assert_eq!(
            outcome
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("code"))
                .and_then(serde_json::Value::as_str),
            Some("external_mutation_without_observation")
        );
        assert!(
            outcome.content.contains("deliver_changes"),
            "a fenced effect must name a reachable alternative, got: {}",
            outcome.content
        );
    }

    /// The gate and the refusal's family name must answer the same question.
    /// Windows spells a background process without `&`, so this asserts both
    /// spellings through the shared classifier — and it runs everywhere, which
    /// is what keeps the Windows form covered from macOS and Linux hosts.
    #[test]
    fn background_spellings_classify_as_background_on_every_platform() {
        for command in [
            "Start-Process powershell -ArgumentList '-Command whoami'",
            "Start-Job -ScriptBlock { Get-Date }",
            "nohup sh -c 'touch launched' >/dev/null 2>&1 &",
            "nohup ./server >server.log 2>&1",
            "sleep 30 &",
            "./server & echo started",
            "cargo build 2>&1 &",
        ] {
            assert!(
                super::command_forks_to_background(command),
                "expected the background family for: {command}"
            );
        }
        for command in [
            "cargo test --manifest-path src-tauri/Cargo.toml",
            "echo one && echo two",
            "grep -n 'a & b' src/lib.rs",
            "cargo test --manifest-path src-tauri/Cargo.toml 2>&1 | tail -30",
            "pnpm test > out.log 2>&1",
            "make build &> build.log",
            "make build &>> build.log",
            "echo failed >&2",
            "exec 3<&0",
            "cargo test |& tee test.log",
        ] {
            assert!(
                !super::command_forks_to_background(command),
                "expected a foreground family for: {command}"
            );
        }
    }

    #[tokio::test]
    async fn unobservable_background_mutation_fails_closed_before_dispatch_or_started_receipt() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("must-not-launch.txt");
        let command = if cfg!(windows) {
            "Start-Process powershell -ArgumentList '-Command Set-Content must-not-launch.txt launched'"
        } else {
            "nohup sh -c 'printf launched > must-not-launch.txt' >/dev/null 2>&1 &"
        };
        let args = serde_json::json!({"command": command});
        let tool_call = call_with_args("unobservable-background", "bash", &args);
        register_tool_call(&backend, &tool_call, &args).await;

        let out = backend
            .execute(&tool_call, &args, &objective_ctx(dir.path()))
            .await
            .expect("missing observer is a system-owned wait");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        assert_eq!(out.status, ToolExecutionStatus::Error);
        assert_eq!(
            out.metadata
                .as_ref()
                .and_then(|metadata| metadata.get("code"))
                .and_then(serde_json::Value::as_str),
            Some("background_process_without_observation")
        );
        assert!(!marker.exists(), "the background process must never launch");
        let receipts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM side_effect_receipts")
            .fetch_one(&backend.db)
            .await
            .unwrap();
        assert_eq!(receipts, 0, "fail-closed is before a started receipt");
        let side_effect_started: i64 =
            sqlx::query_scalar("SELECT side_effect_started FROM objectives WHERE id=?")
                .bind(TEST_OBJECTIVE_ID)
                .fetch_one(&backend.db)
                .await
                .unwrap();
        assert_eq!(side_effect_started, 0);
    }

    #[tokio::test]
    async fn undeclared_mcp_mutation_fails_closed_before_native_fallback_or_receipt() {
        let backend = objective_backend(false).await;
        backend
            .mcp_tool_names
            .write()
            .unwrap()
            .insert("mcp_without_observer".into());
        let dir = tempfile::tempdir().unwrap();
        let args = serde_json::json!({"secret": "must-not-be-persisted"});
        let tool_call = call_with_args("mcp-observer-missing", "mcp_without_observer", &args);
        register_tool_call(&backend, &tool_call, &args).await;

        let out = backend
            .execute(&tool_call, &args, &objective_ctx(dir.path()))
            .await
            .expect("undeclared MCP mutation is held by the system");

        assert_eq!(out.status, ToolExecutionStatus::Error);
        assert_eq!(
            out.metadata
                .as_ref()
                .and_then(|metadata| metadata.get("code"))
                .and_then(serde_json::Value::as_str),
            Some("mcp_mutation_without_observation")
        );
        let receipts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM side_effect_receipts")
            .fetch_one(&backend.db)
            .await
            .unwrap();
        assert_eq!(receipts, 0);
    }

    #[tokio::test]
    async fn dot048c4_reuses_a_legacy_mixed_batch_after_upgrade() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        let ctx = objective_ctx(dir.path());
        let file = dir.path().join("batch.txt");
        std::fs::write(&file, "A B").unwrap();
        let original = serde_json::json!({
            "path":"batch.txt", "edits":[
                {"old_string":"A","new_string":"A!","replace_all":false},
                {"old_string":"B","new_string":"B?"}
            ]
        });
        let first = call_with_args("old-batch", "edit_file", &original);
        register_tool_call(&backend, &first, &original).await;
        assert!(!backend.execute(&first, &original, &ctx).await.unwrap().is_error);
        // Before upgrade the stored fingerprint was over the unmodified arguments.
        let action = opaque_digest(&[
            "edit_file", &canonical_json(&original), &dir.path().to_string_lossy(), TEST_BINDING_ID, "1",
        ]);
        let key = opaque_digest(&[TEST_OBJECTIVE_ID, &action, TEST_BINDING_ID, "1"]);
        let receipt = opaque_digest(&["side_effect_receipt", &key]);
        sqlx::query("INSERT INTO side_effect_receipts
                     (id, objective_id, binding_id, revision, action_fingerprint, idempotency_key,
                      status, summary_json, created_at, observed_at)
                     SELECT ?, objective_id, binding_id, revision, ?, ?, status, summary_json,
                            created_at, observed_at FROM side_effect_receipts")
            .bind(&receipt).bind(&action).bind(key).execute(&backend.db).await.unwrap();
        sqlx::query("UPDATE side_effect_observation_contracts SET receipt_id=?, action_fingerprint=?,
                     safe_locator_json=json_remove(safe_locator_json, '$.workspace_digest')")
            .bind(&receipt).bind(&action).execute(&backend.db).await.unwrap();
        sqlx::query("UPDATE tool_recovery_call_links SET receipt_id=?")
            .bind(&receipt).execute(&backend.db).await.unwrap();
        sqlx::query("DELETE FROM side_effect_receipts WHERE id<>?")
            .bind(&receipt).execute(&backend.db).await.unwrap();
        sqlx::query("UPDATE tool_calls SET action_signature=?")
            .bind(action).execute(&backend.db).await.unwrap();
        let declarations = serde_json::json!([{
            "id": "old-batch",
            "function": {"name":"edit_file", "arguments":original.to_string()}
        }]);
        sqlx::query("UPDATE messages SET tool_calls=? WHERE id='assistant-message'")
            .bind(declarations.to_string()).execute(&backend.db).await.unwrap();
        sqlx::query("UPDATE tool_calls SET arguments='{}'")
            .execute(&backend.db).await.unwrap();
        let mut retry = original;
        retry["edits"][0].as_object_mut().unwrap().remove("replace_all");
        let call = call_with_args("new-batch", "edit_file", &retry);
        register_tool_call(&backend, &call, &retry).await;
        let out = backend.execute(&call, &retry, &ctx).await.unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "A! B?");
        assert_eq!(out.metadata.unwrap()["receipt_replayed"], true);
    }

    #[tokio::test]
    async fn dot048c4_batch_placeholders_do_not_repeat_or_merge_different_edits() {
        for explicit_first in [false, true] {
            let backend = objective_backend(false).await;
            let dir = tempfile::tempdir().unwrap();
            let ctx = objective_ctx(dir.path());
            let file = dir.path().join("batch.txt");
            std::fs::write(&file, "seed").unwrap();
            for (id, explicit, replacement, expected) in [
                ("initial", explicit_first, "seed!", "seed!"),
                ("retry", !explicit_first, "seed!", "seed!"),
                ("different", false, "seed?", "seed?!"),
            ] {
                let mut args = serde_json::json!({
                    "path":"batch.txt", "edits":[{"old_string":"seed","new_string":replacement}]
                });
                if explicit {
                    args["replace_all"] = false.into();
                    args["old_string"] = "".into();
                    args["new_string"] = "".into();
                    args["edits"][0]["replace_all"] = false.into();
                }
                let call = call_with_args(id, "edit_file", &args);
                assert!(backend.admission_denial(&call, &args, &ctx).await.is_none());
                register_tool_call(&backend, &call, &args).await;
                let out = backend.execute(&call, &args, &ctx).await.unwrap();
                assert!(!out.is_error, "{}", out.content);
                assert_eq!(std::fs::read_to_string(&file).unwrap(), expected);
                if id == "retry" {
                    assert_eq!(out.metadata.unwrap()["receipt_replayed"], true);
                }
            }
        }
    }

    #[tokio::test]
    async fn dot048c4_applied_edit_reaches_replay_after_admission() {
        check_repeat_edit("after", false, 0, 0).await;
    }

    #[tokio::test]
    async fn dot048c4_explicit_default_does_not_repeat_an_append() {
        for explicit_first in [false, true] {
            check_repeat_edit("seed!", explicit_first, 0, 0).await;
        }
    }

    #[tokio::test]
    async fn dot048c4_single_edit_with_empty_batch_is_still_one_edit() {
        for (first, second) in [(1, 1), (1, 0), (0, 1), (2, 0), (0, 2)] {
            check_repeat_edit("seed!", false, first, second).await;
            check_repeat_edit("seed!", true, first, second).await;
        }
    }

    async fn check_repeat_edit(replacement: &str, explicit_first: bool, first: u8, second: u8) {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        let ctx = objective_ctx(dir.path());
        let file = dir.path().join("state.txt");
        std::fs::write(&file, "seed").unwrap();
        for (id, explicit) in [("first", explicit_first), ("second", !explicit_first)] {
            let mut args = serde_json::json!({"path":"state.txt", "old_string":"seed", "new_string":replacement});
            if explicit {
                args["replace_all"] = false.into();
            }
            match if id == "first" { first } else { second } {
                1 => args["edits"] = serde_json::json!([]),
                2 => args["edits"] = serde_json::Value::Null,
                _ => {}
            }
            let call = call_with_args(id, "edit_file", &args);
            let denial = backend.admission_denial(&call, &args, &ctx).await;
            assert!(denial.is_none(), "{id}: {denial:?}");
            register_tool_call(&backend, &call, &args).await;
            let result = backend.execute(&call, &args, &ctx).await.unwrap();
            assert!(!result.is_error, "{}", result.content);
            assert_eq!(std::fs::read_to_string(&file).unwrap(), replacement);
            if id == "first" {
                let stored: String = sqlx::query_scalar("SELECT action_fingerprint FROM side_effect_receipts")
                    .fetch_one(&backend.db).await.unwrap();
                let original = opaque_digest(&[
                    "edit_file", &canonical_json(&args), &dir.path().to_string_lossy(), TEST_BINDING_ID, "1",
                ]);
                assert_eq!(stored, original);
            } else {
                assert_eq!(result.metadata.unwrap()["receipt_replayed"], true);
            }
        }
        let signatures: i64 = sqlx::query_scalar("SELECT COUNT(DISTINCT action_signature) FROM tool_calls")
            .fetch_one(&backend.db).await.unwrap();
        assert_eq!(signatures, 1);
        if replacement == "after" {
            let changed = serde_json::json!({"path":"state.txt", "old_string":"seed", "new_string":"different"});
            let call = call_with_args("different", "edit_file", &changed);
            assert!(backend.admission_denial(&call, &changed, &ctx).await.is_some());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dot048c4_changed_workspace_cannot_borrow_same_bytes() {
        use std::os::unix::fs::symlink;
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        let link = dir.path().join("current");
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        symlink(&a, &link).unwrap();
        let args = serde_json::json!({"path":"state.txt", "content":"after"});
        let ctx = objective_ctx(&link);
        let first = call_with_args("original", "write_file", &args);
        register_tool_call(&backend, &first, &args).await;
        assert!(!backend.execute(&first, &args, &ctx).await.unwrap().is_error);
        std::fs::remove_file(&link).unwrap();
        symlink(&b, &link).unwrap();
        std::fs::write(b.join("state.txt"), "after").unwrap();
        let retry = call_with_args("retry", "write_file", &args);
        register_tool_call(&backend, &retry, &args).await;
        let out = backend.execute(&retry, &args, &ctx).await.unwrap();
        assert!(out.is_error, "{}", out.content);
        assert_eq!(out.metadata.unwrap()["code"], "tool_receipt_stale");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dot048c4_settled_new_file_tracks_its_original_directory() {
        check_objective_file_alias(false).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dot048c4_pending_file_rejects_a_retargeted_directory() {
        check_objective_file_alias(true).await;
    }

    #[cfg(unix)]
    async fn check_objective_file_alias(pending: bool) {
        use std::os::unix::fs::symlink;
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        let link = dir.path().join("current");
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        symlink(&a, &link).unwrap();
        let args = serde_json::json!({"path":"current/state.txt", "content":"after"});
        let mut ctx = objective_ctx(dir.path());
        if pending {
            std::fs::write(a.join("state.txt"), "before").unwrap();
            prime_file_receipt_without_dispatch(&backend, &ctx, "old", "write_file", &args).await;
            std::fs::write(a.join("state.txt"), "after").unwrap();
            claim_file_recovery(&backend, 2).await;
            ctx.mutation_permit = Some(current_permit(2));
        } else {
            let call = call_with_args("old", "write_file", &args);
            register_tool_call(&backend, &call, &args).await;
            let out = backend.execute(&call, &args, &ctx).await.unwrap();
            assert!(!out.is_error, "{}", out.content);
            let same = call_with_args("same-target", "write_file", &args);
            register_tool_call(&backend, &same, &args).await;
            let out = backend.execute(&same, &args, &ctx).await.unwrap();
            assert!(!out.is_error, "{}", out.content);
            assert_eq!(out.metadata.unwrap()["receipt_replayed"], true);
        }
        std::fs::remove_file(&link).unwrap();
        symlink(&b, &link).unwrap();
        let next = call_with_args("new-target", "write_file", &args);
        register_tool_call(&backend, &next, &args).await;
        let out = backend.execute(&next, &args, &ctx).await.unwrap();
        assert_ne!(out.status, ToolExecutionStatus::Done, "{}", out.content);
        let code = if pending { "tool_observation_conflict" } else { "tool_receipt_stale" };
        assert_eq!(out.metadata.unwrap()["code"], code);
        assert!(!b.join("state.txt").exists());
        assert_eq!(std::fs::read(a.join("state.txt")).unwrap(), b"after");
    }

    #[tokio::test]
    async fn dot048c4_recovery_rechecks_after_file_lock_wait() {
        for (name, expired, contents) in [
            ("write_file", false, Some("first + external")),
            ("edit_file", false, Some("first + external")),
            ("write_file", true, Some("first")),
            ("edit_file", false, Some("external replacement")),
            ("edit_file", false, Some("first first")),
            ("edit_file", false, None),
            ("edit_file", true, Some("external replacement")),
            ("edit_file", true, None),
        ] {
            let backend = objective_backend(false).await;
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("tracked.txt");
            let mut ctx = objective_ctx(dir.path());
            let args = serde_json::json!({"path":"tracked.txt","content":"first"});
            let first = call_with_args("original", "write_file", &args);
            register_tool_call(&backend, &first, &args).await;
            assert!(!backend.execute(&first, &args, &ctx).await.unwrap().is_error);
            claim_file_recovery(&backend, 2).await;
            ctx.mutation_permit = Some(current_permit(2));
            let args = if name == "write_file" {
                serde_json::json!({"path":"tracked.txt","content":"second"})
            } else {
                serde_json::json!({"path":"tracked.txt","old_string":"first","new_string":"second"})
            };
            let next = call_with_args("next", name, &args);
            register_tool_call(&backend, &next, &args).await;
            let held = crate::tools::file_lock::acquire(&file).await;
            let change = async {
                loop {
                    let ready: bool = sqlx::query_scalar(
                        "SELECT EXISTS(SELECT 1 FROM side_effect_receipts WHERE status='started')",
                    ).fetch_one(&backend.db).await.unwrap();
                    if ready {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
                if expired {
                    sqlx::query("UPDATE objective_remediations SET lease_expires_at=1")
                        .execute(&backend.db).await.unwrap();
                }
                match contents {
                    Some(text) => std::fs::write(&file, text).unwrap(),
                    None => std::fs::remove_file(&file).unwrap(),
                }
                drop(held);
            };
            let attempt = backend.execute(&next, &args, &ctx);
            let (_, result) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                tokio::join!(change, attempt)
            }).await.unwrap();
            match contents {
                Some(text) => assert_eq!(std::fs::read_to_string(&file).unwrap(), text, "{name}"),
                None => assert!(!file.try_exists().unwrap()),
            }
            let result = result.unwrap();
            assert_ne!(result.status, ToolExecutionStatus::Done);
            let code = if expired { "mutation_permit_lost" } else { "tool_receipt_stale" };
            let meta = result.metadata.unwrap_or_default();
            assert_eq!(meta["code"], code, "{name} {contents:?} expired={expired}");
            assert_eq!(meta["not_executed"], true);
            let states: Vec<String> = sqlx::query_scalar("SELECT status FROM side_effect_receipts ORDER BY rowid")
                .fetch_all(&backend.db).await.unwrap();
            assert_eq!(states, ["committed","cancelled"]);
        }
    }

    // An earlier native call ended without a result. Only the recovery
    // observer can establish that it never changed this file.
    async fn refused_unknown_retry(name: &str, race: &str, expected: &str) {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("tracked.txt");
        std::fs::write(&file, "before").unwrap();
        let mut ctx = objective_ctx(dir.path());
        let args = if name == "write_file" {
            serde_json::json!({"path":"tracked.txt","content":"after"})
        } else {
            serde_json::json!({"path":"tracked.txt","old_string":"before","new_string":"after"})
        };
        let id = prime_file_receipt_without_dispatch(&backend, &ctx, "old", name, &args).await;
        backend.settle_mutation_receipt(&id, None, &ctx).await.unwrap();
        let status = || sqlx::query_scalar::<_, String>("SELECT status FROM side_effect_receipts WHERE id=?")
            .bind(&id).fetch_one(&backend.db);
        assert_eq!(status().await.unwrap(), "unknown");
        claim_file_recovery(&backend, 2).await;
        ctx.mutation_permit = Some(current_permit(2));
        let retry = call_with_args("retry", name, &args);
        register_tool_call(&backend, &retry, &args).await;
        let held = crate::tools::file_lock::acquire(&file).await;
        let change = async {
            while !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM side_effect_observation_contracts
                 WHERE receipt_id=? AND last_dispatch_epoch=2 AND state='definitely_not_applied'
                   AND observed_digest=precondition_digest AND observation_count>0)",
            ).bind(&id).fetch_one(&backend.db).await.unwrap() {
                tokio::task::yield_now().await;
            }
            if !race.is_empty() {
                assert_eq!(sqlx::query(race).execute(&backend.db).await.unwrap().rows_affected(), 1);
            }
            if name == "edit_file" {
                std::fs::write(&file, "external").unwrap();
            }
            drop(held);
        };
        let (_, result) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(change, backend.execute(&retry, &args, &ctx))
        }).await.unwrap();
        let result = result.unwrap();
        assert_ne!(result.status, ToolExecutionStatus::Done);
        let meta = result.metadata.unwrap();
        assert_eq!(meta["not_executed"], true);
        if name == "write_file" {
            assert_eq!(meta["code"], "mutation_permit_lost");
            assert_eq!(std::fs::read(&file).unwrap(), b"before");
        } else {
            assert_eq!(meta["code"], "tool_receipt_stale");
            assert_eq!(std::fs::read(&file).unwrap(), b"external");
        }
        assert_eq!(status().await.unwrap(), expected, "{name}: {race}");
    }

    #[tokio::test]
    async fn dot048c4_unknown_retry_refused_after_external_edit() {
        refused_unknown_retry("edit_file", "", "cancelled").await;
    }

    #[tokio::test]
    async fn dot048c4_unknown_retry_refused_after_expiry() {
        refused_unknown_retry("write_file", "UPDATE objective_remediations SET lease_expires_at=1", "cancelled").await;
    }

    #[tokio::test]
    async fn dot048c4_unknown_retry_requires_its_own_proof_at_settlement() {
        for (change, expected) in [
            ("UPDATE side_effect_observation_contracts SET state='still_unknown'", "unknown"),
            ("UPDATE side_effect_observation_contracts SET observed_digest=NULL", "unknown"),
            ("UPDATE side_effect_observation_contracts SET last_dispatch_epoch=3", "unknown"),
            ("UPDATE objective_bindings SET resource_generation=2", "unknown"),
            ("UPDATE side_effect_receipts SET status='committed'", "committed"),
            ("UPDATE side_effect_receipts SET status='reconciled'", "reconciled"),
        ] {
            let lost = change.contains("epoch") || change.contains("generation");
            refused_unknown_retry(if lost { "write_file" } else { "edit_file" }, change, expected).await;
        }
    }

    #[tokio::test]
    async fn dot048c4_recovery_respects_external_changes_across_new_actions() {
        use serde_json::json;
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("artifact.txt");
        let mut ctx = objective_ctx(dir.path());
        let args = json!({"path":"artifact.txt","content":"first"});
        let first = call_with_args("first", "write_file", &args);
        register_tool_call(&backend, &first, &args).await;
        assert!(!backend.execute(&first, &args, &ctx).await.unwrap().is_error);
        std::fs::write(&file, "external").unwrap();
        claim_file_recovery(&backend, 2).await;
        ctx.mutation_permit = Some(current_permit(2));

        for (id, name, args, allow) in [
            ("alias", "write_file", json!({"path":"./artifact.txt","content":"first"}), false),
            ("different", "write_file", json!({"path":"artifact.txt","content":"replacement"}), false),
            ("revert", "edit_file", json!({"path":"artifact.txt","old_string":"external","new_string":"first"}), false),
            ("near", "edit_file", json!({"path":"artifact.txt","old_string":"external","new_string":"first!"}), false),
            ("noop", "edit_file", json!({"path":"artifact.txt","old_string":"missing","new_string":"noop","replace_all":true}), false),
            ("other", "write_file", json!({"path":"other.txt","content":"independent"}), true),
            ("preserve", "edit_file", json!({"path":"./artifact.txt","old_string":"external","new_string":"external + checked"}), true),
            ("followup", "write_file", json!({"path":"artifact.txt","content":"external + checked twice"}), true),
        ] {
            let call = call_with_args(id, name, &args);
            register_tool_call(&backend, &call, &args).await;
            let result = backend.execute(&call, &args, &ctx).await.unwrap();
            assert_eq!(result.is_error, !allow, "{id}: {}", result.content);
            if !allow {
                assert_eq!(std::fs::read(&file).unwrap(), b"external", "{id}");
                assert_eq!(result.metadata.unwrap()["code"], "tool_receipt_stale");
                let count: i64 = sqlx::query_scalar("SELECT count(*) FROM side_effect_receipts")
                    .fetch_one(&backend.db).await.unwrap();
                assert_eq!(count, 1);
            }
        }
        let args=json!({"path":"artifact.txt","content":"discard everything"});
        let next=call_with_args("discard","write_file",&args);
        register_tool_call(&backend,&next,&args).await;
        assert!(backend.execute(&next,&args,&ctx).await.unwrap().is_error);
        assert_eq!(std::fs::read(dir.path().join("other.txt")).unwrap(), b"independent");
        assert_eq!(std::fs::read(file).unwrap(), b"external + checked twice");
    }

    #[tokio::test]
    async fn dot048c4_objective_file_receipt_requires_current_contents() {
        for tool in ["write_file", "edit_file"] {
            for change in ["unchanged", "external", "deleted", "reverted", "missing-proof", "reconciled", "drift", "legacy"] {
                let backend = objective_backend(false).await;
                let dir = tempfile::tempdir().unwrap();
                let file = dir.path().join("state.txt");
                std::fs::write(&file, "before").unwrap();
                let args = if tool == "write_file" {
                    serde_json::json!({"path":"state.txt", "content":"after"})
                } else {
                    serde_json::json!({"path":"state.txt", "old_string":"before", "new_string":"after"})
                };
                let ctx = objective_ctx(dir.path());
                let first = call_with_args("original-write", tool, &args);
                register_tool_call(&backend, &first, &args).await;
                let out = backend.execute(&first, &args, &ctx).await.unwrap();
                assert!(!out.is_error, "{tool}: {}", out.content);
                assert_eq!(std::fs::read(&file).unwrap(), b"after");
                match change {
                    "legacy" => {
                        sqlx::query("UPDATE side_effect_observation_contracts
                                     SET safe_locator_json=json_remove(safe_locator_json, '$.workspace_digest')")
                            .execute(&backend.db).await.unwrap();
                    }
                    "reconciled" | "drift" => {
                        sqlx::query("UPDATE side_effect_receipts SET status='reconciled', summary_json=?")
                            .bind(serde_json::json!({"status":"done","recovery":"replan_current_state"}).to_string())
                            .execute(&backend.db).await.unwrap();
                        sqlx::query("UPDATE side_effect_observation_contracts SET state='conflict', observed_digest=NULL")
                            .execute(&backend.db).await.unwrap();
                        if change == "drift" {
                            std::fs::write(&file, "other").unwrap();
                        }
                    }
                    "external" => std::fs::write(&file, "other").unwrap(),
                    "deleted" => std::fs::remove_file(&file).unwrap(),
                    "reverted" => std::fs::write(&file, "before").unwrap(),
                    "missing-proof" => {
                        let deleted = sqlx::query("DELETE FROM side_effect_observation_contracts")
                            .execute(&backend.db).await.unwrap();
                        assert_eq!(deleted.rows_affected(), 1);
                    }
                    _ => {}
                }
                let before = std::fs::read(&file).ok();
                let retry = call_with_args("new-provider-id", tool, &args);
                register_tool_call(&backend, &retry, &args).await;
                let out = backend.execute(&retry, &args, &ctx).await.unwrap();
                assert_eq!(std::fs::read(&file).ok(), before, "{tool} {change}");
                let valid = matches!(change, "unchanged" | "reconciled" | "legacy");
                assert_eq!(out.is_error, !valid, "{tool} {change}: {}", out.content);
                let meta = out.metadata.unwrap();
                if valid {
                    assert_eq!(meta["receipt_replayed"], true);
                } else {
                    assert_eq!(meta["code"], "tool_receipt_stale");
                    assert_ne!(meta["receipt_replayed"], true);
                    assert!(out.content.contains("已拒绝本次写入"));
                    assert!(!out.content.contains("未重复执行"));
                    assert!(!out.content.contains("持久化回执确认完成"));
                }
                let evidence: (i64, i64) = sqlx::query_as(
                    "SELECT (SELECT COUNT(*) FROM side_effect_receipts WHERE status IN ('committed','reconciled')),
                            (SELECT COUNT(*) FROM tool_recovery_call_links)"
                ).fetch_one(&backend.db).await.unwrap();
                assert_eq!(evidence, (1, 2));
            }
        }
    }

    #[tokio::test]
    async fn restarted_edit_observer_reconciles_applied_without_replaying() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("state.txt"), "before\n").unwrap();
        let args = serde_json::json!({
            "path": "state.txt",
            "old_string": "before",
            "new_string": "after"
        });
        let ctx = objective_ctx(dir.path());
        prime_file_receipt_without_dispatch(
            &backend,
            &ctx,
            "edit-before-applied-crash",
            "edit_file",
            &args,
        )
        .await;
        // Simulate the exact crash window: the filesystem mutation committed,
        // but the old future never settled its receipt.
        std::fs::write(dir.path().join("state.txt"), "after\n").unwrap();
        claim_file_recovery(&backend, 2).await;
        let resumed = call_with_args("edit-after-applied-crash", "edit_file", &args);
        register_tool_call(&backend, &resumed, &args).await;
        let mut recovery_ctx = ctx.clone();
        recovery_ctx.mutation_permit = Some(current_permit(2));

        let out = backend
            .execute(&resumed, &args, &recovery_ctx)
            .await
            .unwrap();

        assert_eq!(out.status, ToolExecutionStatus::Done);
        assert!(
            !out.is_error,
            "an applied edit is replayed from its receipt"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("state.txt")).unwrap(),
            "after\n"
        );
        let (receipt_status, observation_state): (String, String) = sqlx::query_as(
            "SELECT r.status, o.state
             FROM side_effect_receipts r
             JOIN side_effect_observation_contracts o ON o.receipt_id=r.id",
        )
        .fetch_one(&backend.db)
        .await
        .unwrap();
        assert_eq!(receipt_status, "reconciled");
        assert_eq!(observation_state, "applied");
    }

    #[tokio::test]
    async fn restarted_write_observer_reconciles_applied_with_redacted_contract() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        let secret_content = "private-content-must-not-enter-contract\n";
        let args = serde_json::json!({
            "path": "nested/state.txt",
            "content": secret_content
        });
        std::fs::create_dir_all(dir.path().join("nested")).unwrap();
        let ctx = objective_ctx(dir.path());
        prime_file_receipt_without_dispatch(
            &backend,
            &ctx,
            "write-before-applied-crash",
            "write_file",
            &args,
        )
        .await;
        std::fs::write(dir.path().join("nested/state.txt"), secret_content).unwrap();
        claim_file_recovery(&backend, 2).await;
        let resumed = call_with_args("write-after-applied-crash", "write_file", &args);
        register_tool_call(&backend, &resumed, &args).await;
        let mut recovery_ctx = ctx.clone();
        recovery_ctx.mutation_permit = Some(current_permit(2));

        let out = backend
            .execute(&resumed, &args, &recovery_ctx)
            .await
            .unwrap();

        assert_eq!(out.status, ToolExecutionStatus::Done);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("nested/state.txt")).unwrap(),
            secret_content
        );
        let (locator, before_digest, expected_digest, observed_digest, state): (
            String,
            String,
            String,
            Option<String>,
            String,
        ) = sqlx::query_as(
            "SELECT safe_locator_json, precondition_digest,
                    expected_postcondition_digest, observed_digest, state
             FROM side_effect_observation_contracts",
        )
        .fetch_one(&backend.db)
        .await
        .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&locator).unwrap(),
            serde_json::json!({
                "workspace_relative_path": "nested/state.txt",
                "workspace_digest": bytes_digest(dir.path().canonicalize().unwrap().as_os_str().as_encoded_bytes()),
            })
        );
        let workspace_path = dir.path().to_string_lossy().into_owned();
        for persisted in [&locator, &before_digest, &expected_digest] {
            assert!(!persisted.contains(secret_content));
            assert!(!persisted.contains(workspace_path.as_str()));
        }
        assert!(before_digest.starts_with("sha256:"));
        assert!(expected_digest.starts_with("sha256:"));
        assert_eq!(observed_digest.as_deref(), Some(expected_digest.as_str()));
        assert_eq!(state, "applied");
    }

    #[tokio::test]
    async fn restarted_edit_observer_retries_definitely_not_applied_once_with_new_permit() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("state.txt"), "before\n").unwrap();
        let args = serde_json::json!({
            "path": "state.txt",
            "old_string": "before",
            "new_string": "after"
        });
        let ctx = objective_ctx(dir.path());
        prime_file_receipt_without_dispatch(
            &backend,
            &ctx,
            "edit-before-not-applied-crash",
            "edit_file",
            &args,
        )
        .await;
        claim_file_recovery(&backend, 2).await;
        let mut recovery_ctx = ctx.clone();
        recovery_ctx.mutation_permit = Some(current_permit(2));

        for call_id in ["edit-not-applied-resume", "edit-same-permit-replay"] {
            let resumed = call_with_args(call_id, "edit_file", &args);
            register_tool_call(&backend, &resumed, &args).await;
            let out = backend
                .execute(&resumed, &args, &recovery_ctx)
                .await
                .unwrap();
            assert_eq!(out.status, ToolExecutionStatus::Done);
            assert!(!out.is_error);
        }

        assert_eq!(
            std::fs::read_to_string(dir.path().join("state.txt")).unwrap(),
            "after\n"
        );
        let (receipts, last_dispatch_epoch, state): (i64, i64, String) = sqlx::query_as(
            "SELECT COUNT(*), MAX(o.last_dispatch_epoch), MAX(o.state)
             FROM side_effect_receipts r
             JOIN side_effect_observation_contracts o ON o.receipt_id=r.id",
        )
        .fetch_one(&backend.db)
        .await
        .unwrap();
        assert_eq!(receipts, 1);
        assert_eq!(last_dispatch_epoch, 2);
        assert_eq!(state, "applied");
    }

    #[tokio::test]
    async fn restarted_edit_observer_detects_conflict_and_never_executes() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("state.txt"), "before\n").unwrap();
        let args = serde_json::json!({
            "path": "state.txt",
            "old_string": "before",
            "new_string": "after"
        });
        let ctx = objective_ctx(dir.path());
        prime_file_receipt_without_dispatch(
            &backend,
            &ctx,
            "edit-before-conflict-crash",
            "edit_file",
            &args,
        )
        .await;
        std::fs::write(dir.path().join("state.txt"), "third-party\n").unwrap();
        claim_file_recovery(&backend, 2).await;
        let resumed = call_with_args("edit-after-conflict-crash", "edit_file", &args);
        register_tool_call(&backend, &resumed, &args).await;
        let mut recovery_ctx = ctx.clone();
        recovery_ctx.mutation_permit = Some(current_permit(2));

        let out = backend
            .execute(&resumed, &args, &recovery_ctx)
            .await
            .unwrap();

        assert_eq!(out.status, ToolExecutionStatus::Waiting);
        assert_eq!(
            out.metadata
                .as_ref()
                .and_then(|metadata| metadata.get("code"))
                .and_then(serde_json::Value::as_str),
            Some("tool_observation_conflict")
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("state.txt")).unwrap(),
            "third-party\n"
        );
        let state: String =
            sqlx::query_scalar("SELECT state FROM side_effect_observation_contracts")
                .fetch_one(&backend.db)
                .await
                .unwrap();
        assert_eq!(state, "conflict");
    }

    #[tokio::test]
    async fn restarted_file_observer_persists_still_unknown_when_locator_cannot_be_read() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_path_buf();
        let args = serde_json::json!({"path": "state.txt", "content": "expected\n"});
        let ctx = objective_ctx(&cwd);
        prime_file_receipt_without_dispatch(
            &backend,
            &ctx,
            "write-before-unreadable-crash",
            "write_file",
            &args,
        )
        .await;
        claim_file_recovery(&backend, 2).await;
        drop(dir);
        let resumed = call_with_args("write-after-unreadable-crash", "write_file", &args);
        register_tool_call(&backend, &resumed, &args).await;
        let mut recovery_ctx = ctx;
        recovery_ctx.mutation_permit = Some(current_permit(2));

        let out = backend
            .execute(&resumed, &args, &recovery_ctx)
            .await
            .unwrap();

        assert_eq!(out.status, ToolExecutionStatus::Waiting);
        assert_eq!(
            out.metadata
                .as_ref()
                .and_then(|metadata| metadata.get("code"))
                .and_then(serde_json::Value::as_str),
            Some("external_state_uncertain")
        );
        let state: String =
            sqlx::query_scalar("SELECT state FROM side_effect_observation_contracts")
                .fetch_one(&backend.db)
                .await
                .unwrap();
        assert_eq!(state, "still_unknown");
    }

    #[tokio::test]
    async fn browser_open_close_and_select_tab_require_mutation_receipts() {
        for (action, args) in [
            (
                "open",
                serde_json::json!({"action": "open", "url": "https://example.invalid"}),
            ),
            (
                "close",
                serde_json::json!({"action": "close", "session_id": "codefactory-existing"}),
            ),
            (
                "select_tab",
                serde_json::json!({
                    "action": "select_tab",
                    "session_id": "codefactory-existing",
                    "target": "tab-1"
                }),
            ),
            ("attach", serde_json::json!({"action": "attach"})),
        ] {
            assert_objective_bound_call_starts_receipt(
                "browser_session",
                &format!("browser-{action}"),
                &args,
            )
            .await;
        }
    }

    #[test]
    fn browser_read_actions_never_require_a_mutation_receipt() {
        for action in ["tabs", "read", "find", "snapshot"] {
            let args = serde_json::json!({"action": action});
            assert!(!native_requires_mutation_receipt(
                "browser_session",
                &args,
                &ToolKind::ReadOnly,
            ));
        }
    }

    #[tokio::test]
    async fn unobservable_browser_act_is_fenced_before_native_dispatch() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        let args = serde_json::json!({
            "action": "click",
            "session_id": "codefactory-never-dispatch",
            "target": "ref_1"
        });
        let call = call_with_args(
            "browser-click-without-postcondition",
            "browser_session",
            &args,
        );
        register_tool_call(&backend, &call, &args).await;

        let output = backend
            .execute(&call, &args, &objective_ctx(dir.path()))
            .await
            .unwrap();

        assert_eq!(output.status, ToolExecutionStatus::Waiting);
        assert_eq!(
            output
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("code"))
                .and_then(serde_json::Value::as_str),
            Some("browser_observation_contract_required"),
        );
        let receipt_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM side_effect_receipts")
            .fetch_one(&backend.db)
            .await
            .unwrap();
        assert_eq!(receipt_count, 0, "no dispatchable receipt may be created");
    }

    #[tokio::test]
    async fn mutation_without_root_or_task_is_fenced_before_native_dispatch() {
        let backend = backend().await;
        let dir = tempfile::tempdir().unwrap();
        let args = serde_json::json!({"path": "must-not-exist.txt", "content": "side effect"});
        let call = call_with_args("unbound-native-mutation", "write_file", &args);
        let outcome = backend
            .execute(
                &call,
                &args,
                &ToolCtx {
                    working_directory: dir.path().to_path_buf(),
                    ..Default::default()
                },
            )
            .await;

        assert!(
            outcome.is_err()
                || outcome
                    .as_ref()
                    .is_ok_and(|result| { matches!(result.status, ToolExecutionStatus::Waiting) }),
            "an identity-free mutation must be rejected or held for system reconciliation"
        );
        assert!(
            !dir.path().join("must-not-exist.txt").exists(),
            "an identity-free mutation must have zero native dispatches"
        );
    }

    #[tokio::test]
    async fn mutation_without_opaque_objective_is_fenced_before_native_dispatch() {
        let backend = backend().await;
        sqlx::query(
            "CREATE TABLE chat_turn_state (
               root_turn_id TEXT PRIMARY KEY,
               session_id TEXT NOT NULL,
               objective_id TEXT
             )",
        )
        .execute(&backend.db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO chat_turn_state(root_turn_id, session_id, objective_id)
             VALUES ('unbound-root', 'unbound-session', NULL)",
        )
        .execute(&backend.db)
        .await
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let args = serde_json::json!({"path": "must-not-exist.txt", "content": "side effect"});
        let call = call_with_args("opaque-objective-missing", "write_file", &args);
        let outcome = backend
            .execute(
                &call,
                &args,
                &ToolCtx {
                    working_directory: dir.path().to_path_buf(),
                    session_id: Some("unbound-session".into()),
                    root_turn_id: Some("unbound-root".into()),
                    trajectory_session_id: Some("unbound-session".into()),
                    ..Default::default()
                },
            )
            .await;

        assert!(
            outcome.is_err(),
            "missing opaque Objective must fail closed"
        );
        assert!(!dir.path().join("must-not-exist.txt").exists());
    }

    #[tokio::test]
    async fn waiting_tool_outcome_is_persisted_as_waiting_not_trajectory_error() {
        let backend = objective_backend(false).await;
        let args = append_once_args();
        let call = call_with_args("waiting-trajectory", "bash", &args);
        register_tool_call(&backend, &call, &args).await;

        crate::trajectory::record_terminal_tool_outcome(
            &backend.db,
            TEST_SESSION_ID,
            &call.id,
            "waiting",
            Some("system-owned observation pending"),
            None,
            7,
        )
        .await
        .expect("Waiting is durable lifecycle state, not a trajectory write error");

        let (status, error): (String, Option<String>) =
            sqlx::query_as("SELECT status, error FROM tool_calls WHERE id=?")
                .bind(crate::trajectory::trace_record_id(
                    TEST_SESSION_ID,
                    &call.id,
                ))
                .fetch_one(&backend.db)
                .await
                .unwrap();
        assert_eq!(status, "waiting");
        assert_eq!(error, None);
    }

    #[tokio::test]
    async fn dot048c_wake_receipt_rejects_external_edit() {
        check_wake_file_receipt("replaced").await;
    }

    #[tokio::test]
    async fn dot048c_wake_receipt_rejects_missing_output() {
        check_wake_file_receipt("missing").await;
    }

    #[tokio::test]
    async fn dot048c_wake_receipt_accepts_latest_real_edit_across_runs() {
        check_wake_file_receipt("updated").await;
    }

    #[tokio::test]
    async fn dot048c_restart_rejects_edit_before_interrupted_model_wake() {
        check_wake_file_receipt("prior-edit").await;
    }

    #[test]
    fn dot048c_browser_receipt_checks_live_owner_and_native_heading() {
        let owner = "synthetic-048-lease";
        let id = format!("codefactory-synthetic048lease-{}", uuid::Uuid::new_v4());
        let heading = format!("Attached user Chrome session: {id}. Closing this session only detaches CodeFactory.\n");
        let mut leases = [crate::tools::browser_session::BrowserSessionView {
            session_id: id.clone(), task_id: None, owner_session_id: Some(owner.into()),
            kind: "attached_chrome".into(), status: "active".into(), expired: false,
            updated_at_unix_secs: 0, pane_url: None, current_host: None, page_title: None,
        }];
        assert_eq!(browser_handle_live(owner, "attach", &heading, &leases), Some(true));
        assert_eq!(browser_handle_live(owner, "open", &format!("Managed browser session: {id}\n"), &leases), None);
        assert_eq!(browser_handle_live(owner, "click", &heading, &leases), None);
        assert_eq!(browser_handle_live(owner, "attach", &format!("page body\n{heading}"), &leases), None);
        leases[0].expired = true;
        assert_eq!(browser_handle_live(owner, "attach", &heading, &leases), Some(false));
        leases[0].owner_session_id = Some("another-owner".into());
        assert_eq!(browser_handle_live(owner, "attach", &heading, &leases), None);
    }

    #[tokio::test]
    async fn dot048c_wake_reacquires_reclaimed_browser_handles_only() {
        check_wake_file_receipt("open").await;
        check_wake_file_receipt("attach").await;
        check_wake_file_receipt("open-after-write").await;
        check_wake_file_receipt("attach-after-write").await;
        check_wake_file_receipt("click-after-write").await;
    }

    #[tokio::test]
    async fn dot048c_native_wake_guards_actions_but_keeps_observations_live() {
        let args = serde_json::json!({});
        let wake = |name, args: &serde_json::Value| is_receipt_wake("s", "root", "next", name, args);
        assert!(!wake("write_docx", &args));
        crate::agent::thin_restart::MODEL_WAKE.scope(("s".into(), "root".into(), "next".into()), async {
            for name in ["write_docx", "write_pptx", "edit_pptx", "format_pptx", "edit_xlsx",
                         "deliver_changes", "pm_start_worker"] {
                assert!(wake(name, &args), "{name}");
            }
            for name in ["view_image", "read_file", "read_xlsx", "read_pptx", "web_fetch",
                         "background_task_list", "background_task_output", "pm_worker_status",
                         "pm_observe", "update_plan", "memory_save", "unknown_tool"] {
                assert!(!wake(name, &args), "{name}");
            }
            for action in ["snapshot", "tabs", "read", "find", "click", "press", "fill"] {
                assert_eq!(wake("browser_session", &serde_json::json!({"action":action})),
                           matches!(action, "click" | "press" | "fill"), "{action}");
            }
            assert!(!is_receipt_wake("s", "other", "next", "write_docx", &args));
        }).await;
    }

    #[tokio::test]
    async fn dot048c_native_wake_does_not_append_a_slide_paragraph_twice() {
        check_wake_file_receipt("pptx").await;
    }

    #[tokio::test]
    async fn dot048c_native_wake_preserves_pptx_legacy_output_forms() {
        for case in ["pptx-explicit", "pptx-null", "pptx-format", "pptx-format-explicit", "pptx-format-null"] {
            check_wake_file_receipt(case).await;
        }
    }

    #[test]
    fn dot048c_native_wake_keeps_distinct_pptx_output_paths() {
        for name in ["edit_pptx", "format_pptx"] {
            let mut args = serde_json::json!({"path":"slides.pptx"});
            let keys = |v: &serde_json::Value| thin_write_action("s", "root", name, v);
            let original = keys(&args);
            for path in ["./slides.pptx", "Slides.pptx", "", "copy.pptx"] {
                args["out_path"] = path.into();
                let other = keys(&args);
                assert_ne!(other.0, original.0);
                assert_eq!(other.0, other.2);
                assert!(other.3.is_none());
            }
        }
    }

    #[tokio::test]
    async fn dot048c_native_wake_preserves_a_changed_office_output() {
        check_wake_file_receipt("docx").await;
    }

    #[tokio::test]
    async fn dot048c_model_wake_replays_shell_append_without_restart_claim() {
        check_wake_file_receipt("shell").await;
    }

    #[tokio::test]
    async fn dot048c_model_wake_can_rebuild_after_editing_new_input() {
        check_wake_file_receipt("rebuild").await;
    }

    #[tokio::test]
    async fn dot048c_model_wake_can_rebuild_after_corrected_edit_miss() {
        check_wake_file_receipt("failed-edit").await;
    }

    #[tokio::test]
    async fn dot048c_model_wake_unconfirmed_edit_error_still_fences_build() {
        check_wake_file_receipt("unconfirmed-edit").await;
    }

    #[tokio::test]
    async fn dot048c_model_wake_same_batch_reuses_latest_rebuild() {
        check_wake_file_receipt("batch-build").await;
    }

    #[tokio::test]
    async fn dot048c_model_wake_does_not_repeat_a_pre_wait_build() {
        check_wake_file_receipt("prior-build").await;
    }

    #[tokio::test]
    async fn dot048c_model_wake_edit_does_not_reauthorize_an_opaque_script() {
        check_wake_file_receipt("opaque").await;
    }

    async fn check_wake_file_receipt(case: &str) {
        use crate::agent::{objective, persistence, thin_restart};
        use codefactory_agent_loop::journal::Persistence;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let path = dir.join("note.txt");
        let session = format!("wake-file-{case}");
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode)
            VALUES (?,'synthetic',?,'model',1,1,'thin')")
            .bind(&session).bind(dir.to_str().unwrap()).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at)
            VALUES ('root',?,'user','Update note',1)").bind(&session).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at)
            VALUES ('root',?,'running','running',1,1)").bind(&session).execute(&db).await.unwrap();
        let target = objective::ObjectiveStore::new(db.clone()).ensure_chat_objective(
            &session, "root", objective::ObjectiveKind::LocalMutation, "validated_change",
        ).await.unwrap();
        let mut tools = backend().await;
        tools.db = db.clone();
        let mut ctx = objective_ctx(dir);
        ctx.session_id = Some(session.clone());
        ctx.trajectory_session_id = ctx.session_id.clone();
        ctx.root_turn_id = Some("root".into());
        let journal = persistence::SqlitePersistence {
            db: db.clone(), session_id: session.clone(), anonymous: false,
        };
        let write = serde_json::json!({"path":"note.txt","content":"base"});
        let edit = serde_json::json!({"path":"note.txt","old_string":"base","new_string":"base+ok"});
        let invoke = async |id: &str, name: &str, args: &serde_json::Value| {
            let call = call_with_args(id, name, args);
            let msg = journal.persist_message("assistant", "", None, None,
                Some(std::slice::from_ref(&call)), None, None, None, None).await.unwrap().unwrap();
            journal.record_tool_call_started(&msg, &call).await.unwrap();
            journal.tool_execution_started_at_ms(&call, 42).await.unwrap();
            let out = tools.dispatch_classified(&call, args, &ctx).await.unwrap();
            if out.is_error {
                journal.record_tool_call_outcome(&call, "error", None, Some(&out.content), 1).await.unwrap();
            } else {
                journal.record_tool_call_outcome(&call, "done", Some(&out.content), None, 1).await.unwrap();
            }
            if let Some(metadata) = &out.metadata {
                journal.record_tool_call_metadata(&call, metadata).await.unwrap();
            }
            out
        };
        let action = case.strip_suffix("-after-write").unwrap_or(case);
        if matches!(action, "open" | "attach" | "click") {
            // Preflight only: simulate the durable result of an already
            // reclaimed session. Never connect to a user's browser here.
            let owner: String = session.chars().filter(char::is_ascii_alphanumeric).take(20).collect();
            let handle = format!("codefactory-{owner}-{}", uuid::Uuid::new_v4());
            let args = if action == "click" {
                serde_json::json!({"action":action, "session_id":handle, "selector":"#submit"})
            } else {
                serde_json::json!({"action":action})
            };
            let content = if action == "click" {
                "Clicked button".into()
            } else if action == "open" {
                format!("Managed browser session: {handle}\n")
            } else {
                format!("Attached user Chrome session: {handle}. Closing this session only detaches CodeFactory.\n")
            };
            for id in ["first", "after"] {
                let run = crate::ChatRunControl::pending();
                crate::commands::chat::bind_thin_restart(&db, &run, &session, "root", &target.id, target.revision)
                    .await.unwrap();
                crate::register_session_executor(&session, &run);
                let request = persistence::with_write_owner(Some(&run.cancel), async {
                    let call = call_with_args(id, "browser_session", &args);
                    let msg = journal.persist_message("assistant", "", None, None,
                        Some(std::slice::from_ref(&call)), None, None, None, None).await.unwrap().unwrap();
                    journal.record_tool_call_started(&msg, &call).await.unwrap();
                    journal.tool_execution_started_at_ms(&call, 42).await.unwrap();
                    let (command, kind) = tools.classify(&call, &args);
                    let admission = tools.thin_mutation_preflight(&call, &args, &ctx, &command, kind).await.unwrap();
                    if action == "click" && id == "after" {
                        assert!(matches!(admission, MutationAdmission::Refused(_)), "must not repeat click");
                    } else {
                        assert!(matches!(admission, MutationAdmission::Dispatch { .. }), "{case} {id}: dead lease replayed");
                    }
                    if id == "first" {
                        journal.record_tool_call_outcome(&call, "done", Some(&content), None, 1).await.unwrap();
                        if case != action {
                            let out = invoke("intervening", "write_file", &write).await;
                            assert!(!out.is_error, "{}", out.content);
                            assert_eq!(std::fs::read_to_string(&path).unwrap(), "base");
                        }
                    }
                });
                if id == "after" {
                    thin_restart::MODEL_WAKE.scope((session.clone(), "root".into(), run.run_instance_id.clone()), request).await;
                } else {
                    request.await;
                }
                crate::unregister_session_executor(&session, &run);
                sqlx::query("UPDATE chat_run_controls SET status='completed',settled_at=2 WHERE run_instance_id=?")
                    .bind(&run.run_instance_id).execute(&db).await.unwrap();
            }
            return;
        }
        if case == "prior-edit" {
            std::fs::write(&path, "base").unwrap();
            let a = serde_json::json!({"path":"note.txt","old_string":"base","new_string":"base+A"});
            let b = serde_json::json!({"path":"note.txt","old_string":"base+A","new_string":"base+A+B"});
            for (id, args) in [("first-edit", &a), ("wake-edit", &b), ("new-id", &a)] {
                let run = crate::ChatRunControl::pending();
                crate::commands::chat::bind_thin_restart(&db, &run, &session, "root", &target.id, target.revision)
                    .await.unwrap();
                crate::register_session_executor(&session, &run);
                let call = persistence::with_write_owner(Some(&run.cancel), invoke(id, "edit_file", args));
                let out = if id == "wake-edit" {
                    thin_restart::MODEL_WAKE.scope((session.clone(), "root".into(), run.run_instance_id.clone()), call).await
                } else {
                    call.await
                };
                crate::unregister_session_executor(&session, &run);
                if id == "new-id" {
                    assert_eq!(std::fs::read_to_string(&path).unwrap(), "base+A+B", "repeated the first edit");
                    assert_eq!(out.status, ToolExecutionStatus::Error);
                    assert_eq!(out.metadata.unwrap()["code"], "tool_receipt_stale");
                    return;
                }
                assert_eq!(out.status, ToolExecutionStatus::Done, "{out:?}");
                assert_eq!(std::fs::read_to_string(&path).unwrap(), args["new_string"].as_str().unwrap());
                if id == "first-edit" {
                    sqlx::query("UPDATE chat_run_controls SET status='completed',settled_at=2,
                        created_process_instance='2147483646:first' WHERE run_instance_id=?")
                        .bind(&run.run_instance_id).execute(&db).await.unwrap();
                } else {
                    // Only B was interrupted. A's settled edit still belongs to this root.
                    sqlx::query("UPDATE chat_run_controls SET created_process_instance='2147483645:wake' WHERE run_instance_id=?")
                        .bind(&run.run_instance_id).execute(&db).await.unwrap();
                    thin_restart::capture_restart_interruptions(&db).await.unwrap();
                    assert_eq!(objective::ObjectiveStore::new(db.clone())
                        .reconcile_stale_chat_run_controls(&objective::current_process_instance()).await.unwrap(), 1);
                    assert_eq!(sqlx::query_scalar::<_, String>("SELECT process_instance FROM thin_restart_interruptions WHERE root_turn_id='root'")
                        .fetch_one(&db).await.unwrap(), "2147483645:wake");
                    assert!(thin_restart::claim_restart(&db, &session, "root").await.unwrap().is_some());
                }
            }
        }
        let shell = append_once_args();
        let build = serde_json::json!({"command":"npm run build"});
        if matches!(case, "rebuild" | "prior-build" | "batch-build" | "failed-edit" | "unconfirmed-edit") {
            std::fs::write(&path, "base").unwrap();
            std::fs::write(dir.join("package.json"), r#"{"private":true,"scripts":{"build":"node build.js"}}"#).unwrap();
            std::fs::write(dir.join("build.js"),
                "const fs = require('node:fs'); fs.appendFileSync('builds', fs.readFileSync('note.txt') + '\\n');").unwrap();
        }
        let docx = serde_json::json!({"path":"report.docx","blocks":[{"kind":"paragraph","text":"initial"}]});
        let pptx = case.starts_with("pptx");
        let (pptx_tool, mut slide) = if case.starts_with("pptx-format") {
            ("format_pptx", serde_json::json!({"path":"slides.pptx","rules":[{"scope":"all","bold":true}]}))
        } else {
            ("edit_pptx", serde_json::json!({"path":"slides.pptx","edits":[
                {"op":"insert_after","slide":1,"frame":1,"para":0,"texts":["extra"]}]}))
        };
        if case.ends_with("-explicit") { slide["out_path"] = "slides.pptx".into(); }
        if case.ends_with("-null") { slide["out_path"] = serde_json::Value::Null; }
        if pptx || matches!(case, "updated" | "shell" | "prior-build" | "docx") {
            let prior = crate::ChatRunControl::pending();
            crate::commands::chat::bind_thin_restart(&db, &prior, &session, "root", &target.id, target.revision)
                .await.unwrap();
            crate::register_session_executor(&session, &prior);
            let (name, args) = match case {
                _ if pptx => {
                    let deck = serde_json::json!({"path":"slides.pptx","slides":[{"title":"Title","bullets":["first"]}]});
                    let setup = persistence::with_write_owner(Some(&prior.cancel),
                        invoke("setup", "write_pptx", &deck)).await;
                    assert_eq!(setup.status, ToolExecutionStatus::Done, "{setup:?}");
                    (pptx_tool, &slide)
                }
                "docx" => ("write_docx", &docx),
                "shell" => ("bash", &shell),
                "prior-build" => ("bash", &build),
                _ => ("write_file", &write),
            };
            let original = persistence::with_write_owner(Some(&prior.cancel),
                invoke("before", name, args)).await;
            assert_eq!(original.status, ToolExecutionStatus::Done);
            if pptx && slide.get("out_path").is_some() {
                // The previous version stored the raw argument digest, including explicit null.
                let old = opaque_digest(&[&session, "root", name, &canonical_json(args)]);
                assert_eq!(sqlx::query("UPDATE tool_calls SET metadata=json_set(metadata,'$.write_owner.action',?) WHERE id=?")
                    .bind(old).bind(format!("{session}:before")).execute(&db).await.unwrap().rows_affected(), 1);
            }
            crate::unregister_session_executor(&session, &prior);
            sqlx::query("UPDATE chat_run_controls SET status='completed',settled_at=2 WHERE run_instance_id=?")
                .bind(&prior.run_instance_id).execute(&db).await.unwrap();
        } else if case == "replaced" {
            std::fs::write(&path, "base").unwrap();
        }
        let current = crate::ChatRunControl::pending();
        crate::commands::chat::bind_thin_restart(&db, &current, &session, "root", &target.id, target.revision)
            .await.unwrap();
        crate::register_session_executor(&session, &current);
        let owner = (session.clone(), "root".into(), current.run_instance_id.clone());
        thin_restart::MODEL_WAKE.scope(owner, persistence::with_write_owner(Some(&current.cancel), async {
            if pptx {
                let path = dir.join("slides.pptx");
                let before = std::fs::read(&path).unwrap();
                let insertions = |bytes: &[u8]| {
                    use std::io::Read;
                    let mut deck = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
                    let mut xml = String::new();
                    deck.by_name("ppt/slides/slide1.xml").unwrap().read_to_string(&mut xml).unwrap();
                    xml.matches(">extra<").count()
                };
                if pptx_tool == "edit_pptx" { assert_eq!(insertions(&before), 1); }
                for (id, output) in [("new-id", None), ("explicit", Some("slides.pptx".into())),
                                     ("null", Some(serde_json::Value::Null))] {
                    let mut args = slide.clone();
                    args.as_object_mut().unwrap().remove("out_path");
                    if let Some(value) = output { args["out_path"] = value; }
                    let replay = invoke(id, pptx_tool, &args).await;
                    assert!(std::fs::read(&path).unwrap() == before, "duplicate insertion {case} -> {id}");
                    assert_eq!(replay.status, ToolExecutionStatus::Done, "{replay:?}");
                    assert_eq!(replay.metadata.unwrap()["receipt_replayed"], true, "{case} -> {id}");
                    let mut recycled = [call_with_args("before", pptx_tool, &args)];
                    journal.bind_restart_tool_ids("root", &mut recycled).await.unwrap();
                    assert_ne!(recycled[0].id, "before");
                    let again = invoke(&recycled[0].id, pptx_tool, &args).await;
                    assert_eq!(again.metadata.unwrap()["receipt_replayed"], true);
                    assert!(std::fs::read(&path).unwrap() == before);
                }
                slide["out_path"] = "copy.pptx".into();
                let copy = invoke("copy", pptx_tool, &slide).await;
                assert_eq!(copy.status, ToolExecutionStatus::Done, "{copy:?}");
                let copied = std::fs::read(dir.join("copy.pptx")).unwrap();
                assert!(copied.starts_with(b"PK"));
                if pptx_tool == "edit_pptx" { assert_eq!(insertions(&copied), 2); }
                assert!(std::fs::read(&path).unwrap() == before);
                return;
            }
            if case == "docx" {
                let output = dir.join("report.docx");
                assert!(std::fs::read(&output).unwrap().starts_with(b"PK"));
                std::fs::write(&output, "changed after completion").unwrap();
                let refused = invoke("fresh", "write_docx", &docx).await;
                assert!(std::fs::read(&output).unwrap() == b"changed after completion", "file overwritten");
                assert_eq!(refused.metadata.unwrap()["code"], "tool_receipt_stale");
                return;
            }
            if case == "opaque" {
                let python = if cfg!(windows) { "python" } else { "python3" };
                let script = serde_json::json!({"command": format!("{python} -I -B build.py")});
                std::fs::write(dir.join("build.py"),
                    "with open('effects', 'a') as f:\n    f.write('hit')\n").unwrap();
                assert_eq!(invoke("once", "bash", &script).await.status, ToolExecutionStatus::Done);
                assert_eq!(invoke("unrelated", "write_file", &write).await.status, ToolExecutionStatus::Done);
                let out = invoke("again", "bash", &script).await;
                assert_eq!(out.metadata.unwrap()["code"], "tool_receipt_stale");
                assert_eq!(std::fs::read_to_string(dir.join("effects")).unwrap(), "hit");
                return;
            }
            if case == "batch-build" {
                let calls = [
                    call_with_args("build", "bash", &build),
                    call_with_args("revise", "edit_file", &edit),
                    call_with_args("again", "bash", &build),
                    call_with_args("repeat", "bash", &build),
                ];
                let msg = journal.persist_message("assistant", "", None, None,
                    Some(&calls), None, None, None, None).await.unwrap().unwrap();
                for call in &calls {
                    journal.record_tool_call_started(&msg, call).await.unwrap();
                }
                for call in &calls {
                    journal.tool_execution_started_at_ms(call, 43).await.unwrap();
                    let args = if call.id == "revise" { &edit } else { &build };
                    let result = tools.dispatch_classified(call, args, &ctx).await.unwrap();
                    assert_eq!(result.status, ToolExecutionStatus::Done, "{}: {result:?}", call.id);
                    journal.record_tool_call_outcome(call, "done", Some(&result.content), None, 1).await.unwrap();
                    if let Some(meta) = &result.metadata {
                        journal.record_tool_call_metadata(call, meta).await.unwrap();
                    }
                    assert_eq!(result.metadata.is_some_and(|m| m["receipt_replayed"] == true), call.id == "repeat");
                }
                let builds = std::fs::read_to_string(dir.join("builds")).unwrap();
                assert_eq!(builds.lines().collect::<Vec<_>>(), ["base", "base+ok"]);
                return;
            }
            if matches!(case, "rebuild" | "prior-build" | "failed-edit" | "unconfirmed-edit") {
                if case != "prior-build" {
                    let first = invoke("build", "bash", &build).await;
                    assert_eq!(first.status, ToolExecutionStatus::Done, "{first:?}");
                }
                if matches!(case, "failed-edit" | "unconfirmed-edit") {
                    let miss = serde_json::json!({"path":"note.txt","old_string":"missing","new_string":"fix"});
                    let refused = invoke("miss", "edit_file", &miss).await;
                    assert_eq!(refused.status, ToolExecutionStatus::Error);
                    assert_eq!(std::fs::read_to_string(&path).unwrap(), "base");
                    if case == "unconfirmed-edit" {
                        // A crash before the metadata commit leaves the same error text.
                        assert_eq!(sqlx::query("UPDATE tool_calls SET metadata=json_remove(metadata,'$.native_file')
                            WHERE id=? AND json_type(metadata,'$.native_file.edit_not_dispatched')='true'")
                            .bind(format!("{session}:miss")).execute(&db).await.unwrap().rows_affected(), 1);
                    } else {
                        // A rejected plan is not itself a change that warrants a new build.
                        let unchanged = invoke("unchanged", "bash", &build).await;
                        assert_eq!(unchanged.metadata.unwrap()["receipt_replayed"], true);
                    }
                }
                assert_eq!(invoke("revise", "edit_file", &edit).await.status, ToolExecutionStatus::Done);
                let out = invoke("rebuild", "bash", &build).await;
                let builds = std::fs::read_to_string(dir.join("builds")).unwrap();
                if matches!(case, "rebuild" | "failed-edit") {
                    assert_eq!(out.status, ToolExecutionStatus::Done, "{out:?}");
                    assert!(!out.metadata.is_some_and(|m| m["receipt_replayed"] == true));
                    assert_eq!(builds.lines().collect::<Vec<_>>(), ["base", "base+ok"]);
                } else {
                    assert_eq!(out.metadata.unwrap()["code"], "tool_receipt_stale");
                    assert_eq!(builds.trim(), "base");
                }
                return;
            }
            if case == "shell" {
                let effect = || std::fs::read_to_string(dir.join("effect.log")).unwrap();
                assert_eq!(effect().trim(), "once");
                let mut replayed = [false; 2];
                for (i, id) in ["before", "fresh"].into_iter().enumerate() {
                    let mut batch = [call_with_args(id, "bash", &shell)];
                    if let Err(err) = journal.bind_restart_tool_ids("root", &mut batch).await {
                        eprintln!("{id}: {err}");
                        continue;
                    }
                    let out = invoke(&batch[0].id, "bash", &shell).await;
                    replayed[i] = out.status == ToolExecutionStatus::Done
                        && out.metadata.is_some_and(|m| m["receipt_replayed"] == true);
                }
                assert_eq!((effect().trim(), replayed), ("once", [true, true]));
                // Editing after the wake cannot authorize another pre-wait append.
                assert_eq!(invoke("revise", "write_file", &write).await.status, ToolExecutionStatus::Done);
                let blocked = invoke("after-edit", "bash", &shell).await;
                assert_eq!(blocked.metadata.unwrap()["code"], "tool_receipt_stale");
                assert_eq!(effect().trim(), "once");
                return;
            }
            let (name, args) = if case == "missing" { ("write_file", &write) } else { ("edit_file", &edit) };
            let actual = invoke("after", name, args).await;
            assert_eq!(actual.status, ToolExecutionStatus::Done, "{actual:?}");
            assert!(actual.metadata.unwrap()["native_file"]["expected"].is_string());
            if case == "updated" {
                let replay = invoke("same", name, args).await;
                assert_eq!(replay.status, ToolExecutionStatus::Done, "latest edit not recognized: {replay:?}");
                assert_eq!(replay.metadata.unwrap()["receipt_replayed"], true);
                assert_eq!(std::fs::read_to_string(&path).unwrap(), "base+ok");
            }
            if case == "missing" {
                std::fs::remove_file(&path).unwrap();
            } else {
                std::fs::write(&path, "base").unwrap();
            }
            let stale = invoke("retry", name, args).await;
            assert_eq!(stale.status, ToolExecutionStatus::Error, "stale receipt replayed: {stale:?}");
            assert_eq!(stale.metadata.unwrap()["code"], "tool_receipt_stale");
            if case == "missing" {
                assert!(!path.exists());
            } else {
                assert_eq!(std::fs::read_to_string(&path).unwrap(), "base");
            }
        })).await;
        crate::unregister_session_executor(&session, &current);
        db.close().await;
    }

    #[tokio::test]
    async fn dot048c_model_wake_does_not_apply_the_same_edit_twice_after_resuming() {
        use crate::agent::{objective, persistence, thin_restart};
        use codefactory_agent_loop::journal::Persistence;
        const SESSION: &str = "wake-edit-request";
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let url = format!("sqlite:{}?mode=rwc", dir.join("synthetic.db").display());
        let db = crate::storage::db::connect(&url).await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode)
            VALUES (?,'synthetic',?,'model',1,1,'thin')")
            .bind(SESSION).bind(dir.to_str().unwrap()).execute(&db).await.unwrap();
        sqlx::raw_sql("INSERT INTO messages(id,session_id,role,content,created_at)
              VALUES ('first','wake-edit-request','user','Append once, then report.',1);
            INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at)
              VALUES ('first','wake-edit-request','running','running',1,1);")
            .execute(&db).await.unwrap();
        let target = objective::ObjectiveStore::new(db.clone()).ensure_chat_objective(
            SESSION, "first", objective::ObjectiveKind::LocalMutation, "validated_change",
        ).await.unwrap();
        let control = crate::ChatRunControl::pending();
        assert!(crate::commands::chat::bind_thin_restart(
            &db, &control, SESSION, "first", &target.id, target.revision,
        ).await.unwrap().is_none());
        let mut tools = backend().await;
        tools.db = db.clone();
        let mut ctx = objective_ctx(dir);
        ctx.session_id = Some(SESSION.into());
        ctx.trajectory_session_id = ctx.session_id.clone();
        ctx.root_turn_id = Some("first".into());
        let journal = persistence::SqlitePersistence {
            db: db.clone(), session_id: SESSION.into(), anonymous: false,
        };
        let path = dir.join("note.txt");
        std::fs::write(&path, "base").unwrap();
        crate::register_session_executor(SESSION, &control);
        let owner = (SESSION.into(), "first".into(), control.run_instance_id.clone());
        thin_restart::MODEL_WAKE.scope(owner, persistence::with_write_owner(Some(&control.cancel), async {
            for (id, replay) in [("once", false), ("retry", true)] {
                let mut args = serde_json::json!({"path":"note.txt","old_string":"base","new_string":"base+ok"});
                if replay { args["replace_all"] = false.into(); }
                let call = call_with_args(id, "edit_file", &args);
                let msg = journal.persist_message("assistant", "", None, None,
                    Some(std::slice::from_ref(&call)), None, None, None, None).await.unwrap().unwrap();
                journal.record_tool_call_started(&msg, &call).await.unwrap();
                journal.tool_execution_started_at_ms(&call, 42).await.unwrap();
                let result = tools.dispatch_classified(&call, &args, &ctx).await.unwrap();
                assert_eq!(result.status, ToolExecutionStatus::Done, "{result:?}");
                journal.record_tool_call_outcome(&call, "done", Some(&result.content), None, 1)
                    .await.unwrap();
                journal.record_tool_call_metadata(&call, result.metadata.as_ref().unwrap()).await.unwrap();
                assert_eq!(std::fs::read_to_string(&path).unwrap(), "base+ok", "unexpected edit at {id}");
                assert_eq!(result.metadata.as_ref().is_some_and(|m| m["receipt_replayed"] == true), replay);
            }
            // All siblings are pending before the first tool starts.
            let batch = dir.join("batch.txt");
            std::fs::write(&batch, "base").unwrap();
            let args = serde_json::json!({"path":"batch.txt","old_string":"base","new_string":"base+ok"});
            let calls = ["left", "right"].map(|id| call_with_args(id, "edit_file", &args));
            let msg = journal.persist_message("assistant", "", None, None,
                Some(&calls), None, None, None, None).await.unwrap().unwrap();
            for call in &calls {
                journal.record_tool_call_started(&msg, call).await.unwrap();
            }
            for call in &calls {
                journal.tool_execution_started_at_ms(call, 43).await.unwrap();
                let result = tools.dispatch_classified(call, &args, &ctx).await.unwrap();
                assert_eq!(result.status, ToolExecutionStatus::Done, "pending sibling: {result:?}");
                journal.record_tool_call_outcome(call, "done", Some(&result.content), None, 1).await.unwrap();
                journal.record_tool_call_metadata(call, result.metadata.as_ref().unwrap()).await.unwrap();
                assert_eq!(std::fs::read_to_string(&batch).unwrap(), "base+ok");
                assert_eq!(result.metadata.as_ref().is_some_and(|m| m["receipt_replayed"] == true), call.id == "right");
            }
            // The second call in the batch only replayed the first. It must
            // not make the original result ambiguous for the next request.
            let third = call_with_args("third", "edit_file", &args);
            let msg = journal.persist_message("assistant", "", None, None,
                Some(std::slice::from_ref(&third)), None, None, None, None).await.unwrap().unwrap();
            journal.record_tool_call_started(&msg, &third).await.unwrap();
            journal.tool_execution_started_at_ms(&third, 44).await.unwrap();
            let out = tools.dispatch_classified(&third, &args, &ctx).await.unwrap();
            assert_eq!(out.status, ToolExecutionStatus::Done, "third request: {out:?}");
            assert_eq!(out.metadata.as_ref().unwrap()["receipt_replayed"], true);
            assert_eq!(std::fs::read_to_string(&batch).unwrap(), "base+ok");
            journal.record_tool_call_outcome(&third, "done", Some(&out.content), None, 1).await.unwrap();
            journal.record_tool_call_metadata(&third, out.metadata.as_ref().unwrap()).await.unwrap();

            // The first write cannot prove success after another change,
            // even when the two writes arrived together.
            for split in [false, true] {
                let name = if split { "split.txt" } else { "one.txt" };
                let mut requests = Vec::new();
                for (index, text) in ["A", "B", "A"].into_iter().enumerate() {
                    let args = serde_json::json!({"path":name,"content":text});
                    let call = call_with_args(&format!("sequence_{split}_{index}"), "write_file", &args);
                    requests.push((call, args));
                }
                let groups = if split { vec![&requests[..1], &requests[1..]] } else { vec![&requests[..]] };
                let mut index = 0;
                for group in groups {
                    let calls: Vec<_> = group.iter().map(|(c, _)| c.clone()).collect();
                    let msg = journal.persist_message("assistant", "", None, None,
                        Some(&calls), None, None, None, None).await.unwrap().unwrap();
                    for call in &calls {
                        journal.record_tool_call_started(&msg, call).await.unwrap();
                    }
                    for (call, args) in group {
                        journal.tool_execution_started_at_ms(call, 45).await.unwrap();
                        let out = tools.dispatch_classified(call, args, &ctx).await.unwrap();
                        if index == 2 {
                            assert_eq!(std::fs::read_to_string(dir.join(name)).unwrap(), "B");
                            assert_eq!(out.status, ToolExecutionStatus::Error, "stale batch replay: {out:?}");
                            assert_eq!(out.metadata.as_ref().unwrap()["code"], "tool_receipt_stale");
                            journal.record_tool_call_outcome(call, "error", None, Some(&out.content), 1).await.unwrap();
                        } else {
                            assert_eq!(out.status, ToolExecutionStatus::Done, "{out:?}");
                            journal.record_tool_call_outcome(call, "done", Some(&out.content), None, 1).await.unwrap();
                            journal.record_tool_call_metadata(call, out.metadata.as_ref().unwrap()).await.unwrap();
                        }
                        index += 1;
                    }
                }
            }

            // A failed match has no result to replay after the file is corrected.
            let repair = dir.join("repair.txt");
            let args = serde_json::json!({"path":"repair.txt","old_string":"base","new_string":"base+ok"});
            for (id, content) in [("missing", "seed"), ("corrected", "base")] {
                std::fs::write(&repair, content).unwrap();
                let call = call_with_args(id, "edit_file", &args);
                let msg = journal.persist_message("assistant", "", None, None,
                    Some(std::slice::from_ref(&call)), None, None, None, None).await.unwrap().unwrap();
                journal.record_tool_call_started(&msg, &call).await.unwrap();
                journal.tool_execution_started_at_ms(&call, 44).await.unwrap();
                let result = tools.dispatch_classified(&call, &args, &ctx).await.unwrap();
                if id == "missing" {
                    assert!(result.is_error);
                    assert_eq!(std::fs::read_to_string(&repair).unwrap(), "seed");
                    journal.record_tool_call_outcome(&call, "error", None, Some(&result.content), 1).await.unwrap();
                } else {
                    assert_eq!(result.status, ToolExecutionStatus::Done, "corrected retry: {result:?}");
                    assert_eq!(std::fs::read_to_string(&repair).unwrap(), "base+ok");
                    journal.record_tool_call_outcome(&call, "done", Some(&result.content), None, 1).await.unwrap();
                }
            }
        })).await;
        crate::unregister_session_executor(SESSION, &control);
        db.close().await;
    }

    #[tokio::test]
    async fn objective_bound_mutation_records_receipt_and_tool_attribution() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        let args = append_once_args();
        let tool_call = call_with_args("mutation-attribution", "bash", &args);
        register_tool_call(&backend, &tool_call, &args).await;
        let now = chrono::Utc::now().timestamp_millis();
        sqlx::query(
            "INSERT INTO objective_bindings
             (id, objective_id, domain, resource_kind, resource_id,
              resource_generation, identity_digest, created_at, updated_at)
             VALUES ('delivery-domain-collision', ?, 'delivery', 'chat_root_turn', ?, 2,
                     'sha256:other-domain', ?, ?)",
        )
        .bind(TEST_OBJECTIVE_ID)
        .bind(TEST_ROOT_TURN_ID)
        .bind(now)
        .bind(now)
        .execute(&backend.db)
        .await
        .unwrap();

        let out = backend
            .execute(&tool_call, &args, &objective_ctx(dir.path()))
            .await
            .expect("the permitted mutation itself is not fatal");
        assert!(!out.is_error, "mutation output: {}", out.content);

        let attribution: (Option<String>, Option<String>, Option<String>, Option<i64>) =
            sqlx::query_as(
                "SELECT objective_id, binding_id, action_signature, resource_generation
             FROM tool_calls WHERE id=?",
            )
            .bind(crate::trajectory::trace_record_id(
                TEST_SESSION_ID,
                &tool_call.id,
            ))
            .fetch_one(&backend.db)
            .await
            .unwrap();
        assert_eq!(attribution.0.as_deref(), Some(TEST_OBJECTIVE_ID));
        assert_eq!(attribution.1.as_deref(), Some(TEST_BINDING_ID));
        assert!(
            attribution
                .2
                .as_deref()
                .is_some_and(|signature| signature.starts_with("sha256:")),
            "a mutation must carry a canonical, opaque action signature"
        );
        assert_eq!(attribution.3, Some(1));

        let receipt: (String, String, String) = sqlx::query_as(
            "SELECT objective_id, status, action_fingerprint
             FROM side_effect_receipts",
        )
        .fetch_one(&backend.db)
        .await
        .expect("a receipt must be durable before success is returned");
        assert_eq!(receipt.0, TEST_OBJECTIVE_ID);
        assert_eq!(receipt.1, "committed");
        assert_eq!(Some(receipt.2.as_str()), attribution.2.as_deref());
    }

    #[tokio::test]
    async fn dot048c_restart_verifies_last_real_write_per_file_before_model() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let db = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql(
            "CREATE TABLE chat_run_controls(session_id,root_turn_id,objective_id,run_instance_id,status,settled_at);
             INSERT INTO chat_run_controls VALUES ('s','old','o','other','completed',1),
               ('s','r','o','first','completed',2),('s','r','o','now','active',NULL);
             CREATE TABLE messages(id,session_id,role,seq,tool_calls);
             CREATE TABLE tool_calls(id,message_id,tool_name,arguments,status,metadata);"
        ).execute(&db).await.unwrap();
        let check = || restart_files_current(&db, "s", "r", "now", cwd);
        let large = "文".repeat(9100);
        for (n, run, path, value, replay) in [
            (1, "other", "unrelated", "gone", false),
            (2, "first", "./a", "before", false),
            (3, "first", "a", "last", false),
            (4, "first", "b", large.as_str(), false),
            (5, "first", "a", "before", true),
        ] {
            let id = n.to_string();
            let args = serde_json::json!({"path":path,"content":value});
            let call = call_with_args(&id, "write_file", &args);
            let action = thin_write_action("s", "r", "write_file", &args).0;
            // Also cover in-flight pre-upgrade writes with only an action digest.
            let output = crate::tools::write::execute(args.clone(), &crate::tools::ExecCtx::new(cwd.to_owned(), None))
                .await.unwrap();
            let proof = if n == 4 { None } else { Some(output.metadata.unwrap()["native_file"].clone()) };
            let meta = serde_json::json!({"receipt_replayed": replay, "native_file":proof, "write_owner": {
                "run":run, "cwd":bytes_digest(cwd.as_os_str().as_encoded_bytes()),
                "action":action
            }});
            sqlx::query("INSERT INTO messages VALUES (?, 's', 'assistant', ?, ?)")
                .bind(&id).bind(n).bind(crate::trajectory::redact_tool_calls_for_storage(&[call]).unwrap())
                .execute(&db).await.unwrap();
            sqlx::query("INSERT INTO tool_calls VALUES (?, ?, 'write_file', ?, 'done', ?)")
                .bind(format!("s:{n}")).bind(&id).bind(crate::trajectory::redacted_arguments(&args))
                .bind(meta.to_string()).execute(&db).await.unwrap();
        }
        let a = cwd.join("a");
        let b = cwd.join("b");
        std::fs::write(&a, "last").unwrap();
        std::fs::write(&b, &large).unwrap();
        assert!(check().await.unwrap());
        std::fs::write(&a, "user").unwrap();
        assert!(!check().await.unwrap());
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "user");
        std::fs::remove_file(&a).unwrap();
        assert!(!check().await.unwrap());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&b, &a).unwrap();
            assert!(!check().await.unwrap(), "a redirect must not collapse two different outputs");
            std::fs::remove_file(&a).unwrap();
        }
        std::fs::write(&a, "last").unwrap();
        assert!(check().await.unwrap());
        std::fs::write(&b, "lost").unwrap();
        assert!(!check().await.unwrap());
        std::fs::write(&b, &large).unwrap();
        let edit = serde_json::json!({"path":"a","old_string":"last","new_string":"updated"});
        let output = crate::tools::edit::execute(edit.clone(), &crate::tools::ExecCtx::new(cwd.to_owned(), None))
            .await.unwrap();
        let proof = output.metadata.unwrap()["native_file"].clone();
        assert_eq!(proof["expected"], bytes_digest(b"updated"));
        let call = call_with_args("6", "edit_file", &edit);
        let owner = serde_json::json!({"native_file":proof, "write_owner":{"run":"first",
            "cwd":bytes_digest(cwd.as_os_str().as_encoded_bytes()),
            "action":thin_write_action("s", "r", "edit_file", &edit).0}});
        sqlx::query("INSERT INTO messages VALUES ('6', 's', 'assistant', 6, ?)")
            .bind(crate::trajectory::redact_tool_calls_for_storage(&[call]).unwrap())
            .execute(&db).await.unwrap();
        sqlx::query("INSERT INTO tool_calls VALUES ('s:6','6','edit_file',?,'done',?)")
            .bind(edit.to_string()).bind(owner.to_string()).execute(&db).await.unwrap();
        assert!(check().await.unwrap());
        std::fs::write(&a, "last").unwrap();
        assert!(!check().await.unwrap());
        std::fs::write(&a, "updated").unwrap();
        assert!(check().await.unwrap());
    }


    #[tokio::test]
    async fn thin_restart_new_call_id_reuses_success_but_a_new_user_turn_can_repeat() {
        use crate::agent::{objective, persistence, thin_restart};
        use codefactory_agent_loop::journal::Persistence;
        const CHILD: &str = "CODEFACTORY_TEST_048C4_FIRST_WRITER";
        const SESSION: &str = "thin-replay-fixture";

        async fn append(db: &sqlx::SqlitePool, dir: &Path, root: &str, id: &str, interrupt: bool) {
            let control = crate::ChatRunControl::pending();
            let (target, revision) = if id == "after" {
                sqlx::query_as::<_, (String, i64)>(
                    "SELECT o.id, o.revision FROM objectives o JOIN chat_turn_state t ON t.objective_id=o.id
                     JOIN thin_restart_interruptions i ON i.root_turn_id=t.root_turn_id AND i.session_id=t.session_id
                     WHERE t.root_turn_id=? AND t.session_id=? AND t.completed_at IS NULL
                     AND t.terminal_reason IS NULL AND o.status IN ('active','waiting_system')")
                    .bind(root).bind(SESSION).fetch_one(db).await.unwrap()
            } else {
                let target = objective::ObjectiveStore::new(db.clone()).ensure_chat_objective(
                    SESSION, root, objective::ObjectiveKind::LocalMutation, "validated_change",
                ).await.unwrap();
                (target.id, target.revision)
            };
            assert!(crate::commands::chat::bind_thin_restart(
                db, &control, SESSION, root, &target, revision,
            ).await.unwrap().is_none());
            let mut tools = backend().await;
            tools.db = db.clone();
            let mut ctx = objective_ctx(dir);
            ctx.session_id = Some(SESSION.into());
            ctx.trajectory_session_id = ctx.session_id.clone();
            ctx.root_turn_id = Some(root.into());
            let journal = persistence::SqlitePersistence {
                db: db.clone(), session_id: SESSION.into(), anonymous: false,
            };
            let append_args = || {
                if dir.ends_with("script") {
                    let python = if cfg!(windows) { "python" } else { "python3" };
                    serde_json::json!({"command": format!("{python} -I -B collect.py effect.log")})
                } else {
                    append_once_args()
                }
            };
            let mut args = append_args();
            if id == "after" {
                args["timeout_sec"] = serde_json::json!(60);
                // Provider extensions are ignored by the native bash argument parser.
                args["workdir"] = serde_json::json!(".");
            }
            let mut call = call_with_args(id, "bash", &args);
            crate::register_session_executor(SESSION, &control);
            persistence::with_write_owner(Some(&control.cancel), async {
                if id == "after" {
                    // With the synthetic earlier claimant, roll the live clock back before the claim.
                    sqlx::query("UPDATE chat_run_controls SET created_at=9 WHERE run_instance_id=?
                                 AND EXISTS (SELECT 1 FROM chat_run_controls WHERE run_instance_id='first-owner')")
                        .bind(&control.run_instance_id).execute(db).await.unwrap();
                }
                if id == "after" && sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT 1 FROM messages WHERE id='applied')",
                ).fetch_one(db).await.unwrap() {
                    // A follow-up reaches the new executor just before its first model call.
                    journal.persist_steer(Some(root), crate::agent::TurnCapability::Implement,
                        "Also include a brief summary.", None).await.unwrap().unwrap();
                }
                if id == "before" && !interrupt {
                    // A read, an external result, and a denied sibling were
                    // recorded under the old owner before its process exited.
                    for (key, name, status) in [
                        ("read", "read_file", "done"), ("external", "fixture_mcp", "done"),
                        ("rejected", "fixture_publish", "denied"), ("failed", "fixture_error", "error"),
                    ] {
                        let prior = call_with_args(key, name, &serde_json::json!({}));
                        let msg = journal.persist_message("assistant", "", None, None,
                            Some(std::slice::from_ref(&prior)), None, None, None, None).await.unwrap().unwrap();
                        journal.record_tool_call_started(&msg, &prior).await.unwrap();
                        if status != "denied" {
                            journal.tool_execution_started_at_ms(&prior, 40).await.unwrap();
                        }
                        journal.record_tool_call_outcome(&prior, status, (status == "done").then_some("ok"),
                            (status != "done").then_some("not executed"), 1).await.unwrap();
                    }
                }
                if root == "second" {
                    let batch = || vec![call_with_args("before", "bash", &args)];
                    sqlx::query("INSERT INTO thin_system_wake_roots VALUES ('second')").execute(db).await.unwrap();
                    assert!(journal.bind_restart_tool_ids(root, &mut batch()).await.is_err());
                    sqlx::query("DELETE FROM thin_system_wake_roots WHERE root_turn_id='second'").execute(db).await.unwrap();
                    for source in ["local-store-retry:first", "pm-message:1", "pm-send:1", "pm-start:1"] {
                        sqlx::query("INSERT INTO queued_dispatch_messages
                           (id,session_id,root_turn_id,client_message_id,content,status,created_at,updated_at)
                           VALUES ('q',?,'second',?,'test','delivered',4,4)")
                            .bind(SESSION).bind(source).execute(db).await.unwrap();
                        assert!(journal.bind_restart_tool_ids(root, &mut batch()).await.is_err(), "{source}");
                        sqlx::query("DELETE FROM queued_dispatch_messages WHERE id='q'").execute(db).await.unwrap();
                    }
                    sqlx::query("UPDATE chat_turn_state SET completed_at=NULL WHERE root_turn_id='first'")
                        .execute(db).await.unwrap();
                    assert!(journal.bind_restart_tool_ids(root, &mut batch()).await.is_err());
                    sqlx::query("UPDATE chat_turn_state SET completed_at=3 WHERE root_turn_id='first'")
                        .execute(db).await.unwrap();
                    let mut terminal = vec![call_with_args("rejected", "read_file", &args),
                        call_with_args("failed", "read_file", &args)];
                    let mapped = journal.bind_restart_tool_ids(root, &mut terminal).await
                        .expect("an old failure cannot reserve a provider id forever");
                    assert_eq!(mapped.len(), 2);
                    assert_ne!(terminal[0].id, terminal[1].id);
                    let mut call_batch = batch();
                    call_batch.push(call_with_args("new-call", "bash", &args));
                    let wire = journal.bind_restart_tool_ids(root, &mut call_batch).await
                        .expect("new user turn must not abort because a provider restarted its counter");
                    assert_eq!(call_batch[1].id, "new-call");
                    assert_eq!(wire.len(), 1);
                    call = call_batch.remove(0);
                    assert_ne!(call.id, "before");
                    assert_eq!(wire.get(&call.id).map(String::as_str), Some("before"));
                }
                if id == "after" {
                    let original = || sqlx::query_as::<_, (String, Option<String>, Option<String>)>(
                        "SELECT t.status, t.result, r.content FROM tool_calls t
                         LEFT JOIN messages r ON r.id=t.id||':result' WHERE t.id='thin-replay-fixture:before'");
                    let saved = original().fetch_one(db).await.unwrap();
                    if !interrupt {
                        for key in ["read", "external"] {
                            for name in ["read_file", "fixture_mcp", "fixture_publish", "bash"] {
                                let mut attempted = vec![call_with_args(key, name, &args)];
                                assert!(journal.bind_restart_tool_ids(root, &mut attempted).await.is_err(),
                                    "the same tool may already have succeeded or been denied under a sibling id");
                            }
                            let mut unrelated = vec![call_with_args(key, "list_dir", &args)];
                            let mapped = journal.bind_restart_tool_ids(root, &mut unrelated).await;
                            assert!(mapped.is_ok(), "new tool after {key} must not be aborted: {mapped:?}");
                            assert_eq!(mapped.unwrap().get(&unrelated[0].id).map(String::as_str), Some(key));
                        }
                    }
                    let repeated = call_with_args("before", "bash", &args);
                    let mut batch = vec![repeated.clone()];
                    let mut duplicate = vec![repeated.clone(), repeated.clone()];
                    assert!(journal.bind_restart_tool_ids(root, &mut duplicate).await.is_err());
                    let mut changed = vec![call_with_args("before", "bash",
                        &serde_json::json!({"command":"echo different"}))];
                    assert!(journal.bind_restart_tool_ids(root, &mut changed).await.is_err());
                    let mut unrelated = vec![repeated.clone()];
                    assert!(journal.bind_restart_tool_ids("other", &mut unrelated).await.is_err());
                    let ids = journal.bind_restart_tool_ids(root, &mut batch).await.unwrap();
                    assert_ne!(batch[0].id, "before");
                    assert_eq!(ids.get(&batch[0].id).map(String::as_str), Some("before"));
                    let msg = journal.persist_message("assistant", "", None, None,
                        Some(&batch), None, None, None, None).await.unwrap().unwrap();
                    let repeated = &batch[0];
                    journal.record_tool_call_started(&msg, repeated).await.unwrap();
                    journal.tool_execution_started_at_ms(repeated, 43).await.unwrap();
                    let replay = tools.dispatch_classified(repeated, &args, &ctx).await.unwrap();
                    let expected = if interrupt { ToolExecutionStatus::Waiting } else { ToolExecutionStatus::Done };
                    assert_eq!(replay.status, expected, "a restarted call can have the original provider id");
                    assert_eq!(std::fs::read_to_string(dir.join("effect.log")).unwrap().lines().count(), 1,
                        "a prior steer must not let the same native operation run twice");
                    let metadata = replay.metadata.unwrap();
                    if interrupt {
                        assert_eq!(metadata["code"], "tool_result_unknown");
                    } else {
                        assert_eq!(metadata["receipt_replayed"], true);
                    }
                    journal.record_tool_call_outcome(repeated, if interrupt { "waiting" } else { "done" },
                        Some(&replay.content), None, 1).await.unwrap();
                    assert_eq!(saved, original().fetch_one(db).await.unwrap(), "old receipt must stay intact");
                    assert_eq!(std::fs::read_to_string(dir.join("effect.log")).unwrap().lines().count(), 1);
                }
                let msg = journal.persist_message("assistant", "", None, None,
                    Some(std::slice::from_ref(&call)), None, None, None, None).await.unwrap().unwrap();
                journal.record_tool_call_started(&msg, &call).await.unwrap();
                journal.tool_execution_started_at_ms(&call, 42).await.unwrap();
                let out = tools.dispatch_classified(&call, &args, &ctx).await.unwrap();
                if id == "after" {
                    let lines = std::fs::read_to_string(dir.join("effect.log")).unwrap().lines().count();
                    assert_eq!(lines, 1, "non-executing fields must not repeat the append");
                    if interrupt {
                        assert_eq!(out.status, ToolExecutionStatus::Waiting);
                        assert_eq!(out.metadata.as_ref().unwrap()["code"], "tool_result_unknown");
                        assert!(!out.content.is_empty());
                        // The agent loop persists this typed reason before returning PlatformIncident.
                        journal.update_turn_activity(&codefactory_agent_loop::journal::TurnActivityUpdate {
                            root_turn_id: root.into(), phase: "recovering".into(), status: "waiting".into(),
                            recent_activity_kind: "tool_recovery_waiting".into(),
                            recent_activity_label: "synthetic".into(), waiting_reason: None,
                            terminal_reason: out.metadata.as_ref().unwrap()["code"].as_str().map(str::to_owned),
                        }).await.unwrap();
                        return;
                    }
                }
                assert_eq!(out.status, ToolExecutionStatus::Done, "{out:?}");
                if id == "before" && interrupt {
                    assert!(std::env::var_os(CHILD).is_some());
                    // Exit without running cleanup or writing the outcome.
                    std::process::exit(73);
                }
                assert!(!out.is_error);
                let result = if id == "before" {
                    serde_json::to_string_pretty(&serde_json::json!({
                        "result": out.content, "tail": "字".repeat(crate::trajectory::MAX_RESULT_CHARS + 1)
                    })).unwrap()
                } else {
                    out.content.clone()
                };
                journal.record_tool_call_outcome(&call, "done", Some(&result), None, 1)
                    .await.unwrap();
                if root == "second" {
                    let mut repeated = vec![call_with_args("before", "bash", &args)];
                    assert!(journal.bind_restart_tool_ids(root, &mut repeated).await.is_err(),
                        "an already recorded call in this turn cannot be reissued");
                }
                if id == "after" {
                    assert_eq!(out.metadata.as_ref().unwrap()["receipt_replayed"], true);
                    assert_eq!(std::fs::read_to_string(dir.join("effect.log")).unwrap().lines().count(), 1);
                    let other = tempfile::tempdir().unwrap();
                    let mut mismatches = Vec::new();
                    let (metadata, replay, original_args): (String, String, String) = sqlx::query_as(
                        "SELECT t.metadata, r.content, t.arguments FROM tool_calls t JOIN messages r ON r.id=t.id||':result'
                         WHERE t.id='thin-replay-fixture:before'",
                    ).fetch_one(db).await.unwrap();
                    for (case, command) in [
                        ("same-action", "effect.log"),
                        ("description", "effect.log"),
                        ("denied", "effect.log"),
                        ("blocked", "effect.log"),
                        ("error", "effect.log"),
                        ("failed-cwd", "effect.log"),
                        ("failed-legacy", "effect.log"),
                        ("failed-sibling", "effect.log"),
                        ("changed-cwd", "effect.log"),
                        ("stale", "effect.log"),
                        ("ambiguous", "effect.log"),
                        ("contradiction", "effect.log"),
                        ("tail-mismatch", "effect.log"),
                        ("missing", "effect.log"),
                        ("legacy", "effect.log"),
                        ("legacy-preview", "effect.log"),
                        ("new-action", "next.log"),
                        ("obsolete", "effect.log"),
                        ("steer", "effect.log"),
                    ] {
                        ctx.working_directory = if matches!(case, "changed-cwd" | "failed-cwd") { other.path() } else { dir }.to_owned();
                        let failed = matches!(case, "denied" | "blocked" | "error");
                        let ambiguous_failure = case.starts_with("failed-");
                        if failed || ambiguous_failure {
                            let status = if ambiguous_failure { "error" } else { case };
                            sqlx::query("UPDATE tool_calls SET status=? WHERE id='thin-replay-fixture:before'")
                                .bind(status).execute(db).await.unwrap();
                            sqlx::query("UPDATE messages SET content=json_set(content,'$.status',?,'$.content','not done')
                                         WHERE id='thin-replay-fixture:before:result'")
                                .bind(status).execute(db).await.unwrap();
                        }
                        if case == "steer" {
                            sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at)
                                         VALUES ('follow-up',?,'user','Append one more time.',5)")
                                .bind(SESSION).execute(db).await.unwrap();
                        } else if matches!(case, "ambiguous" | "failed-sibling") {
                            // Provider ids are opaque. The interrupted sibling sorts before the success.
                            sqlx::query("INSERT INTO tool_calls(id,message_id,tool_name,arguments,status,created_at,metadata)
                                         SELECT 'thin-replay-fixture:a',message_id,tool_name,arguments,'cancelled',created_at,
                                                json_set(metadata,'$.write_owner.attempt','sibling')
                                         FROM tool_calls WHERE id='thin-replay-fixture:before'")
                                .execute(db).await.unwrap();
                        } else if case == "tail-mismatch" {
                            sqlx::query("UPDATE messages SET content=json_set(content,'$.content',
                                         json_extract(content,'$.content')||'changed past preview')
                                         WHERE id='thin-replay-fixture:before:result'")
                                .execute(db).await.unwrap();
                        } else if case == "contradiction" {
                            sqlx::query("UPDATE messages SET content=json_set(content,'$.content','wrong result')
                                         WHERE id='thin-replay-fixture:before:result'")
                                .execute(db).await.unwrap();
                        } else if case == "missing" {
                            sqlx::query("DELETE FROM messages WHERE id='thin-replay-fixture:before:result'")
                                .execute(db).await.unwrap();
                        } else if case == "legacy" {
                            sqlx::query("UPDATE tool_calls SET metadata=json_remove(metadata, '$.write_owner.action')
                                         WHERE id='thin-replay-fixture:before'")
                                .execute(db).await.unwrap();
                        } else if matches!(case, "legacy-preview" | "failed-legacy") {
                            let mut earlier = append_args();
                            earlier["description"] = serde_json::json!("x".repeat(8100));
                            let preview = crate::trajectory::redacted_arguments(&earlier);
                            assert!(preview.contains("truncated_preview"));
                            sqlx::query("UPDATE tool_calls SET arguments=?,metadata=json_remove(metadata, '$.write_owner.action')
                                         WHERE id='thin-replay-fixture:before'")
                                .bind(preview).execute(db).await.unwrap();
                        }
                        let mut args = append_args();
                        args["command"] = serde_json::Value::String(
                            args["command"].as_str().unwrap().replace("effect.log", command));
                        if matches!(case, "description" | "legacy") {
                            args["description"] = serde_json::json!("new summary");
                        }
                        let probe = call_with_args(case, "bash", &args);
                        let msg = journal.persist_message("assistant", "", None, None,
                            Some(std::slice::from_ref(&probe)), None, None, None, None).await.unwrap().unwrap();
                        journal.record_tool_call_started(&msg, &probe).await.unwrap();
                        journal.tool_execution_started_at_ms(&probe, 43).await.unwrap();
                        if case == "stale" {
                            sqlx::query("UPDATE tool_calls SET metadata=json_set(metadata, '$.write_owner.attempt','other')
                                         WHERE id='thin-replay-fixture:stale'").execute(db).await.unwrap();
                        }
                        let result = tools.dispatch_classified(&probe, &args, &ctx).await.unwrap();
                        if matches!(case, "same-action" | "description") {
                            assert_eq!(result.status, ToolExecutionStatus::Done);
                            assert_eq!(result.metadata.as_ref().unwrap()["receipt_replayed"], true);
                        } else if failed || case == "obsolete" {
                            let code = if failed { "previous_tool_unsuccessful" } else { "tool_receipt_stale" };
                            if result.status != ToolExecutionStatus::Error || !result.is_error ||
                                result.metadata.as_ref().is_none_or(|m| m["code"] != code || m["not_executed"] != true) {
                                mismatches.push(case);
                            }
                            assert_eq!(std::fs::read_to_string(dir.join("effect.log")).unwrap().lines().count(), 1);
                        } else if case == "new-action" {
                            assert_eq!(result.status, ToolExecutionStatus::Done);
                            journal.record_tool_call_outcome(&probe, "done", Some(&result.content), None, 1)
                                .await.unwrap();
                            assert_eq!(std::fs::read_to_string(dir.join(command)).unwrap().lines().count(), 1);
                        } else if case == "steer" {
                            assert_eq!(result.status, ToolExecutionStatus::Done);
                        } else if result.status != ToolExecutionStatus::Waiting ||
                            (ambiguous_failure && result.metadata.as_ref().is_none_or(|m| m["code"] != "tool_result_unknown")) {
                            mismatches.push(case);
                        }
                        // Each probe starts with an intact result and owner, including the legacy case.
                        if failed || ambiguous_failure {
                            sqlx::query("UPDATE tool_calls SET status='done' WHERE id='thin-replay-fixture:before'")
                                .execute(db).await.unwrap();
                            sqlx::query("UPDATE messages SET content=? WHERE id='thin-replay-fixture:before:result'")
                                .bind(&replay).execute(db).await.unwrap();
                        }
                        if matches!(case, "ambiguous" | "failed-sibling") {
                            sqlx::query("DELETE FROM tool_calls WHERE id='thin-replay-fixture:a'")
                                .execute(db).await.unwrap();
                        } else if matches!(case, "missing" | "contradiction" | "tail-mismatch") {
                            sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at)
                                         VALUES ('thin-replay-fixture:before:result',?,'tool',?,4)
                                         ON CONFLICT(id) DO UPDATE SET content=excluded.content")
                                .bind(SESSION).bind(&replay).execute(db).await.unwrap();
                        } else if matches!(case, "legacy" | "legacy-preview" | "failed-legacy") {
                            sqlx::query("UPDATE tool_calls SET metadata=?,arguments=? WHERE id='thin-replay-fixture:before'")
                                .bind(&metadata).bind(&original_args).execute(db).await.unwrap();
                        }
                    }
                    assert!(!other.path().join("effect.log").exists());
                    assert!(mismatches.is_empty(), "incorrectly accepted: {mismatches:?}");
                }

            }).await;
            crate::unregister_session_executor(SESSION, &control);
        }

        const INTERRUPT: &str = "CODEFACTORY_TEST_048C4_UNRECEIPTED";
        if let Some(path) = std::env::var_os(CHILD) {
            let dir = std::path::PathBuf::from(path);
            let url = format!("sqlite:{}?mode=rwc", dir.join("synthetic.db").display());
            std::fs::create_dir(&dir).unwrap();
            if dir.ends_with("script") {
                std::fs::write(dir.join("collect.py"),
                    "import sys\nwith open(sys.argv[1], 'a') as f:\n    print('once', file=f)\n").unwrap();
            }
            let db = crate::storage::db::connect(&url).await.unwrap();
            sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode)
                VALUES (?,'synthetic',?,'model',1,1,'thin')")
                .bind(SESSION).bind(dir.to_str().unwrap()).execute(&db).await.unwrap();
            sqlx::raw_sql("INSERT INTO messages(id,session_id,role,content,created_at)
                  VALUES ('first','thin-replay-fixture','user','Append once, then report.',1);
                INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at)
                  VALUES ('first','thin-replay-fixture','running','running',1,1);")
                .execute(&db).await.unwrap();
            append(&db, &dir, "first", "before", std::env::var_os(INTERRUPT).is_some()).await;
            db.close().await;
            return;
        }

        for (fixture, interrupt, steered, later_writer) in [
            ("script", false, false, false), ("script", true, false, false),
            ("shell", true, false, false), ("shell", false, false, false),
            ("shell", false, true, false), ("shell", true, true, false),
            ("shell", false, true, true), ("shell", true, true, true),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let dir = temp.path().join(fixture);
            let url = format!("sqlite:{}?mode=rwc", dir.join("synthetic.db").display());
            let count = || std::fs::read_to_string(dir.join("effect.log")).unwrap().lines().count();
            let mut child = std::process::Command::new(std::env::current_exe().unwrap()).no_window();
            child
                .args(["--exact", "agent::tool_backend::tests::thin_restart_new_call_id_reuses_success_but_a_new_user_turn_can_repeat"])
                .env(CHILD, &dir);
            if interrupt { child.env(INTERRUPT, "1"); } else { child.env_remove(INTERRUPT); }
            let writer = child.output().unwrap();
            assert_eq!(writer.status.code(), Some(if interrupt { 73 } else { 0 }), "{writer:?}");
            assert_eq!(count(), 1);
            let db = crate::storage::db::connect(&url).await.unwrap();
            if steered {
                // An applied correction from the old owner is already in the
                // interrupted context. It cannot authorize another dispatch.
                sqlx::raw_sql("INSERT INTO messages(id,session_id,role,content,created_at)
                    VALUES ('applied','thin-replay-fixture','user','Report the result only.',3);
                    INSERT INTO gate_events(id,session_id,kind,content,message_id,created_at)
                    SELECT 'marker',session_id,'applied_steer_local',run_instance_id,'applied',3
                    FROM chat_run_controls WHERE root_turn_id='first' AND status='active';")
                    .execute(&db).await.unwrap();
            }
            thin_restart::capture_restart_interruptions(&db).await.unwrap();
            assert_eq!(thin_restart::reconcile_interrupted_tool_calls_on_startup(&db).await.unwrap(), usize::from(interrupt));
            assert_eq!(objective::ObjectiveStore::new(db.clone())
                .reconcile_stale_chat_run_controls(&objective::current_process_instance()).await.unwrap(), 1);
            let eligible = thin_restart::ResumeOrigin::Startup.candidates(
                &db, chrono::Utc::now().timestamp_millis(), |id| crate::session_executor_alive(id) != Some(false),
            ).await.unwrap();
            assert_eq!(eligible, vec![SESSION]);
            let key = thin_restart::claim_restart(&db, SESSION, "first").await.unwrap().unwrap();
            if later_writer {
                // A previous restart already held the one claim. The writer
                // took over, then waited for the model before this new run.
                sqlx::raw_sql("UPDATE thin_restart_interruptions SET process_instance='2147483646:old';
                    UPDATE thin_restart_claims SET claimed_at=10;
                    UPDATE chat_run_controls SET created_at=10 WHERE root_turn_id='first';
                    INSERT INTO chat_run_controls(rowid,run_instance_id,session_id,root_turn_id,objective_id,
                        objective_revision,status,created_process_instance,created_at,updated_at,settled_at)
                    SELECT 0,'first-owner',session_id,root_turn_id,objective_id,objective_revision,
                        'completed','2147483646:old',1,1,1 FROM chat_run_controls WHERE root_turn_id='first';")
                    .execute(&db).await.unwrap();
            }
            let mut history = crate::storage::load_agent_history(&db, SESSION).await.unwrap();
            assert_eq!(history.iter().any(|m| m.role == "tool" && m.id == "thin-replay-fixture:before:result"), !interrupt);
            crate::commands::chat::push_thin_resume_prompt(&db, SESSION, &key, 2, &mut history).await.unwrap();
            assert_eq!(sqlx::query_scalar::<_, String>("SELECT status FROM tool_calls WHERE id='thin-replay-fixture:before'")
                .fetch_one(&db).await.unwrap(), if interrupt { "error" } else { "done" });
            // Simulate the provider repeating the same command with a new ID and timeout.
            append(&db, &dir, "first", "after", interrupt).await;
            if interrupt {
                assert_eq!(count(), 1);
                use crate::agent::{thin_state, turn_view};
                let state = thin_state::settle_outcome(
                    &db, SESSION, "first", false, false, "", "PlatformIncident", None,
                ).await.unwrap();
                assert_eq!(state.state, thin_state::SessionState::Ended, "no observer owns this wait");
                assert_eq!(state.failure_signature.as_deref(), Some("round_stopped"));
                db.close().await;
                let db = crate::storage::db::connect(&url).await.unwrap();
                let stopped: bool = sqlx::query_scalar("SELECT completed_at IS NOT NULL AND
                    terminal_reason='tool_result_unknown' AND status='finalizing' FROM chat_turn_state
                    WHERE root_turn_id='first'").fetch_one(&db).await.unwrap();
                assert!(stopped);
                assert!(matches!(turn_view::read(&db, SESSION).await.unwrap(),
                    turn_view::TurnView::Ended { reason } if reason.contains("无法确认")));
                assert!(thin_restart::claim_restart(&db, SESSION, "first").await.unwrap().is_none());
                db.close().await;
                continue;
            }
            let resumed = count();
            // A fresh launch can admit two direct messages before restart tables exist.
            crate::commands::queued_delivery::ensure_schema(&db).await.unwrap();
            sqlx::raw_sql("CREATE TABLE IF NOT EXISTS thin_system_wake_roots(root_turn_id TEXT PRIMARY KEY);
                ALTER TABLE thin_restart_claims RENAME TO fixture_claims;
                UPDATE chat_run_controls SET status='completed',settled_at=3 WHERE status='active';
                INSERT INTO messages(id,session_id,role,content,created_at)
                  VALUES ('answer','thin-replay-fixture','assistant','Done.',3);
                UPDATE chat_turn_state SET status='finalizing',terminal_reason='completed',completed_at=3,
                  visible_final_message_id='answer' WHERE root_turn_id='first';
                INSERT INTO messages(id,session_id,role,content,created_at)
                  VALUES ('second','thin-replay-fixture','user','Append one more time.',4);
                INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at)
                  VALUES ('second','thin-replay-fixture','running','running',4,4);")
                .execute(&db).await.unwrap();
            let saved = || sqlx::query_as::<_, (String,String,String,String)>(
                    "SELECT t.status,t.result,t.metadata,r.content FROM tool_calls t JOIN messages r
                     ON r.id=t.id||':result' WHERE t.id='thin-replay-fixture:before'");
            let original = saved().fetch_one(&db).await.unwrap();
            append(&db, &dir, "second", "explicit", false).await;
            assert_eq!(original,saved().fetch_one(&db).await.unwrap());
            let requested = count();
            db.close().await;
            assert_eq!(requested, resumed + 1, "a fresh explicit request must still run");
            assert_eq!((resumed, requested), (2, 3), "only the original and the two explicit requests may append");
        }
    }

    #[tokio::test]
    async fn forced_reprompt_reuses_one_committed_receipt_across_provider_call_ids() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        let args = append_once_args();
        let ctx = objective_ctx(dir.path());

        for provider_call_id in ["mutation-before-reprompt", "mutation-after-reprompt"] {
            let tool_call = call_with_args(provider_call_id, "bash", &args);
            register_tool_call(&backend, &tool_call, &args).await;
            let out = backend
                .execute(&tool_call, &args, &ctx)
                .await
                .expect("receipt replay is a normal tool result");
            assert!(!out.is_error, "mutation/replay output: {}", out.content);
        }

        let content = std::fs::read_to_string(dir.path().join("effect.log")).unwrap();
        assert_eq!(
            content.lines().collect::<Vec<_>>(),
            vec!["once"],
            "the same durable tool call must launch its side effect at most once"
        );
        let receipts: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM side_effect_receipts
             WHERE objective_id=? AND status='committed'",
        )
        .bind(TEST_OBJECTIVE_ID)
        .fetch_one(&backend.db)
        .await
        .unwrap();
        assert_eq!(receipts, 1);
        let summary: String = sqlx::query_scalar(
            "SELECT summary_json FROM side_effect_receipts WHERE objective_id=?",
        )
        .bind(TEST_OBJECTIVE_ID)
        .fetch_one(&backend.db)
        .await
        .unwrap();
        assert!(
            !summary.contains("once"),
            "receipt summaries store no raw output"
        );
    }

    #[tokio::test]
    async fn uncertain_prior_mutation_forces_observe_only_instead_of_relaunch() {
        let backend = objective_backend(false).await;
        let dir = tempfile::tempdir().unwrap();
        let args = append_once_args();
        let first = call_with_args("mutation-before-crash", "bash", &args);
        register_tool_call(&backend, &first, &args).await;
        let ctx = objective_ctx(dir.path());
        backend
            .execute(&first, &args, &ctx)
            .await
            .expect("first mutation completes");

        let changed = sqlx::query(
            "UPDATE side_effect_receipts SET status='unknown'
             WHERE objective_id=? AND status='committed'",
        )
        .bind(TEST_OBJECTIVE_ID)
        .execute(&backend.db)
        .await
        .unwrap();
        assert_eq!(
            changed.rows_affected(),
            1,
            "the first mutation must have established its receipt fence"
        );

        // A resumed model may receive a fresh provider call id for the same
        // action. The unknown fingerprint, not that ephemeral id, is the fence.
        let resumed = call_with_args("mutation-after-takeover", "bash", &args);
        register_tool_call(&backend, &resumed, &args).await;
        let out = backend
            .execute(&resumed, &args, &ctx)
            .await
            .expect("uncertainty is a system-owned waiting result, not a fatal/user handoff");
        assert!(matches!(out.status, ToolExecutionStatus::Waiting));
        let receipt_status: String = sqlx::query_scalar(
            "SELECT status FROM side_effect_receipts WHERE objective_id=?",
        )
        .bind(TEST_OBJECTIVE_ID)
        .fetch_one(&backend.db)
        .await
        .unwrap();
        assert_eq!(receipt_status, "unknown", "uncertain receipt history must remain unchanged");
        assert_eq!(
            out.metadata
                .as_ref()
                .and_then(|metadata| metadata.get("code"))
                .and_then(serde_json::Value::as_str),
            Some("external_state_uncertain")
        );
        let content = std::fs::read_to_string(dir.path().join("effect.log")).unwrap();
        assert_eq!(content.lines().collect::<Vec<_>>(), vec!["once"]);
    }

    #[tokio::test]
    async fn waiting_objective_without_its_current_mutation_permit_cannot_launch() {
        let backend = objective_backend(true).await;
        let dir = tempfile::tempdir().unwrap();
        let args = append_once_args();
        let stale = call_with_args("mutation-from-stale-runner", "bash", &args);
        register_tool_call(&backend, &stale, &args).await;

        // This context identifies the Objective but carries no owner/epoch
        // permit. The durable row is already claimed by a replacement owner.
        let out = backend
            .execute(&stale, &args, &objective_ctx(dir.path()))
            .await
            .expect("a fenced mutation becomes system-owned waiting");
        assert!(matches!(out.status, ToolExecutionStatus::Waiting));
        assert_eq!(
            out.metadata
                .as_ref()
                .and_then(|metadata| metadata.get("code"))
                .and_then(serde_json::Value::as_str),
            Some("mutation_permit_lost")
        );
        assert!(
            !dir.path().join("effect.log").exists(),
            "the stale runner must be fenced before external dispatch"
        );
    }

    #[tokio::test]
    async fn waiting_objective_with_current_permit_executes_and_commits_receipt() {
        let backend = objective_backend(true).await;
        let dir = tempfile::tempdir().unwrap();
        let args = append_once_args();
        let call = call_with_args("mutation-current-permit", "bash", &args);
        register_tool_call(&backend, &call, &args).await;
        let mut ctx = objective_ctx(dir.path());
        ctx.mutation_permit = Some(current_permit(2));

        let out = backend.execute(&call, &args, &ctx).await.unwrap();
        assert_eq!(out.status, ToolExecutionStatus::Done);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("effect.log"))
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            vec!["once"]
        );
        let status: String =
            sqlx::query_scalar("SELECT status FROM side_effect_receipts WHERE objective_id=?")
                .bind(TEST_OBJECTIVE_ID)
                .fetch_one(&backend.db)
                .await
                .unwrap();
        assert_eq!(status, "committed");
    }

    #[tokio::test]
    async fn stale_epoch_is_fenced_even_when_owner_string_is_unchanged() {
        let backend = objective_backend(true).await;
        let dir = tempfile::tempdir().unwrap();
        let args = append_once_args();
        let call = call_with_args("mutation-stale-same-owner", "bash", &args);
        register_tool_call(&backend, &call, &args).await;
        let mut ctx = objective_ctx(dir.path());
        ctx.mutation_permit = Some(current_permit(1));

        let out = backend.execute(&call, &args, &ctx).await.unwrap();
        assert_eq!(out.status, ToolExecutionStatus::Waiting);
        assert_eq!(
            out.metadata
                .as_ref()
                .and_then(|metadata| metadata.get("code"))
                .and_then(serde_json::Value::as_str),
            Some("mutation_permit_lost")
        );
        assert!(!dir.path().join("effect.log").exists());
        let receipts: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM side_effect_receipts WHERE objective_id=?")
                .bind(TEST_OBJECTIVE_ID)
                .fetch_one(&backend.db)
                .await
                .unwrap();
        assert_eq!(receipts, 0);
    }

    #[tokio::test]
    async fn expired_current_permit_is_fenced_before_dispatch() {
        let backend = objective_backend(true).await;
        let expired = chrono::Utc::now().timestamp_millis() - 1;
        sqlx::query("UPDATE objective_remediations SET lease_expires_at=?")
            .bind(expired)
            .execute(&backend.db)
            .await
            .unwrap();
        sqlx::query("UPDATE objectives SET lease_expires_at=? WHERE id=?")
            .bind(expired)
            .bind(TEST_OBJECTIVE_ID)
            .execute(&backend.db)
            .await
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let args = append_once_args();
        let call = call_with_args("mutation-expired-permit", "bash", &args);
        register_tool_call(&backend, &call, &args).await;
        let mut ctx = objective_ctx(dir.path());
        ctx.mutation_permit = Some(current_permit(2));

        let out = backend.execute(&call, &args, &ctx).await.unwrap();
        assert_eq!(out.status, ToolExecutionStatus::Waiting);
        assert_eq!(
            out.metadata
                .as_ref()
                .and_then(|metadata| metadata.get("code"))
                .and_then(serde_json::Value::as_str),
            Some("mutation_permit_lost")
        );
        assert!(!dir.path().join("effect.log").exists());
    }
}
