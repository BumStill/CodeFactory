// SPDX-License-Identifier: Apache-2.0
pub mod bash;
pub mod background_task;
pub mod wakeup;
pub mod browser_session;
pub mod web_fetch;
pub mod delegate_tasks;
pub mod delivery;
pub mod sync_remote;
#[path = "delivery_thin_m285.rs"]
mod delivery_thin;
mod delivery_m285_policy;
mod delivery_m285;
#[cfg(test)]
mod delivery_m285_tests;
pub mod docx;
pub mod edit;
pub mod file_lock;
pub mod glob;
pub mod grep;
pub mod knowledge;
pub mod parallel;
pub mod pm_runtime;
pub mod path_sanity;
pub mod pptx;
pub mod pptx_edit;
pub mod read;
pub mod shell_policy;
pub mod memory;
pub mod skill_mgmt;
pub mod test_path;
pub mod update_plan;
pub mod view_image;
pub mod workspace_path;
pub mod write;
pub mod xlsx;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;

use crate::errors::Result;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ToolExecutionStatus {
    Done,
    Waiting,
    Blocked,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolOutput {
    pub content: String,
    pub is_error: bool,
    pub status: ToolExecutionStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub return_code: Option<i32>,
    #[serde(default)]
    pub stdout: String,
    #[serde(default)]
    pub stderr: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub duration_ms: u64,
}

impl ToolOutput {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            status: ToolExecutionStatus::Done,
            metadata: None,
            return_code: None,
            stdout: String::new(),
            stderr: String::new(),
            error: None,
            duration_ms: 0,
        }
    }
    pub fn blocked(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            status: ToolExecutionStatus::Blocked,
            metadata: None,
            return_code: None,
            stdout: String::new(),
            stderr: String::new(),
            error: None,
            duration_ms: 0,
        }
    }
    pub fn waiting(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            status: ToolExecutionStatus::Waiting,
            metadata: None,
            return_code: None,
            stdout: String::new(),
            stderr: String::new(),
            error: None,
            duration_ms: 0,
        }
    }
    pub fn err(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
            status: ToolExecutionStatus::Error,
            metadata: None,
            return_code: None,
            stdout: String::new(),
            stderr: String::new(),
            error: None,
            duration_ms: 0,
        }
    }

    pub fn with_metadata(mut self, metadata: Value) -> Self {
        self.metadata = Some(metadata);
        self
    }

    pub fn with_process_outcome(
        mut self,
        return_code: Option<i32>,
        stdout: String,
        stderr: String,
        error: Option<String>,
        duration_ms: u64,
    ) -> Self {
        self.return_code = return_code;
        self.stdout = stdout;
        self.stderr = stderr;
        self.error = error;
        self.duration_ms = duration_ms;
        self
    }
}

pub struct ExecCtx {
    pub cwd: PathBuf,
    // AppHandle pulls the Wry desktop runtime into any executable that owns
    // ExecCtx. Unit-test harnesses do not run a Tauri app and must not link its
    // Windows dialog entry points.
    #[cfg(not(test))]
    pub app: Option<tauri::AppHandle>,
    pub db: Option<sqlx::SqlitePool>,
    pub session_id: Option<String>,
    pub root_turn_id: Option<String>,
    pub task_id: Option<String>,
    /// The outer durable side-effect receipt for a domain tool. Browser
    /// actions use it to load their one-to-one operation contract.
    pub outer_receipt_id: Option<String>,
    /// Recovery authority is revalidated at the native browser event rung.
    pub mutation_permit: Option<codefactory_agent_loop::tool::MutationPermit>,
    pub knowledge_library_ids: Option<Vec<String>>,
    /// A snapshot of settings for tools that need policy/config (the delivery
    /// tool reads the configured delivery ceiling + git remote tokens). None
    /// in contexts that don't supply it.
    pub settings: Option<crate::config::settings::Settings>,
}

#[cfg(test)]
impl ExecCtx {
    pub fn new(cwd: PathBuf, db: Option<sqlx::SqlitePool>) -> Self {
        Self {
            cwd,
            db,
            session_id: None,
            root_turn_id: None,
            task_id: None,
            outer_receipt_id: None,
            mutation_permit: None,
            knowledge_library_ids: None,
            settings: None,
        }
    }
}

