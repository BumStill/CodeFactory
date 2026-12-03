// SPDX-License-Identifier: Apache-2.0
//! M285 guard around the legacy thin delivery engine.

use serde_json::Value;

use super::{ExecCtx, ToolOutput};
use crate::config::settings::DeliveryCeiling;

mod delivery {
    pub(crate) use crate::tools::delivery::*;
}

#[path = "delivery_thin.rs"]
mod legacy;

#[cfg(test)]
pub(crate) fn m232_deliver_fixture(cwd: &std::path::Path) -> Value {
    legacy::m232_deliver_fixture(cwd)
}

fn blocked_marker_head(pr: &Value) -> Option<&str> {
    pr.get("comments")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|comment| comment.get("body").and_then(Value::as_str))
        .find_map(|body| {
            let marker = body.split("<!-- merge-queue:blocked head=").nth(1)?;
            marker.split_whitespace().next()
        })
}

fn blocked_head_is_stale(pr: &Value, local_head: &str, has_local_changes: bool) -> bool {
    let remote_head = pr.get("headRefOid").and_then(Value::as_str).unwrap_or_default();
    blocked_marker_head(pr).is_some_and(|blocked| {
        blocked != remote_head || has_local_changes || local_head != remote_head
    })
}

async fn manual_arm_removal(ctx: &ExecCtx, pr: &Value) -> crate::errors::Result<Option<(i64, String)>> {
    let (Some(db), Some(session), Some(number)) = (&ctx.db, &ctx.session_id, pr["number"].as_i64()) else { return Ok(None); };
    // The label snapshot alone cannot distinguish a human from the assistant
    // using the same gh credentials. Require a timeline event and local audit.
    let endpoint = format!("repos/{{owner}}/{{repo}}/issues/{number}/events?per_page=100");
    let raw = crate::agent::delivery::bounded_delivery_output(
        crate::agent::delivery::dev_command_in("gh", &ctx.cwd).current_dir(&ctx.cwd)
            .args(["api", "--paginate", "--slurp", &endpoint]),
    );
    let Ok(raw) = raw else {
        return Err(crate::errors::AppError::ToolArgument("无法核对 armed 标签移除记录；系统自动重试/自愈：暂不重新打标。".into()));
    };
    let pages: Vec<Vec<Value>> = serde_json::from_str(&raw)?;
    let Some(event) = pages.iter().flatten().rev().find(|event| {
        matches!(event["event"].as_str(), Some("labeled" | "unlabeled"))
            && event["label"]["name"] == "merge-queue: armed"
    }) else { return Ok(None); };
    if event["event"] != "unlabeled" || event["actor"]["type"] != "User"
        || !event["performed_via_github_app"].is_null() || blocked_marker_head(pr).is_some() {
        return Ok(None);
    }
    let (Some(event_id), Some(actor), Some(at)) = (event["id"].as_i64(), event["actor"]["login"].as_str(),
        event["created_at"].as_str().and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())) else { return Ok(None); };
    let at = at.timestamp_millis();
    let matching: Option<String> = sqlx::query_scalar("SELECT t.id FROM tool_calls t JOIN messages m ON m.id=t.message_id WHERE m.session_id=? AND t.created_at BETWEEN ? AND ? AND t.arguments LIKE '%--remove-label%' AND t.arguments LIKE '%merge-queue: armed%' ORDER BY t.created_at DESC LIMIT 1")
        .bind(session).bind(at - 300_000).bind(at + 300_000).fetch_optional(db).await?;
    if let Some(tool_call) = matching {
        tracing::info!(%session, number, event_id, %tool_call, "armed removal matched a session tool call");
        return Ok(None);
    }
    Ok(Some((event_id, actor.to_owned())))
}

