// SPDX-License-Identifier: Apache-2.0
//! Observe delivery left behind by an ended session. Never hold a DB writer across gh.
use crate::util::no_window::NoWindow;
use sqlx::SqlitePool;
use std::time::Duration;

#[derive(Debug, PartialEq, sqlx::FromRow)]
struct Candidate {
    id: String,
    revision: i64,
    root: String,
    branch: String,
    number: Option<i64>,
    requested_acceptance: String,
    ceiling: Option<String>,
    expected_head: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
struct Evidence {
    number: i64,
    merged: bool,
    head: String,
}
// The session ref is only attributable without a workspace if this is its only delivery.
// Use the same durable exclusion for discovery and the in-transaction recheck.
const ELIGIBLE: &str = r#"
    SELECT o.id,o.revision,o.requested_acceptance,r.ceiling,
           coalesce(nullif(o.head_sha,''),nullif(w.head_sha,'')) expected_head,
           coalesce(w.repo_root,s.cwd) root,coalesce(w.branch_name,r.branch) branch,
           coalesce(r.pr_number,w.canonical_pr_number) number
    FROM objectives o
    JOIN thin_session_state t ON t.session_id=o.session_id AND t.state='ended'
    JOIN sessions s ON s.id=o.session_id
    LEFT JOIN execution_workspaces w ON w.objective_id=o.id
    LEFT JOIN thin_delivery_refs r ON r.session_id=o.session_id AND (
        r.branch=w.branch_name OR (w.id IS NULL AND NOT EXISTS(
            SELECT 1 FROM objectives other WHERE other.session_id=o.session_id
            AND other.kind='delivery' AND other.id<>o.id)))
    WHERE o.kind='delivery' AND o.status NOT IN ('completed','cancelled','failed','legacy_orphan')
      AND o.lease_owner IS NULL AND o.lease_expires_at IS NULL AND w.lease_owner IS NULL
      AND (w.id IS NOT NULL OR r.pr_number>0)
      AND (r.pr_number IS NULL OR w.canonical_pr_number IS NULL OR r.pr_number=w.canonical_pr_number)
      AND NOT EXISTS (
          SELECT 1 FROM objective_events e WHERE e.objective_id=o.id AND e.event_type='pr_merged'
            AND json_valid(e.detail_json) AND json_extract(e.detail_json,'$.source')='merged_pr_reconcile'
            AND json_extract(e.detail_json,'$.branch')=coalesce(w.branch_name,r.branch)
            AND json_extract(e.detail_json,'$.pr_number')=coalesce(r.pr_number,w.canonical_pr_number,json_extract(e.detail_json,'$.pr_number'))
            AND json_extract(e.detail_json,'$.head_sha')=coalesce(nullif(o.head_sha,''),nullif(w.head_sha,''),json_extract(e.detail_json,'$.head_sha'))
            AND json_extract(e.detail_json,'$.requested_acceptance')=o.requested_acceptance
      )"#;
async fn candidates(db: &SqlitePool, after: &str) -> sqlx::Result<Vec<Candidate>> {
    sqlx::query_as(&format!("{ELIGIBLE} AND o.id>? ORDER BY o.id LIMIT 8"))
        .bind(after)
        .fetch_all(db)
        .await
}

async fn observe(c: &Candidate) -> Option<Evidence> {
    crate::util::github_cli::admit("merged_pr_reconcile", false).ok()?;
    let mut cmd = tokio::process::Command::new("gh").no_window();
    cmd.current_dir(&c.root)
        .kill_on_drop(true)
        .env_remove("GH_REPO")
        .env("GH_PROMPT_DISABLED", "1");
    if let Some(n) = c.number {
        cmd.args(["pr", "view", &n.to_string()]);
    } else {
        cmd.args([
            "pr", "list", "--state", "all", "--head", &c.branch, "--limit", "2",
        ]);
    }
    cmd.args([
        "--json",
        "number,state,headRefName,headRefOid,isCrossRepository",
    ]);
    let out = tokio::time::timeout(Duration::from_secs(20), cmd.output())
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let pr = if c.number.is_some() {
        &json
    } else {
        let [one] = json.as_array()?.as_slice() else {
            return None;
        };
        one
    };
    let n = pr["number"].as_i64()?;
    if n <= 0
        || c.number.is_some_and(|v| v != n)
        || pr["headRefName"].as_str()? != c.branch
        || pr["isCrossRepository"].as_bool()?
    {
        return None;
    }
    Some(Evidence {
        number: n,
        head: pr["headRefOid"].as_str()?.to_owned(),
        merged: match pr["state"].as_str()? {
            "MERGED" => true,
            "CLOSED" => false,
            _ => return None,
        },
    })
}
async fn settle(db: &SqlitePool, c: &Candidate, evidence: Option<Evidence>) -> anyhow::Result<()> {
    let Some(Evidence {
        number,
        merged,
        head,
    }) = evidence
    else {
        return Ok(());
    };
    if head.is_empty()
        || c.expected_head.as_ref().is_some_and(|sha| sha != &head)
        || c.number.is_some_and(|n| n != number)
    {
        return Ok(());
    }
    let mut tx = crate::storage::db::begin_write(db).await?;
    let fresh: Option<Candidate> = sqlx::query_as(&format!("{ELIGIBLE} AND o.id=?"))
        .bind(&c.id)
        .fetch_optional(&mut *tx)
        .await?;
    if fresh.as_ref() != Some(c) {
        return Ok(());
    }
    let now = chrono::Utc::now().timestamp_millis();
    let event = uuid::Uuid::new_v4().to_string();
    let reason = if merged {
        format!("PR #{number} 已合并")
    } else {
        format!("PR #{number} 已关闭，未合并")
    };
    // A PR observation is not a delivery receipt. Leave the owning workflow's
    // state, recovery schedule, evidence pointer and workspace entirely intact.
    let merge_only = matches!(c.requested_acceptance.as_str(), "merged" | "through_merge")
        && !matches!(
            c.ceiling.as_deref(),
            Some("through_release" | "ThroughRelease")
        );
    let detail = serde_json::json!({
        "source":"merged_pr_reconcile", "pr_number":number, "reason":reason,
        "head_sha":head, "branch":c.branch, "requested_acceptance":c.requested_acceptance
    });
    if merged && !merge_only {
        sqlx::query("INSERT INTO objective_events(id,objective_id,revision,event_type,status,decision_type,domain,detail_json,created_at) SELECT ?,id,revision,'pr_merged',status,decision_type,domain,?,? FROM objectives WHERE id=?")
            .bind(event).bind(detail.to_string()).bind(now).bind(&c.id).execute(&mut *tx).await?;
        tx.commit().await?;
        return Ok(());
    }
    let (status, decision, acceptance, failure, kind) = if merged {
        (
            "completed",
            "complete",
            Some("merged"),
            None,
            "acceptance_confirmed",
        )
    } else {
        (
            "failed",
            "failed_internal",
            None,
            Some("pr_closed_unmerged"),
            "delivery_failed",
        )
    };
    super::objective::transition_objective_in_tx(&mut tx,&c.id,"merged_pr_reconcile",&reason,now,sqlx::query("UPDATE objectives SET status=?,decision_type=?,revision=revision+1,reached_acceptance=?,failure_code=?,requires_user_action=0,recovery_owner=NULL,remediation_id=NULL,next_observation_at=NULL,attention_request_json=NULL,evidence_ref=?,completed_at=?,updated_at=? WHERE id=?").bind(status).bind(decision).bind(acceptance).bind(failure).bind(format!("objective_events:{event}")).bind(now).bind(now).bind(&c.id)).await?;
    sqlx::query("INSERT INTO objective_events(id,objective_id,revision,event_type,status,decision_type,domain,detail_json,created_at) SELECT ?,id,revision,?,status,decision_type,domain,?,? FROM objectives WHERE id=?").bind(event).bind(kind).bind(detail.to_string()).bind(now).bind(&c.id).execute(&mut *tx).await?;
    super::execution_workspace::mark_objective_terminal_in_tx(&mut tx, &c.id, now).await?;
    tx.commit().await?;
    Ok(())
}

pub(crate) fn spawn(db: SqlitePool) {
    tauri::async_runtime::spawn(async move {
        let mut cursor = String::new();
        loop {
            match candidates(&db, &cursor).await {
                Ok(batch) => {
                    let last = batch.len() < 8;
                    for c in batch {
                        cursor.clone_from(&c.id);
                        if let Err(error) = settle(&db, &c, observe(&c).await).await {
                            tracing::warn!(%error,objective=%c.id,"ended delivery reconciliation failed");
                        }
                    }
                    if last {
                        cursor.clear();
                    }
                }
                Err(error) => tracing::warn!(%error,"ended delivery discovery failed"),
            }
            tokio::time::sleep(Duration::from_secs(300)).await;
        }
    });
}
#[cfg(test)]
mod tests;