pub fn all_definitions() -> Vec<crate::openrouter::types::ToolDefinition> {
    let mut definitions = vec![
        read::definition(),
        write::definition(),
        edit::definition(),
        glob::definition(),
        grep::definition(),
        knowledge::search_definition(),
        knowledge::get_chunk_definition(),
        bash::definition(),
        background_task::start_definition(),
        background_task::list_definition(),
        background_task::output_definition(),
        background_task::stop_definition(),
        wakeup::schedule_definition(),
        wakeup::list_definition(),
        wakeup::cancel_definition(),
        browser_session::definition(),
        web_fetch::definition(),
        pptx::definition(),
        pptx_edit::read_definition(),
        pptx_edit::edit_definition(),
        pptx_edit::format_definition(),
        docx::definition(),
        memory::definition(),
        skill_mgmt::create_definition(),
        skill_mgmt::update_definition(),
        skill_mgmt::list_definition(),
        skill_mgmt::delete_definition(),
        skill_mgmt::search_definition(),
        skill_mgmt::fetch_definition(),
        xlsx::read_definition(),
        xlsx::edit_definition(),
        delegate_tasks::definition(),
        delivery::definition(),
        sync_remote::definition(),
        parallel::definition(),
        update_plan::definition(),
        view_image::definition(),
    ];
    definitions.extend(pm_runtime::definitions());
    definitions
}

/// 按"当前模型是否自带视觉"裁剪工具清单。
///
/// 自带视觉的模型直接看图即可，不该看到 `view_image`（否则会把图片当普通
/// 文件读，或绕一圈再问自己）；不支持图像的模型才需要这条桥。
pub fn definitions_for_capability(
    model_has_vision: bool,
) -> Vec<crate::openrouter::types::ToolDefinition> {
    all_definitions()
        .into_iter()
        .filter(|definition| !(model_has_vision && definition.function.name == "view_image"))
        .collect()
}

pub async fn definitions_for_session(
    db: &sqlx::SqlitePool,
    session_id: &str,
    model_has_vision: bool,
) -> crate::errors::Result<Vec<crate::openrouter::types::ToolDefinition>> {
    let is_pm = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM sessions WHERE id=? AND kind='project_pm'",
    )
    .bind(session_id)
    .fetch_one(db)
    .await?
        == 1;
    Ok(definitions_for_capability(model_has_vision)
        .into_iter()
        .filter(|definition| is_pm || !definition.function.name.starts_with("pm_"))
        .collect())
}

pub async fn dispatch(name: &str, args: Value, ctx: &ExecCtx) -> Result<ToolOutput> {
    match name {
        "read_file" => read::execute(args, ctx).await,
        "write_file" => write::execute(args, ctx).await,
        "edit_file" => edit::execute(args, ctx).await,
        "glob" => glob::execute(args, ctx).await,
        "grep" => grep::execute(args, ctx).await,
        "kb_search" => knowledge::execute_search(args, ctx).await,
        "kb_get_chunk" => knowledge::execute_get_chunk(args, ctx).await,
        "bash" => bash::execute(args, ctx).await,
        "background_task_start" => background_task::execute_start(args, ctx).await,
        "background_task_list" => background_task::execute_list(args, ctx).await,
        "background_task_output" => background_task::execute_output(args, ctx).await,
        "background_task_stop" => background_task::execute_stop(args, ctx).await,
        "schedule_wakeup" => wakeup::execute_schedule(args, ctx).await,
        "wakeup_list" => wakeup::execute_list(args, ctx).await,
        "wakeup_cancel" => wakeup::execute_cancel(args, ctx).await,
        "browser_session" => browser_session::execute(args, ctx).await,
        "web_fetch" => web_fetch::execute(args, ctx).await,
        "view_image" => Ok(view_image::execute(args, ctx).await),
        "write_pptx" => pptx::execute(args, ctx).await,
        "read_pptx" => pptx_edit::execute_read(args, ctx).await,
        "edit_pptx" => pptx_edit::execute_edit(args, ctx).await,
        "format_pptx" => pptx_edit::execute_format(args, ctx).await,
        "write_docx" => docx::execute(args, ctx).await,
        "memory_save" => memory::execute_save(args, ctx).await,
        "skill_create" => skill_mgmt::execute_create(args, ctx).await,
        "skill_update" => skill_mgmt::execute_update(args, ctx).await,
        "skill_list" => skill_mgmt::execute_list(args, ctx).await,
        "skill_delete" => skill_mgmt::execute_delete(args, ctx).await,
        "skill_search" => skill_mgmt::execute_search(args, ctx).await,
        "skill_fetch" => skill_mgmt::execute_fetch(args, ctx).await,
        "read_xlsx" => xlsx::execute_read(args, ctx).await,
        "edit_xlsx" => xlsx::execute_edit(args, ctx).await,
        "delegate_tasks" => delegate_tasks::execute(args, ctx).await,
        "pm_create_work_item" | "pm_update_work_item" | "pm_start_worker" | "pm_message_worker" | "pm_worker_status" | "pm_stop_worker" => pm_runtime::execute(name, args, ctx).await,
        "deliver_changes" => delivery::execute(args, ctx).await,
        "sync_remote" => sync_remote::execute(args, ctx).await,
        "dispatch_parallel_tasks" => parallel::execute(args, ctx).await,
        "update_plan" => update_plan::execute(args, ctx).await,
        other => Ok(ToolOutput::err(format!("Unknown tool: {other}"))),
    }
}

