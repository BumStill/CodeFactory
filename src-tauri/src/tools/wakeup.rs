// SPDX-License-Identifier: Apache-2.0
//! CF-BG 阶段 2（R2）的工具面：`schedule_wakeup|wakeup_list|wakeup_cancel`。
//!
//! 与阶段 1 的 `background_task_*` 同一层：工具只做参数解析与会话归属校验，
//! 定时、持久化、上限、回收都在 `crate::agent::background_tasks` 里，
//! 因此 headless 测试覆盖的是真实实现（真实 SQLite + 真实调度函数）。

use serde::Deserialize;
use serde_json::{json, Value};

use super::{ExecCtx, ToolOutput};
use crate::agent::background_tasks::{
    self, TaskSource, WakeupRequest, MAX_WAKEUP_SECS, MIN_WAKEUP_SECS,
};
use crate::errors::Result;
use crate::openrouter::types::{FunctionDefinition, ToolDefinition};

fn definition(name: &str, description: &str, parameters: Value) -> ToolDefinition {
    ToolDefinition {
        r#type: "function".into(),
        function: FunctionDefinition {
            name: name.into(),
            description: description.into(),
            parameters,
        },
    }
}

pub fn schedule_definition() -> ToolDefinition {
    definition(
        "schedule_wakeup",
        "Schedule a reminder only when the user explicitly requested one. Never use this tool to \
         wait for CI, a release, a background task, or a local environment. Use after_sec (once) \
         or every_sec (repeating), between 60s and 6h. If both are supplied, after_sec wins. \
         Cancel with wakeup_cancel.",
        json!({
            "type": "object",
            "properties": {
                "prompt": {
                    "type": "string",
                    "description": "The reminder the user explicitly asked to receive"
                },
                "after_sec": {
                    "type": "integer",
                    "minimum": MIN_WAKEUP_SECS,
                    "maximum": MAX_WAKEUP_SECS,
                    "description": "Wake once after this many seconds"
                },
                "every_sec": {
                    "type": "integer",
                    "minimum": MIN_WAKEUP_SECS,
                    "maximum": MAX_WAKEUP_SECS,
                    "description": "Wake every this many seconds"
                },
                "source": {
                    "type": "string",
                    "enum": ["user_requested"],
                    "description": "The user explicitly requested this reminder"
                }
            },
            "required": ["prompt", "source"]
        }),
    )
}

pub fn list_definition() -> ToolDefinition {
    definition(
        "wakeup_list",
        "List this session's scheduled wakeups with prompt, cadence, next fire time and status.",
        json!({ "type": "object", "properties": {} }),
    )
}

pub fn cancel_definition() -> ToolDefinition {
    definition(
        "wakeup_cancel",
        "Cancel a scheduled wakeup by wakeup_id so it never fires again.",
        json!({
            "type": "object",
            "properties": { "wakeup_id": { "type": "string" } },
            "required": ["wakeup_id"]
        }),
    )
}

fn session_id(ctx: &ExecCtx) -> std::result::Result<String, String> {
    ctx.session_id
        .clone()
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| {
            "定时唤醒属于会话：当前上下文没有 session_id，无法创建或管理定时唤醒。".to_string()
        })
}

fn pool(ctx: &ExecCtx) -> std::result::Result<sqlx::SqlitePool, String> {
    ctx.db
        .clone()
        .ok_or_else(|| "定时唤醒需要应用数据库：当前上下文没有可用的 SQLite 连接。".to_string())
}

#[derive(Deserialize)]
struct ScheduleArgs {
    prompt: String,
    #[serde(default)]
    after_sec: Option<u64>,
    #[serde(default)]
    every_sec: Option<u64>,
    #[serde(default)]
    source: Option<String>,
}

#[derive(Deserialize)]
struct CancelArgs {
    wakeup_id: String,
}

/// 唤醒时间的可读描述：一次性说"多久以后"，周期说"每多久"。
fn cadence_text(every_sec: Option<u64>, after_sec: Option<u64>) -> String {
    match (every_sec, after_sec) {
        (Some(every), _) => format!("每 {every} 秒"),
        (None, Some(after)) => format!("{after} 秒后（一次性）"),
        (None, None) => "未指定".to_string(),
    }
}

