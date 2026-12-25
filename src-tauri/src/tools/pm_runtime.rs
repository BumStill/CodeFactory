// SPDX-License-Identifier: Apache-2.0
//! PM1-R3: tools executable only from the durable PM session for this project.

use serde_json::{json, Value};
use crate::openrouter::types::{FunctionDefinition, ToolDefinition};
use crate::tools::{ExecCtx, ToolOutput};

fn definition(name: &str, description: &str, properties: Value, required: &[&str]) -> ToolDefinition {
    ToolDefinition { r#type: "function".into(), function: FunctionDefinition {
        name: name.into(), description: description.into(), parameters: json!({
            "type":"object", "properties":properties, "required":required,
            "additionalProperties":false
        })
    }}
}
pub fn definitions() -> Vec<ToolDefinition> { vec![
    definition("pm_create_work_item","在指定本地仓库创建工作项（仅项目数字人）。",json!({"client_key":{"type":"string"},"title":{"type":"string"},"repo":{"type":"string","description":"现存本地仓库的绝对路径"},"specification":{"type":"string"},"specification_path":{"type":"string"},"priority":{"type":"integer"}}),&["client_key","title","repo"]),
    definition("pm_update_work_item","更新当前项目工作项状态和证据（仅项目 PM）。",json!({"work_item_id":{"type":"string"},"status":{"type":"string","enum":["queued","running","blocked","review","done","failed"]},"pull_request":{"type":"string"},"acceptance_evidence":{"type":"string"}}),&["work_item_id","status"]),
    definition("pm_start_worker","为工作项启动有界权限的工作会话（仅项目 PM）。",json!({"work_item_id":{"type":"string"},"client_key":{"type":"string"},"permission_mode":{"type":"string","enum":["safe","standard","trusted"]}}),&["work_item_id","client_key"]),
    definition("pm_message_worker","向工作会话持久排队消息（仅项目 PM）。",json!({"work_item_id":{"type":"string"},"client_key":{"type":"string"},"message":{"type":"string"}}),&["work_item_id","client_key","message"]),
    definition("pm_worker_status","读取工作会话与台账状态（仅项目 PM）。",json!({"work_item_id":{"type":"string"}}),&["work_item_id"]),
    definition("pm_stop_worker","紧急停止工作会话并标记阻塞（仅项目 PM）。",json!({"work_item_id":{"type":"string"},"reason":{"type":"string"}}),&["work_item_id","reason"]),
] }

pub fn observation_definition() -> ToolDefinition {
    definition("pm_observe", "只读查证：查询已登记的工作台账、仓库分支或 GitHub PR 与检查。", json!({
        "subject": {"type":"string","enum":["ledger","git_head","github_pr"]},
        "repo": {"type":"string","description":"本地仓库绝对路径"},
        "number": {"type":"integer","minimum":1,"description":"GitHub PR 编号"}
    }), &["subject"])
}