async fn guarded_args(args: &Value, ctx: &ExecCtx, ceiling: DeliveryCeiling) -> crate::errors::Result<(Value, bool)> {
    let mut guarded = args.clone();
    let branch = match crate::agent::delivery::git(&ctx.cwd, &["branch", "--show-current"]) {
        Ok(branch) if !branch.trim().is_empty() => branch,
        _ => return Ok((guarded, false)),
    };
    let raw = match crate::agent::delivery::bounded_delivery_output(
        crate::agent::delivery::dev_command_in("gh", &ctx.cwd).current_dir(&ctx.cwd).args([
            "pr", "list", "--head", &branch, "--state", "open", "--json",
            "number,title,body,isDraft,labels,headRefOid,comments",
        ]),
    ) {
        Ok(raw) => raw,
        Err(_) => return Ok((guarded, false)),
    };
    let prs: Vec<Value> = serde_json::from_str(&raw).unwrap_or_default();
    let Some(pr) = prs.first() else { return Ok((guarded, true)); };
    let is_draft = pr["isDraft"].as_bool().unwrap_or(false);
    let is_armed = pr["labels"].as_array().is_some_and(|labels| {
        labels.iter().any(|label| label["name"] == "merge-queue: armed")
    });
    let has_hold = pr["labels"].as_array().is_some_and(|labels| {
        labels.iter().any(|label| label["name"] == "merge-queue: hold")
    });
    if has_hold {
        return Err(crate::errors::AppError::ToolArgument(
            "PR 带有 merge-queue: hold；未转 ready、未打 armed、未改写标题或正文。人工合并阻断由人工/编排方解除。".into(),
        ));
    }
    let has_blocked = pr["labels"].as_array().is_some_and(|labels| {
        labels.iter().any(|label| {
            label["name"].as_str().is_some_and(|name| name.starts_with("merge-queue: blocked"))
        })
    });
    if has_blocked {
        let local_head = crate::agent::delivery::git(&ctx.cwd, &["rev-parse", "HEAD"])
            .unwrap_or_default();
        let has_local_changes = crate::agent::delivery::git(&ctx.cwd, &["status", "--porcelain"])
            .is_ok_and(|status| !status.trim().is_empty());
        if !blocked_head_is_stale(pr, local_head.trim(), has_local_changes) {
            return Err(crate::errors::AppError::ToolArgument(
                "merge-queue: blocked 对应当前 head；未打 armed、未移除标签，等待队列重新判定。系统自动重试/自愈：修复失败检查并产生新 head 后继续交付。".into(),
            ));
        }
        if let Some(obj) = guarded.as_object_mut() {
            obj.insert("clear_stale_blocked".into(), Value::Bool(true));
        }
    }
    let (prior_ceiling, newly_authorized) = if let (Some(db), Some(session)) = (&ctx.db, &ctx.session_id) {
        let prior = sqlx::query_scalar::<_, String>("SELECT ceiling FROM thin_delivery_refs WHERE session_id=?")
            .bind(session)
            .fetch_optional(db)
            .await?;
        let authorized = sqlx::query_scalar::<_, i64>("SELECT delivery_authorized FROM sessions WHERE id=?")
            .bind(session)
            .fetch_optional(db)
            .await?
            .unwrap_or(0) != 0;
        (prior, authorized)
    } else {
        (None, false)
    };
    let recorded_revocation = prior_ceiling
        .as_deref()
        .is_some_and(super::delivery_m285_policy::ceiling_records_revocation);
    if recorded_revocation && !newly_authorized {
        // 记录一次撤回事实（带时间戳），供心跳/重启后尊重
        if let (Some(db), Some(session)) = (&ctx.db, &ctx.session_id) {
            let _ = sqlx::query("CREATE TABLE IF NOT EXISTS thin_delivery_revocations(session_id TEXT PRIMARY KEY, pr_number INTEGER NOT NULL, revoked_at INTEGER NOT NULL, kind TEXT NOT NULL)").execute(db).await;
            let now = chrono::Utc::now().timestamp_millis();
            let number = pr["number"].as_i64().unwrap_or(0);
            let _ = sqlx::query("INSERT INTO thin_delivery_revocations(session_id,pr_number,revoked_at,kind) VALUES (?,?,?,?) ON CONFLICT(session_id) DO UPDATE SET pr_number=excluded.pr_number,revoked_at=excluded.revoked_at,kind=excluded.kind")
                .bind(session)
                .bind(number)
                .bind(now)
                .bind("recorded_revocation")
                .execute(db).await;
        }
        return Err(crate::errors::AppError::ToolArgument(format!(
            "合并授权此前已由用户撤回；当前上限为 {}。需要用户新的明确授权，系统不会重复打标。",
            ceiling.label()
        )));
    }
    let was_merge_authorized = prior_ceiling
        .as_deref()
        .is_some_and(super::delivery_m285_policy::ceiling_was_merge_authorized);
    let manual_removal = if was_merge_authorized && !is_armed && !is_draft && ceiling.rank() >= DeliveryCeiling::ThroughMerge.rank() {
        manual_arm_removal(ctx, pr).await?
    } else { None };
    if let Some(reason) = super::delivery_m285_policy::existing_pr_merge_refusal(
        is_draft, manual_removal.is_some(), is_armed, ceiling,
    ) {
        // Draft is still a delivery gate, but a snapshot is not evidence of a
        // human revoking authorization. Only an attributed unlabel is durable.
        if let (Some(db), Some(session), Some((event_id, actor))) = (&ctx.db, &ctx.session_id, manual_removal) {
            let mut tx = crate::storage::db::begin_write(db).await?;
            let marker = format!("revoked:{}", prior_ceiling.as_deref().unwrap_or(ceiling.label()));
            sqlx::query("UPDATE thin_delivery_refs SET ceiling=? WHERE session_id=?")
                .bind(&marker)
                .bind(session)
                .execute(&mut *tx)
                .await?;
            // 记录撤回事实与时间戳
            sqlx::query("CREATE TABLE IF NOT EXISTS thin_delivery_revocations(session_id TEXT PRIMARY KEY, pr_number INTEGER NOT NULL, revoked_at INTEGER NOT NULL, kind TEXT NOT NULL)").execute(&mut *tx).await?;
            let now = chrono::Utc::now().timestamp_millis();
            let number = pr["number"].as_i64().unwrap_or(0);
            sqlx::query("INSERT INTO thin_delivery_revocations(session_id,pr_number,revoked_at,kind) VALUES (?,?,?,?) ON CONFLICT(session_id) DO UPDATE SET pr_number=excluded.pr_number,revoked_at=excluded.revoked_at,kind=excluded.kind")
                .bind(session).bind(number).bind(now).bind("armed_removed")
                .execute(&mut *tx).await?;
            sqlx::query("UPDATE sessions SET delivery_authorized=0,delivery_ceiling=NULL WHERE id=?")
                .bind(session).execute(&mut *tx).await?;
            tx.commit().await?;
            tracing::info!(%session, number, event_id, %actor, "recorded attributed manual armed removal");
        }
        return Err(crate::errors::AppError::ToolArgument(reason));
    }
    if pr["title"].as_str().is_some() || pr["body"].as_str().is_some() {
        // F6/F7: default to preserving remote title/body on PR reuse.
        let explicit_update = args
            .get("update_pr_body")
            .and_then(Value::as_str)
            .is_some_and(|mode| matches!(mode, "append" | "replace"));
        if explicit_update {
            // Allow an explicit evidence update: append or replace the body while keeping the title.
            if let Some(obj) = guarded.as_object_mut() {
                if let Some(local) = obj.get("body").and_then(Value::as_str) {
                    let remote = pr["body"].as_str().unwrap_or("");
                    let merged = if args["update_pr_body"].as_str() == Some("append") {
                        if remote.trim().is_empty() { local.to_string() } else { format!("{remote}\n\n{local}") }
                    } else {
                        // replace
                        local.to_string()
                    };
                    obj.insert("body".into(), Value::String(merged));
                }
                // Never change an existing title here; let legacy path improve only unusable titles.
                obj.remove("title");
            }
        } else if let Some(obj) = guarded.as_object_mut() {
            // No explicit update requested: strip both fields so the legacy path does not overwrite maintainer edits.
            obj.remove("title");
            obj.remove("body");
        }
    }
    Ok((guarded, true))
}