async fn has_explicit_reminder_request(db: &sqlx::SqlitePool, session: &str, root: Option<&str>) -> sqlx::Result<bool> {
    let Some(root) = root else { return Ok(false); };
    sqlx::query("CREATE TABLE IF NOT EXISTS thin_system_wake_roots(root_turn_id TEXT PRIMARY KEY)").execute(db).await?;
    let text: Option<String> = sqlx::query_scalar("SELECT content FROM messages WHERE id=? AND session_id=? AND role='user' AND NOT EXISTS (SELECT 1 FROM thin_system_wake_roots WHERE root_turn_id=?)")
        .bind(root).bind(session).bind(root).fetch_optional(db).await?;
    static REQUEST: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let request = REQUEST.get_or_init(|| regex::Regex::new(r"(?i)^(?:(?:please\s+)?remind me\b|(?:请\s*)?(?:在\s*)?(?:(?:[0-9零一二两三四五六七八九十百半]+\s*(?:秒钟?|分钟?|小时|点钟?)(?:后|以后)?|(?:每天|每隔)\s*[0-9零一二两三四五六七八九十百半]+\s*(?:秒钟?|分钟?|小时|点钟?))\s*[,，]?\s*)?(?:请\s*)?提醒我)").expect("valid reminder request pattern"));
    Ok(text.is_some_and(|text| request.is_match(text.trim_start())))
}

pub async fn execute_schedule(args: Value, ctx: &ExecCtx) -> Result<ToolOutput> {
    let args: ScheduleArgs = match serde_json::from_value(args) {
        Ok(args) => args,
        Err(error) => {
            return Ok(ToolOutput::err(format!(
                "schedule_wakeup 参数错误：{error}"
            )))
        }
    };
    let session_id = match session_id(ctx) {
        Ok(id) => id,
        Err(message) => return Ok(ToolOutput::err(message)),
    };
    let pool = match pool(ctx) {
        Ok(pool) => pool,
        Err(message) => return Ok(ToolOutput::err(message)),
    };
    if args.source.as_deref() != Some("user_requested")
        || !has_explicit_reminder_request(&pool, &session_id, ctx.root_turn_id.as_deref()).await.unwrap_or(false)
    {
        return Ok(ToolOutput::err("定时调度仅接受用户明确请求的提醒。后台任务完成和 PR 状态变化由各自的观察入口投递，无需另设定时器。"));
    }
    let prefer_once = args.after_sec.is_some_and(|value| value > 0)
        && args.every_sec.is_some_and(|value| value > 0);
    let request = WakeupRequest {
        session_id,
        root_turn_id: ctx.root_turn_id.clone(),
        prompt: args.prompt.clone(),
        source: TaskSource::UserRequested,
        after_sec: args.after_sec,
        every_sec: if prefer_once { None } else { args.every_sec },
    };
    match background_tasks::schedule_wakeup(&pool, request).await {
        Ok(wakeup) => {
            let repeating = if wakeup.every_sec.is_some() {
                "到点后按周期继续，直到用 wakeup_cancel 取消。"
            } else {
                "触发一次后自动结束。"
            };
            let precedence = if prefer_once { "\n同时提供了两个间隔，使用 after_sec 并忽略 every_sec。" } else { "" };
            Ok(ToolOutput::ok(format!(
                "已排好定时唤醒 {}\n节奏：{}｜来源：{}\n提示：{}{precedence}\n\
                 到点会以这句话唤醒本会话。{}要提前取消用 wakeup_cancel wakeup_id={}；\
                 查看全部用 wakeup_list。",
                wakeup.id,
                cadence_text(wakeup.every_sec, wakeup.after_sec),
                wakeup.source.as_str(),
                wakeup.prompt,
                repeating,
                wakeup.id
            ))
            .with_metadata(json!({
                "wakeup_id": wakeup.id,
                "next_at": wakeup.next_at,
                "every_sec": wakeup.every_sec,
                "after_sec": wakeup.after_sec,
                "source": wakeup.source.as_str(),
            })))
        }
        Err(message) => Ok(ToolOutput::err(message)),
    }
}

pub async fn execute_list(_args: Value, ctx: &ExecCtx) -> Result<ToolOutput> {
    let session_id = match session_id(ctx) {
        Ok(id) => id,
        Err(message) => return Ok(ToolOutput::err(message)),
    };
    let pool = match pool(ctx) {
        Ok(pool) => pool,
        Err(message) => return Ok(ToolOutput::err(message)),
    };
    match background_tasks::list_wakeups(&pool, &session_id).await {
        Ok(wakeups) if wakeups.is_empty() => Ok(ToolOutput::ok("本会话没有定时唤醒。")),
        Ok(wakeups) => {
            let mut content = String::from("本会话的定时唤醒：\n");
            for wakeup in &wakeups {
                content.push_str(&format!(
                    "- {} [{}] {} | 提示 {} | 下次 {} | 已触发 {} | 来源 {}\n",
                    wakeup.id,
                    wakeup.status,
                    wakeup.cadence(),
                    wakeup.prompt,
                    wakeup.next_at,
                    wakeup.fire_count,
                    wakeup.source.as_str()
                ));
            }
            Ok(ToolOutput::ok(content))
        }
        Err(message) => Ok(ToolOutput::err(message)),
    }
}