async fn observe(db: &sqlx::SqlitePool, pm: &str, args: &Value) -> crate::errors::Result<Value> {
    use crate::errors::AppError;
    let subject = text(args, "subject").map_err(|e| AppError::Other(e.content))?;
    if subject == "ledger" {
        return Ok(json!(crate::commands::pm_runtime::snapshot(db, pm).await?));
    }
    let repo = text(args, "repo").map_err(|e| AppError::Other(e.content))?;
    let repo = std::path::Path::new(&repo);
    if !repo.is_absolute() || !repo.is_dir() {
        return Err(AppError::Other("repo must be an existing local directory".into()));
    }
    match subject.as_str() {
        "git_head" => {
            let repo = git2::Repository::discover(repo).map_err(|e| AppError::Other(e.to_string()))?;
            let head = repo.head().map_err(|e| AppError::Other(e.to_string()))?;
            Ok(json!({"head": head.target().map(|oid| oid.to_string()), "reference": head.name()}))
        }
        "github_pr" => {
            use crate::util::no_window::NoWindow;
            let number = args.get("number").and_then(Value::as_u64).filter(|n| *n > 0)
                .ok_or_else(|| AppError::Other("number must be a positive PR number".into()))?;
            let mut child = tokio::process::Command::from(std::process::Command::new("gh").no_window());
            child.current_dir(repo).kill_on_drop(true).env("GH_PROMPT_DISABLED", "1").env("GH_PAGER", "cat")
                .args(["pr", "view", &number.to_string(), "--json", "number,state,headRefOid,statusCheckRollup,url"]);
            let output = tokio::time::timeout(std::time::Duration::from_secs(20), child.output()).await
                .map_err(|_| AppError::Other("GitHub observation timed out".into()))?
                .map_err(|e| AppError::Other(e.to_string()))?;
            if !output.status.success() { return Err(AppError::Other("GitHub PR observation failed".into())); }
            serde_json::from_slice(&output.stdout).map_err(|e| AppError::Other(e.to_string()))
        }
        _ => Err(AppError::Other("unknown observation subject".into())),
    }
}

async fn pm_context(ctx: &ExecCtx) -> std::result::Result<(sqlx::SqlitePool,String),ToolOutput> {
    let db=ctx.db.clone().ok_or_else(||ToolOutput::err("PM runtime database is unavailable"))?;
    let session=ctx.session_id.clone().ok_or_else(||ToolOutput::err("PM tools require a persisted PM session"))?;
    let exists:i64=sqlx::query_scalar("SELECT COUNT(*) FROM project_pm_sessions WHERE session_id=? AND merged_into IS NULL").bind(&session).fetch_one(&db).await.map_err(|e|ToolOutput::err(e.to_string()))?;
    if exists!=1 { return Err(ToolOutput::err("PM tools are available only in the project's PM conversation")); }
    Ok((db,session))
}
fn text(value:&Value,key:&str)->std::result::Result<String,ToolOutput>{ value.get(key).and_then(Value::as_str).filter(|v|!v.trim().is_empty()).map(str::to_string).ok_or_else(||ToolOutput::err(format!("{key} must be a non-empty string"))) }

pub(crate) async fn turn_attachment_links(ctx: &ExecCtx) -> crate::errors::Result<String> {
    let (Some(db), Some(session), Some(root)) = (&ctx.db, &ctx.session_id, &ctx.root_turn_id) else {
        return Ok(String::new());
    };
    let content: Option<String> = sqlx::query_scalar("SELECT content FROM messages WHERE id=? AND session_id=? AND role='user'")
        .bind(root).bind(session).fetch_optional(db).await?;
    Ok(content.as_deref().map(attachment_links).unwrap_or_default())
}

// Reuse the chat composer's file:// links so the same local objects are
// resolved by the normal message and model paths, without copying contents.
fn attachment_links(content: &str) -> String {
    static LINKS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"!?\[[^\]\r\n]*\]\((?:<file://[^>\r\n]+>|file://[^)\r\n]+)\)").expect("valid attachment pattern")
    });
    LINKS.find_iter(content).map(|link| link.as_str()).collect::<Vec<_>>().join("\n")
}

