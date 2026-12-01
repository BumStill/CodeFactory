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
    definition("pm_create_work_item","在当前项目台账创建工作项（仅项目 PM）。",json!({"client_key":{"type":"string"},"title":{"type":"string"},"specification":{"type":"string"},"specification_path":{"type":"string"},"priority":{"type":"integer"}}),&["client_key","title"]),
    definition("pm_update_work_item","更新当前项目工作项状态和证据（仅项目 PM）。",json!({"work_item_id":{"type":"string"},"status":{"type":"string","enum":["queued","running","blocked","review","done","failed"]},"pull_request":{"type":"string"},"acceptance_evidence":{"type":"string"}}),&["work_item_id","status"]),
    definition("pm_start_worker","为工作项启动有界权限的工作会话（仅项目 PM）。",json!({"work_item_id":{"type":"string"},"client_key":{"type":"string"},"permission_mode":{"type":"string","enum":["safe","standard","trusted"]}}),&["work_item_id","client_key"]),
    definition("pm_message_worker","向工作会话持久排队消息（仅项目 PM）。",json!({"work_item_id":{"type":"string"},"client_key":{"type":"string"},"message":{"type":"string"}}),&["work_item_id","client_key","message"]),
    definition("pm_worker_status","读取工作会话与台账状态（仅项目 PM）。",json!({"work_item_id":{"type":"string"}}),&["work_item_id"]),
    definition("pm_stop_worker","紧急停止工作会话并标记阻塞（仅项目 PM）。",json!({"work_item_id":{"type":"string"},"reason":{"type":"string"}}),&["work_item_id","reason"]),
] }

async fn pm_context(ctx: &ExecCtx) -> std::result::Result<(sqlx::SqlitePool,String),ToolOutput> {
    let db=ctx.db.clone().ok_or_else(||ToolOutput::err("PM runtime database is unavailable"))?;
    let session=ctx.session_id.clone().ok_or_else(||ToolOutput::err("PM tools require a persisted PM session"))?;
    let exists:i64=sqlx::query_scalar("SELECT COUNT(*) FROM project_pm_sessions WHERE session_id=?").bind(&session).fetch_one(&db).await.map_err(|e|ToolOutput::err(e.to_string()))?;
    if exists!=1 { return Err(ToolOutput::err("PM tools are available only in the project's PM conversation")); }
    Ok((db,session))
}
fn text(value:&Value,key:&str)->std::result::Result<String,ToolOutput>{ value.get(key).and_then(Value::as_str).filter(|v|!v.trim().is_empty()).map(str::to_string).ok_or_else(||ToolOutput::err(format!("{key} must be a non-empty string"))) }

pub async fn execute(name:&str,args:Value,ctx:&ExecCtx)->crate::errors::Result<ToolOutput>{
    let (db,pm)=match pm_context(ctx).await { Ok(v)=>v,Err(e)=>return Ok(e) };
    let result:std::result::Result<Value,crate::errors::AppError>=async{
        match name {
            "pm_create_work_item"=>{let item=crate::commands::pm_runtime::create_work_item(&db,&pm,&text(&args,"client_key").map_err(|e|crate::errors::AppError::Other(e.content))?,&text(&args,"title").map_err(|e|crate::errors::AppError::Other(e.content))?,args.get("specification").and_then(Value::as_str),args.get("specification_path").and_then(Value::as_str),args.get("priority").and_then(Value::as_i64).unwrap_or(0)).await?; crate::commands::pm_runtime::schedule_next(&db,&pm).await?; Ok(serde_json::to_value(item).unwrap())},
            "pm_start_worker"=>Ok(serde_json::to_value(crate::commands::pm_runtime::start_worker(&db,&pm,&text(&args,"work_item_id").map_err(|e|crate::errors::AppError::Other(e.content))?,&text(&args,"client_key").map_err(|e|crate::errors::AppError::Other(e.content))?,args.get("permission_mode").and_then(Value::as_str)).await?).unwrap()),
            "pm_message_worker"=>Ok(json!({"message_id":crate::commands::pm_runtime::message_worker(&db,&pm,&text(&args,"work_item_id").map_err(|e|crate::errors::AppError::Other(e.content))?,&text(&args,"client_key").map_err(|e|crate::errors::AppError::Other(e.content))?,&text(&args,"message").map_err(|e|crate::errors::AppError::Other(e.content))?).await?})),
            "pm_worker_status"=>Ok(serde_json::to_value(crate::commands::pm_runtime::worker_status(&db,&pm,&text(&args,"work_item_id").map_err(|e|crate::errors::AppError::Other(e.content))?).await?).unwrap()),
            "pm_stop_worker"=>{let item=text(&args,"work_item_id").map_err(|e|crate::errors::AppError::Other(e.content))?; let reason=text(&args,"reason").map_err(|e|crate::errors::AppError::Other(e.content))?; let worker:String=sqlx::query_scalar("SELECT worker_session_id FROM pm_work_items WHERE id=? AND pm_session_id=?").bind(&item).bind(&pm).fetch_one(&db).await?; crate::commands::pm_runtime::worker_transition(&db,&worker,"blocked",Some(&reason)).await?; crate::agent::objective::ObjectiveStore::new(db.clone()).request_chat_session_cancel(&worker).await.map_err(|e|crate::errors::AppError::Other(e.to_string()))?; Ok(serde_json::to_value(crate::commands::pm_runtime::worker_status(&db,&pm,&item).await?).unwrap())},
            "pm_update_work_item"=>{let item=text(&args,"work_item_id").map_err(|e|crate::errors::AppError::Other(e.content))?; let status=args.get("status").and_then(Value::as_str).unwrap_or("blocked"); let detail=args.get("acceptance_evidence").and_then(Value::as_str); let worker:Option<String>=sqlx::query_scalar("SELECT worker_session_id FROM pm_work_items WHERE id=? AND pm_session_id=?").bind(&item).bind(&pm).fetch_optional(&db).await?; if let Some(worker)=worker {crate::commands::pm_runtime::worker_transition(&db,&worker,status,detail).await?;} else {sqlx::query("UPDATE pm_work_items SET status=?,pull_request=COALESCE(?,pull_request),acceptance_evidence=COALESCE(?,acceptance_evidence),updated_at=? WHERE id=? AND pm_session_id=?").bind(status).bind(args.get("pull_request").and_then(Value::as_str)).bind(detail).bind(chrono::Utc::now().timestamp_millis()).bind(item).bind(&pm).execute(&db).await?;} Ok(serde_json::to_value(crate::commands::pm_runtime::snapshot(&db,&pm).await?).unwrap())},
            _=>Ok(json!({"error":"unknown PM tool"}))
        }
    }.await;
    Ok(match result {Ok(v)=>ToolOutput::ok(serde_json::to_string_pretty(&v).unwrap()),Err(e)=>ToolOutput::err(e.to_string())})
}