pub fn unified_diff_for_path(path: &str, before: &str, after: &str) -> String {
    let display_path = path.replace('\\', "/");
    let old_lines: Vec<&str> = before.lines().collect();
    let new_lines: Vec<&str> = after.lines().collect();

    let mut prefix = 0;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }

    let mut suffix = 0;
    while suffix < old_lines.len().saturating_sub(prefix)
        && suffix < new_lines.len().saturating_sub(prefix)
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let context = 3;
    let old_context_start = prefix.saturating_sub(context);
    let new_context_start = prefix.saturating_sub(context);
    let old_changed_end = old_lines.len().saturating_sub(suffix);
    let new_changed_end = new_lines.len().saturating_sub(suffix);
    let suffix_context = suffix.min(context);
    let old_context_end = old_changed_end + suffix_context;
    let new_context_end = new_changed_end + suffix_context;
    let old_count = old_context_end.saturating_sub(old_context_start);
    let new_count = new_context_end.saturating_sub(new_context_start);
    let old_start = if old_count == 0 {
        0
    } else {
        old_context_start + 1
    };
    let new_start = if new_count == 0 {
        0
    } else {
        new_context_start + 1
    };

    let mut diff = String::new();
    diff.push_str(&format!("--- a/{display_path}\n"));
    diff.push_str(&format!("+++ b/{display_path}\n"));
    diff.push_str(&format!(
        "@@ -{old_start},{old_count} +{new_start},{new_count} @@\n"
    ));

    for line in &old_lines[old_context_start..prefix] {
        diff.push(' ');
        diff.push_str(line);
        diff.push('\n');
    }
    for line in &old_lines[prefix..old_changed_end] {
        diff.push('-');
        diff.push_str(line);
        diff.push('\n');
    }
    for line in &new_lines[prefix..new_changed_end] {
        diff.push('+');
        diff.push_str(line);
        diff.push('\n');
    }
    for line in &old_lines[old_lines.len().saturating_sub(suffix)..old_context_end] {
        diff.push(' ');
        diff.push_str(line);
        diff.push('\n');
    }

    diff
}

#[cfg(test)]
mod headless_contract_tests {
    //! Keystone slice 2: the tool surface must run HEADLESS — through an
    //! `ExecCtx` with no Tauri `AppHandle` — so the future headless product-
    //! agent runner (slice 3) can drive the full toolset outside the desktop
    //! shell. In `#[cfg(test)]` builds `ExecCtx` has no `app` field at all,
    //! so `ExecCtx::new` here IS the app-less context. This test locks the
    //! contract: adding an app-dependency to a core tool must fail here, not
    //! silently break headless capability.

    use super::*;
    use serde_json::json;

    #[test]
    fn generic_tool_outputs_do_not_fabricate_process_exit_codes() {
        assert_eq!(ToolOutput::ok("ok").return_code, None);
        assert_eq!(ToolOutput::err("error").return_code, None);
    }

    #[tokio::test]
    async fn core_tool_surface_runs_end_to_end_without_an_app_handle() {
        let dir = std::env::temp_dir().join(format!("cf-headless-tools-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ctx = ExecCtx::new(dir.clone(), None);

        // write_file
        let out = dispatch(
            "write_file",
            json!({ "path": "note.txt", "content": "headless line one\nsecond" }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(!out.is_error, "write_file headless: {}", out.content);

        // read_file sees it
        let out = dispatch("read_file", json!({ "path": "note.txt" }), &ctx)
            .await
            .unwrap();
        assert!(!out.is_error, "read_file headless: {}", out.content);
        assert!(out.content.contains("headless line one"));

        // grep finds it
        let out = dispatch("grep", json!({ "pattern": "second", "path": "." }), &ctx)
            .await
            .unwrap();
        assert!(!out.is_error, "grep headless: {}", out.content);

        // bash runs
        let out = dispatch("bash", json!({ "command": "echo headless-ok" }), &ctx)
            .await
            .unwrap();
        assert!(!out.is_error, "bash headless: {}", out.content);
        assert!(out.content.contains("headless-ok"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn unknown_tool_is_a_clean_error_not_a_panic_headless() {
        let ctx = ExecCtx::new(std::env::temp_dir(), None);
        let out = dispatch("no_such_tool", json!({}), &ctx).await.unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("Unknown tool"));
    }
}