pub async fn execute(name:&str,args:Value,ctx:&ExecCtx)->crate::errors::Result<ToolOutput>{
    let (db,pm)=match pm_context(ctx).await { Ok(v)=>v,Err(e)=>return Ok(e) };
    let result:std::result::Result<Value,crate::errors::AppError>=async{
        match name {
            "pm_create_work_item"=>{let (item,inserted)=crate::commands::pm_runtime::create_with_links(&db,&pm,&text(&args,"repo").map_err(|e|crate::errors::AppError::Other(e.content))?,&text(&args,"client_key").map_err(|e|crate::errors::AppError::Other(e.content))?,&text(&args,"title").map_err(|e|crate::errors::AppError::Other(e.content))?,args.get("specification").and_then(Value::as_str),args.get("specification_path").and_then(Value::as_str),args.get("priority").and_then(Value::as_i64).unwrap_or(0),&turn_attachment_links(ctx).await?).await?; if inserted { crate::commands::pm_runtime::schedule_next(&db,&pm).await?; } Ok(serde_json::to_value(item).unwrap())},
            "pm_start_worker"=>Ok(serde_json::to_value(crate::commands::pm_runtime::start_worker_with_links(&db,&pm,&text(&args,"work_item_id").map_err(|e|crate::errors::AppError::Other(e.content))?,&text(&args,"client_key").map_err(|e|crate::errors::AppError::Other(e.content))?,args.get("permission_mode").and_then(Value::as_str), &turn_attachment_links(ctx).await?).await?).unwrap()),
            "pm_message_worker"=>Ok(json!({"message_id":crate::commands::pm_runtime::message_worker(&db,&pm,&text(&args,"work_item_id").map_err(|e|crate::errors::AppError::Other(e.content))?,&text(&args,"client_key").map_err(|e|crate::errors::AppError::Other(e.content))?,&format!("{}\n\n{}", text(&args,"message").map_err(|e|crate::errors::AppError::Other(e.content))?, turn_attachment_links(ctx).await?)).await?})),
            "pm_observe" => observe(&db, &pm, &args).await,
            "pm_worker_status"=>Ok(serde_json::to_value(crate::commands::pm_runtime::worker_status(&db,&pm,&text(&args,"work_item_id").map_err(|e|crate::errors::AppError::Other(e.content))?).await?).unwrap()),
            "pm_stop_worker" => {
                let item = text(&args, "work_item_id").map_err(|e| crate::errors::AppError::Other(e.content))?;
                let reason = text(&args, "reason").map_err(|e| crate::errors::AppError::Other(e.content))?;
                let worker: String = sqlx::query_scalar("SELECT worker_session_id FROM pm_work_items WHERE id=? AND pm_session_id=?")
                    .bind(&item).bind(&pm).fetch_one(&db).await?;
                // A PM notification failure must never prevent the durable cancellation request.
                let transition = crate::commands::pm_runtime::stop_worker(&db, &worker, &reason).await;
                crate::agent::objective::ObjectiveStore::new(db.clone()).request_chat_session_cancel(&worker)
                    .await.map_err(|e| crate::errors::AppError::Other(e.to_string()))?;
                transition?;
                Ok(serde_json::to_value(crate::commands::pm_runtime::worker_status(&db, &pm, &item).await?).unwrap())
            }
            "pm_update_work_item"=>{let item=text(&args,"work_item_id").map_err(|e|crate::errors::AppError::Other(e.content))?; let status=args.get("status").and_then(Value::as_str).unwrap_or("blocked"); let detail=args.get("acceptance_evidence").and_then(Value::as_str); let worker:Option<String>=sqlx::query_scalar("SELECT worker_session_id FROM pm_work_items WHERE id=? AND pm_session_id=?").bind(&item).bind(&pm).fetch_optional(&db).await?; if let Some(worker)=worker {crate::commands::pm_runtime::worker_transition(&db,&worker,status,detail).await?;} else {sqlx::query("UPDATE pm_work_items SET status=?,pull_request=COALESCE(?,pull_request),acceptance_evidence=COALESCE(?,acceptance_evidence),updated_at=? WHERE id=? AND pm_session_id=?").bind(status).bind(args.get("pull_request").and_then(Value::as_str)).bind(detail).bind(chrono::Utc::now().timestamp_millis()).bind(item).bind(&pm).execute(&db).await?;} Ok(serde_json::to_value(crate::commands::pm_runtime::snapshot(&db,&pm).await?).unwrap())},
            _=>Ok(json!({"error":"unknown PM tool"}))
        }
    }.await;
    Ok(match result {Ok(v)=>ToolOutput::ok(serde_json::to_string_pretty(&v).unwrap()),Err(e)=>ToolOutput::err(e.to_string())})
}