pub async fn execute_cancel(args: Value, ctx: &ExecCtx) -> Result<ToolOutput> {
    let args: CancelArgs = match serde_json::from_value(args) {
        Ok(args) => args,
        Err(error) => return Ok(ToolOutput::err(format!("wakeup_cancel 参数错误：{error}"))),
    };
    let session_id = match session_id(ctx) {
        Ok(id) => id,
        Err(message) => return Ok(ToolOutput::err(message)),
    };
    let pool = match pool(ctx) {
        Ok(pool) => pool,
        Err(message) => return Ok(ToolOutput::err(message)),
    };
    match background_tasks::cancel_wakeup(&pool, &session_id, &args.wakeup_id).await {
        Ok(wakeup) => Ok(ToolOutput::ok(format!(
            "定时唤醒 {} 现在是 [{}]，不会再触发。",
            wakeup.id, wakeup.status
        ))),
        Err(message) => Ok(ToolOutput::err(message)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wakeup_tools_are_advertised_with_bounded_intervals() {
        for definition in [
            schedule_definition(),
            list_definition(),
            cancel_definition(),
        ] {
            assert_eq!(definition.function.parameters["type"], "object");
        }
        let schedule = schedule_definition();
        assert!(schedule.function.name.eq("schedule_wakeup"));
        let properties = &schedule.function.parameters["properties"];
        assert_eq!(properties["after_sec"]["minimum"], MIN_WAKEUP_SECS);
        assert_eq!(properties["every_sec"]["maximum"], MAX_WAKEUP_SECS);
        assert!(schedule.function.description.contains("wakeup_cancel"));
    }

    #[test]
    fn cadence_text_distinguishes_one_shot_from_repeating() {
        assert_eq!(cadence_text(Some(300), None), "每 300 秒");
        assert_eq!(cadence_text(None, Some(300)), "300 秒后（一次性）");
    }

    #[tokio::test]
    async fn m314_model_cannot_create_a_timer_even_with_both_intervals() {
        let db = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        let mut ctx = ExecCtx::new(std::env::current_dir().unwrap(), Some(db.clone()));
        ctx.session_id = Some("synthetic-ownerless".into());
        for source in ["agent_decided", "user_requested"] {
            let result = execute_schedule(
                json!({"prompt": "等待本地环境恢复", "source": source, "after_sec": 120, "every_sec": 300}),
                &ctx,
            ).await.unwrap();
            assert!(result.is_error, "{source}: {}", result.content);
        }
        assert!(background_tasks::list_wakeups(&db, "synthetic-ownerless").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn m314_explicit_reminder_with_both_fields_uses_after_sec_and_explains_it() {
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at) VALUES ('synthetic-reminder','fixture','.','model',1,1);
            INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('reminder-root','synthetic-reminder','user','两分钟后提醒我核对会议纪要',1)")
            .execute(&db).await.unwrap();
        let mut ctx = ExecCtx::new(std::env::current_dir().unwrap(), Some(db.clone()));
        ctx.session_id = Some("synthetic-reminder".into());
        ctx.root_turn_id = Some("reminder-root".into());
        let out = execute_schedule(
            json!({"prompt": "提醒我核对会议纪要", "source": "user_requested", "after_sec": 120, "every_sec": 300}),
            &ctx,
        )
        .await
        .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("忽略 every_sec"), "{}", out.content);
        let reminders = background_tasks::list_wakeups(&db, "synthetic-reminder").await.unwrap();
        assert_eq!(reminders.len(), 1);
        assert_eq!((reminders[0].after_sec, reminders[0].every_sec), (Some(120), None));
        sqlx::query("INSERT INTO thin_system_wake_roots VALUES ('reminder-root')").execute(&db).await.unwrap();
        let denied = execute_schedule(json!({"prompt":"提醒我核对会议纪要","source":"user_requested","after_sec":120}), &ctx).await.unwrap();
        assert!(denied.is_error, "system wake must not authorize a reminder");
        assert_eq!(background_tasks::list_wakeups(&db, "synthetic-reminder").await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn scheduling_without_a_session_is_refused_with_a_readable_sentence() {
        let dir = std::env::temp_dir().join(format!("cf-bg-wakeup-nosession-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ctx = ExecCtx::new(dir.clone(), None);
        let out = execute_schedule(json!({ "prompt": "检查状态", "every_sec": 300 }), &ctx)
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("session_id"), "{}", out.content);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