pub(super) async fn execute(
    args: &Value,
    ctx: &ExecCtx,
    authorized_ceiling: DeliveryCeiling,
    excludes: &[String],
) -> crate::errors::Result<ToolOutput> {
    let requested = args.get("ceiling").and_then(Value::as_str).and_then(DeliveryCeiling::from_label);
    let mut ceiling = super::delivery_m285_policy::effective_delivery_ceiling(authorized_ceiling, requested);
    let (guarded, pr_checked) = guarded_args(args, ctx, ceiling).await?;
    // F3：无法读取 PR 状态时不得打 armed/转 ready —— 本次执行降级为 pr_only
    if !pr_checked && ceiling.rank() >= DeliveryCeiling::ThroughMerge.rank() {
        ceiling = DeliveryCeiling::PrOnly;
    }
    legacy::execute(&guarded, ctx, ceiling, excludes).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_blocked_marker_requires_a_new_or_changed_head() {
        let pr = serde_json::json!({
            "headRefOid": "head-a",
            "comments": [{"body": "<!-- merge-queue:blocked head=head-a at=2026-11-27T00:00:00Z -->"}]
        });
        assert!(!blocked_head_is_stale(&pr, "head-a", false));
        assert!(blocked_head_is_stale(&pr, "head-b", false));
        assert!(blocked_head_is_stale(&pr, "head-a", true));
        let old = serde_json::json!({
            "headRefOid": "head-b",
            "comments": [{"body": "<!-- merge-queue:blocked head=head-a at=2026-11-27T00:00:00Z -->"}]
        });
        assert!(blocked_head_is_stale(&old, "head-b", false));
    }

    #[test]
    fn persisted_merge_ceiling_marks_prior_authorization() {
        assert!(super::super::delivery_m285_policy::ceiling_was_merge_authorized("ThroughRelease"));
        assert!(!super::super::delivery_m285_policy::ceiling_was_merge_authorized("revoked:ThroughRelease"));
    }
}
