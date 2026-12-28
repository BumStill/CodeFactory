// SPDX-License-Identifier: Apache-2.0
// A read-only wait has no canonical_pr_number: legacy cleanup/replay must not
// consume it on downgrade. The exact URL (including number) is the read key.
fn observation_wait(_id: &str) -> ToolOutput {
    ToolOutput::waiting("系统自动重试/自愈：已登记原 PR 只读复查".to_string())
        .with_metadata(json!({"system_owned":true,"code":"thin_pr_observation"}))
}

// Capture the executing owner before the first remote call. A later binding,
// even for the same root or the same PR, cannot inherit that authority.
const OWNER: &str = "SELECT json_array(b.id,b.resource_generation,o.id,s.delivery_mode,o.revision,
        s.delivery_auth_epoch,c.run_instance_id,o.requested_acceptance)
    FROM sessions s JOIN objectives o ON o.session_id=s.id
    JOIN objective_bindings b ON b.objective_id=o.id AND b.resource_kind='chat_root_turn' AND b.resource_id=o.root_turn_id
    JOIN chat_run_controls c ON c.session_id=s.id AND c.root_turn_id=o.root_turn_id
      AND c.objective_id=o.id AND c.objective_revision=o.revision
    JOIN chat_turn_state t ON t.root_turn_id=o.root_turn_id AND t.session_id=s.id AND t.objective_id=o.id
    WHERE s.delivery_mode='thin'
      AND o.kind='delivery' AND o.requested_acceptance IN ('merged','through_merge','delivery_receipt')
      AND o.status IN ('active','running','waiting_system') AND t.terminal_revision IS NULL
      AND t.status NOT IN ('cancelled','completed','failed')
      AND c.status IN ('active','completed') AND c.cancel_requested_at IS NULL
      AND c.rowid=(SELECT max(rowid) FROM chat_run_controls WHERE session_id=s.id)
      AND NOT EXISTS(SELECT 1 FROM chat_run_controls other WHERE other.session_id=s.id
            AND other.run_instance_id<>c.run_instance_id AND other.status IN ('active','cancel_requested'))
      AND NOT EXISTS(SELECT 1 FROM chat_session_cancel_intents WHERE session_id=s.id AND status='requested')
      AND NOT EXISTS(SELECT 1 FROM chat_turn_state other WHERE other.session_id=s.id AND other.root_turn_id<>o.root_turn_id
                     AND other.status NOT IN ('cancelled','completed','failed'))
      AND o.root_turn_id=(SELECT id FROM messages WHERE session_id=s.id AND role='user' ORDER BY rowid DESC LIMIT 1)";

// Null means the session inherits the effective ceiling checked by the tool.
const AUTHORIZED: &str = " AND s.delivery_authorized=1 AND s.delivery_auth_epoch>0
      AND NOT EXISTS(SELECT 1 FROM delivery_stop_fences WHERE session_id=s.id)
    AND s.release_urgency!='hold' AND (s.delivery_ceiling IS NULL
      OR lower(trim(s.delivery_ceiling)) IN ('through_merge','through_release','merged'))";

const ACTIVE_OWNER: &str = " AND s.id=? AND o.root_turn_id=? AND c.status='active' ORDER BY b.resource_generation DESC LIMIT 1";

pub(super) async fn capture_observation_grant(ctx: &ExecCtx) -> Option<String> {
    if ctx.mutation_permit.is_some() {
        return None;
    }
    sqlx::query_scalar(&format!("{OWNER}{AUTHORIZED}{ACTIVE_OWNER}"))
        .bind(ctx.session_id.as_deref()?)
        .bind(ctx.root_turn_id.as_deref()?)
        .fetch_optional(ctx.db.as_ref()?)
        .await
        .ok()?
}

// Foreground polling must not outlive the grant captured before dispatch.
// A changed epoch also covers revoke + regrant during an in-flight request.
async fn poll_grant_matches(ctx: &ExecCtx, grant: Option<&str>) -> bool {
    match grant {
        Some(original) => capture_observation_grant(ctx).await.as_deref() == Some(original),
        None => poll_session_epoch(ctx).await.is_ok(),
    }
}

// CI-only polling has no right to register a background merge observation.
// It still has to keep the same session policy across a sleep or a GitHub call.
async fn poll_session_epoch(ctx: &ExecCtx) -> Result<Option<i64>, String> {
    match (&ctx.db, &ctx.session_id) {
        (Some(db), Some(session)) => sqlx::query_scalar::<_, i64>(
            "SELECT delivery_auth_epoch FROM sessions s WHERE s.id=? AND s.delivery_mode='thin'
              AND NOT EXISTS(SELECT 1 FROM delivery_stop_fences WHERE session_id=s.id)",
        )
        .bind(session)
        .fetch_one(db)
        .await
        .map(Some)
        .map_err(|_| "PR observation owner unavailable".to_owned()),
        (None, None) => Ok(None),
        _ => Err("PR observation owner unavailable".to_owned()),
    }
}

fn observation_origin(path: &Path) -> Option<String> {
    let origin = delivery::git(path, &["remote", "get-url", "origin"]).ok()?;
    let host = delivery::remote_host(&origin)?;
    let repo = delivery::parse_owner_repo(&origin)?;
    let repo = repo.strip_prefix(&format!("{host}/")).unwrap_or(&repo);
    Some(format!("https://{host}/{repo}"))
}

fn observation_result(expected: &Value, facts: &Value) -> &'static str {
    if !same_recovered_identity(expected, facts) || facts["mergeable"] == "CONFLICTING" {
        return "identity_or_queue_changed";
    }
    // A completed merge is a durable fact even if an optional job was
    // later cancelled. This does not certify that every CI job passed.
    if facts["state"] == "MERGED" {
        return "merged";
    }
    let Some(checks) = facts["statusCheckRollup"].as_array() else {
        return "unknown";
    };
    if checks.iter().any(|c| {
        matches!(
            c["conclusion"].as_str().or_else(|| c["state"].as_str()),
            Some(
                "FAILURE"
                    | "ERROR"
                    | "TIMED_OUT"
                    | "CANCELLED"
                    | "ACTION_REQUIRED"
                    | "STARTUP_FAILURE"
                    | "STALE"
            )
        )
    }) {
        return "ci_failed";
    }
    if facts["labels"]
        .as_array()
        .is_some_and(|ls| ls.iter().any(|l| l["name"] == "merge-queue: armed"))
    {
        return "open";
    }
    "disarmed"
}

// All three operations (registration, claim, settlement) share the same fence.
fn observation_valid() -> String {
    observation_owner(true)
}

// A stop fence revokes the grant but must not erase who owns a local failure.
// Cancellation and superseding turns still invalidate ownership altogether.
// It still needs the exact session, objective, revision, binding, run and PR.
fn observation_owner(require_grant: bool) -> String {
    let authorization = if require_grant { AUTHORIZED } else { "" };
    let owner = format!(
        "({OWNER}{authorization} AND s.id=r.session_id
        AND o.root_turn_id=r.root_turn_id AND o.id=r.objective_id
        ORDER BY b.resource_generation DESC LIMIT 1)"
    );
    let identity = if require_grant {
        format!("grant.detail_json={owner}")
    } else {
        format!("json_remove(grant.detail_json,'$[5]')=json_remove({owner},'$[5]')")
    };
    // A handoff receipt is only evidence of who owns an expired local wait.
    // It can never authorize a GitHub read, a successful merge or a new park.
    let parked = if require_grant {
        String::new()
    } else {
        format!(
            " OR (r.stage<>'pr_open' AND EXISTS(
            SELECT 1 FROM delivery_run_events p WHERE p.run_id=r.id
              AND p.id='park:'||r.id AND p.event_kind='thin_pr_parked'
              AND p.detail_json=json_remove({owner},'$[5]')))"
        )
    };
    format!("r.run_kind='thin_pr_read_only' AND r.status='waiting' AND r.next_action_authorized=0
        AND r.canonical_pr_number IS NULL AND r.observation_auth_epoch>0 AND r.requested_ceiling='through_merge'
        AND EXISTS(SELECT 1 FROM execution_workspaces w
          JOIN thin_delivery_refs f ON f.session_id=r.session_id JOIN thin_delivery_heads h ON h.session_id=r.session_id
          WHERE w.objective_id=r.objective_id AND w.session_id=r.session_id AND w.worktree_path=r.workspace_path
          AND w.worktree_identity=r.worktree_identity AND w.repo_identity=r.repo_identity AND w.branch_name=r.head_branch
          AND w.state IN ('active','delivering','cleanup_pending') AND f.ceiling='ThroughMerge' AND f.branch=r.head_branch
          AND h.branch=f.branch AND h.pr_number=f.pr_number AND h.head_sha=r.expected_head_sha
          AND r.canonical_head_sha=h.head_sha AND r.canonical_pr_url LIKE '%/pull/'||f.pr_number)
        AND (EXISTS(SELECT 1 FROM delivery_run_events grant WHERE grant.run_id=r.id AND grant.event_kind='thin_pr_registered'
          AND CASE WHEN json_valid(grant.detail_json) THEN
             json_extract(grant.detail_json,'$[5]')=r.observation_auth_epoch AND {identity} ELSE 0 END){parked})")
}

fn observation_checkout(
    path: &Path,
    branch: &str,
    sha: &str,
) -> Option<delivery::DeliveryIdentitySnapshot> {
    let repo = delivery::resolve_repo(path, None).ok()?;
    if repo.branch != branch {
        return None;
    }
    let identity = delivery::capture_delivery_identity(&repo).ok()?;
    (identity.head_sha == sha).then_some(identity)
}

async fn register_observation(
    ctx: &ExecCtx,
    grant: Option<&str>,
    ceiling: DeliveryCeiling,
    v: &Value,
) -> Option<String> {
    if ceiling != DeliveryCeiling::ThroughMerge || v["effective_ceiling"] != ceiling.label() {
        return None;
    }
    let db = ctx.db.as_ref()?;
    let session = ctx.session_id.as_deref()?;
    let root = ctx.root_turn_id.as_deref().filter(|s| !s.is_empty())?;
    let sha = v["commit_sha"].as_str()?;
    let branch = v["branch"].as_str()?;
    let origin = observation_origin(&ctx.cwd)?;
    let facts = &v["ci"];
    let base = facts["baseRefName"].as_str().filter(|s| !s.is_empty())?;
    recovered_open_pr(std::slice::from_ref(facts), branch, base, sha, &origin)?;
    if facts["url"] != v["pr_url"]
        || facts["number"] != v["pr_number"]
        || observation_result(facts, facts) != "open"
    {
        return None;
    }
    use sha2::{Digest, Sha256};
    let binding = grant?;
    let identity = observation_checkout(&ctx.cwd, branch, sha)?;
    let epoch = serde_json::from_str::<Value>(binding).ok()?[5].as_i64()?;
    let key = json!([session, root, binding, v["pr_url"], sha]).to_string();
    let id = format!("observe:{:x}", Sha256::digest(key.as_bytes()));
    crate::agent::thin_derive::ensure_external(db).await.ok()?;
    let now = chrono::Utc::now().timestamp_millis();
    let mut tx = crate::storage::db::begin_write(db).await.ok()?;
    let changed = sqlx::query("INSERT INTO delivery_runs(id,run_kind,session_id,root_turn_id,task_id,objective_id,workspace_path,worktree_identity,repo_identity,base_branch,head_branch,expected_head_sha,canonical_head_sha,canonical_pr_url,change_set_digest,requested_ceiling,reached_ceiling,status,stage,next_action_authorized,observation_auth_epoch,last_observed_at,last_progress_at,created_at,updated_at,app_version,app_build,process_instance,lease_expires_at)
        SELECT ?,'thin_pr_read_only',o.session_id,o.root_turn_id,?,o.id,w.worktree_path,w.worktree_identity,w.repo_identity,?,w.branch_name,?,?,?,?, 'through_merge','pr_open','waiting','pr_open',0,?,?,?,?,?,?,'observer','observer',?
        FROM objectives o JOIN execution_workspaces w ON w.objective_id=o.id WHERE o.session_id=? AND o.root_turn_id=? AND w.worktree_path=? AND w.branch_name=? AND w.worktree_identity=? AND w.repo_identity=? ON CONFLICT(id) DO NOTHING")
        .bind(&id).bind(&ctx.task_id).bind(base).bind(sha).bind(sha).bind(v["pr_url"].as_str()?).bind(sha)
        .bind(epoch).bind(now).bind(now).bind(now).bind(now).bind(env!("CARGO_PKG_VERSION")).bind(now+180_000)
        .bind(session).bind(root).bind(ctx.cwd.to_str()?).bind(branch).bind(identity.worktree_identity).bind(identity.repo_identity).execute(&mut *tx).await.ok()?;
    if changed.rows_affected() > 1 {
        return None;
    }
    if changed.rows_affected() == 1 {
        sqlx::query("INSERT INTO delivery_run_events(id,run_id,event_kind,stage,status,detail_json,process_instance,created_at)
                     VALUES (?,?,'thin_pr_registered','pr_open','waiting',?,'observer',?)")
            .bind(format!("grant:{id}")).bind(&id).bind(binding).bind(now).execute(&mut *tx).await.ok()?;
    }
    let current: Option<String> = sqlx::query_scalar(&format!("{OWNER}{AUTHORIZED}{ACTIVE_OWNER}"))
        .bind(session)
        .bind(root)
        .fetch_optional(&mut *tx)
        .await
        .ok()?;
    if current.as_deref() != Some(binding) {
        return None;
    }
    let valid = observation_valid();
    let ok: bool = sqlx::query_scalar(&format!("SELECT EXISTS(SELECT 1 FROM delivery_runs r WHERE r.id=? AND r.stage='pr_open' AND {valid})"))
        .bind(&id).fetch_one(&mut *tx).await.ok()?;
    if !ok {
        return None;
    }
    tx.commit().await.ok()?;
    Some(id)
}

pub(in crate::tools) async fn observe_due(db: &sqlx::SqlitePool) -> Result<(), sqlx::Error> {
    observe_due_with(
        db,
        delivery::github_api_budget::current_rate_limit_policy().allows_observation(),
        || chrono::Utc::now().timestamp_millis(),
        |cwd, url| async move {
            tokio::task::spawn_blocking(move || {
                crate::util::github_cli::admit("thin_delivery_poll", false)?;
                delivery::bounded_delivery_output(
                    delivery::dev_command_in("gh", &cwd)
                        .current_dir(&cwd)
                        .args(["pr", "view", &url, "--json", RECOVERY_FIELDS]),
                )
            })
            .await
            .map_err(|e| e.to_string())?
        },
    )
    .await
}

async fn observe_due_with<F, Fut>(
    db: &sqlx::SqlitePool,
    allow_remote: bool,
    clock: impl Fn() -> i64,
    observe: F,
) -> Result<(), sqlx::Error>
where
    F: FnOnce(std::path::PathBuf, String) -> Fut,
    Fut: std::future::Future<Output = Result<String, String>>,
{
    if !has_observations(db, None).await? {
        return Ok(());
    }
    recover_registered_waits(db).await?;
    settle_pending_observations(db, clock()).await?;
    if !allow_remote {
        return Ok(());
    }
    let now = clock();
    let valid = observation_valid();
    let owner = uuid::Uuid::new_v4().to_string();
    let claim = sqlx::query_as::<_, (i64, String, String, String, String, String, i64, String, String, String, String)>(
        &format!("UPDATE delivery_runs SET claim_epoch=claim_epoch+1,lease_owner=?,lease_expires_at=?
         WHERE id=(SELECT r.id FROM delivery_runs r WHERE {valid} AND r.lease_expires_at<=?
            AND r.stage IN ('observing','open','deferred','network_retry')
            AND NOT EXISTS(SELECT 1 FROM chat_run_controls c WHERE c.session_id=r.session_id AND c.status='active')
            ORDER BY r.lease_expires_at LIMIT 1)
         RETURNING claim_epoch,workspace_path,canonical_pr_url,head_branch,base_branch,expected_head_sha,
                   stage_attempt,repo_identity,worktree_identity,id,stage"))
        .bind(&owner).bind(now+120_000).bind(now).fetch_optional(db).await?;
    let Some((epoch, path, url, branch, base, sha, attempt, repo_id, tree_id, id, stage)) = claim
    else {
        return Ok(());
    };
    let fence = format!(
        "r.id=? AND r.claim_epoch=? AND r.lease_owner=? AND r.lease_expires_at>? AND {valid}"
    );
    let cwd = std::path::PathBuf::from(path);
    let number = url
        .rsplit('/')
        .next()
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);
    let expected =
        json!({"url":url,"number":number,"headRefOid":sha,"headRefName":branch,"baseRefName":base});
    let local_ok = || {
        observation_origin(&cwd).is_some_and(|origin| url == format!("{origin}/pull/{number}"))
            && observation_checkout(&cwd, &branch, &sha).is_some_and(|snapshot| {
                snapshot.repo_identity == repo_id && snapshot.worktree_identity == tree_id
            })
    };
    let local = local_ok();
    if !sqlx::query_scalar::<_, bool>(&format!(
        "SELECT EXISTS(SELECT 1 FROM delivery_runs r WHERE {fence})"
    ))
    .bind(&id)
    .bind(epoch)
    .bind(&owner)
    .bind(clock())
    .fetch_one(db)
    .await?
    {
        return Ok(());
    }
    let mut remote = Value::Null;
    let result = if !local {
        "workspace_changed"
    } else {
        match observe(cwd.clone(), url.clone()).await {
            _ if !local_ok() => "workspace_changed",
            Ok(raw) => {
                remote = serde_json::from_str(&raw).unwrap_or(Value::Null);
                observation_result(&expected, &remote)
            }
            Err(e)
                if crate::util::github_cli::is_local_deferral(&e)
                    || delivery::remote_error_is_rate_limited(&e) =>
            {
                "deferred"
            }
            Err(e)
                if delivery::retryable_pr_read(&e) && (stage != "network_retry" || attempt < 2) =>
            {
                "network_retry"
            }
            Err(_) => "observation_failed",
        }
    };
    let status = match result {
        "merged" => "completed",
        "open" | "deferred" | "network_retry" => "waiting",
        _ => "failed",
    };
    let mut tx = crate::storage::db::begin_write(db).await?;
    let at = clock();
    // Ordinary CI polling must not consume the two retries after a transport
    // failure. Persist the counter with the lease across process restarts.
    let prior = if (stage == "network_retry") != (result == "network_retry") {
        0
    } else {
        attempt
    };
    let next = (status == "waiting").then_some(at + (180_000i64 << prior.min(4)));
    let written=sqlx::query(&format!("UPDATE delivery_runs AS r SET stage=?,last_observed_at=?,updated_at=?,lease_owner=NULL,lease_expires_at=?,stage_attempt=? WHERE {fence}"))
        .bind(result).bind(at).bind(at).bind(next).bind(prior+1).bind(&id).bind(epoch).bind(owner).bind(at).execute(&mut *tx).await?;
    if written.rows_affected() == 1 && status != "waiting" {
        let event = uuid::Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO delivery_run_events(id,run_id,event_kind,stage,status,detail_json,process_instance,created_at) VALUES (?,?,'thin_pr_observed',?,?,?,?,?)")
            .bind(&event).bind(&id).bind(result).bind(status).bind(json!({"expected":expected,"observed":remote}).to_string()).bind("observer").bind(at).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PrObservationPhase {
    Waiting,
    Merged,
    Failed,
    RevokedBeforePark,
}

pub(crate) struct PrObservationChange {
    pub(crate) session_id: String,
    pub(crate) objective_id: String,
    pub(crate) root_turn_id: String,
    pub(crate) run_id: String,
    pub(crate) revision: i64,
    pub(crate) at: i64,
    pub(crate) message_id: String,
    pub(crate) event_id: String,
    pub(crate) reason: String,
    pub(crate) digest: String,
    pub(crate) phase: PrObservationPhase,
}

async fn has_observations(db: &sqlx::SqlitePool, session: Option<&str>) -> sqlx::Result<bool> {
    // Neither the PR tables nor the delivery schema exist in every old store.
    let present:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pragma_table_info('delivery_runs') WHERE name='observation_auth_epoch')")
        .fetch_one(db).await?;
    if !present {
        return Ok(false);
    }
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM delivery_runs WHERE run_kind='thin_pr_read_only' AND status='waiting'
       AND observation_auth_epoch>0 AND (?1 IS NULL OR session_id=?1))")
        .bind(session).fetch_one(db).await
}

// Startup calls this only after proving that the executing process exited.
// Recheck the registration and control in the same write transaction as
// interruption capture. A PR reference alone never takes over the turn.
pub(crate) async fn restore_interrupted_pr_wait(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    session: &str,
    root: &str,
    process: &str,
    now: i64,
) -> sqlx::Result<()> {
    let installed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('delivery_runs')
            WHERE name='observation_auth_epoch')
         AND EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='thin_restart_interruptions')",
    )
    .fetch_one(&mut **tx)
    .await?;
    if !installed {
        return Ok(());
    }
    let registered: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM delivery_runs WHERE session_id=? AND root_turn_id=?
          AND run_kind='thin_pr_read_only' AND stage='pr_open' AND status='waiting'
          AND observation_auth_epoch>0)",
    )
    .bind(session)
    .bind(root)
    .fetch_one(&mut **tx)
    .await?;
    if !registered {
        return Ok(());
    }
    sqlx::query(&format!(
        "UPDATE chat_turn_state AS target
         SET terminal_reason='thin_pr_observation', recent_activity_kind='tool_recovery_waiting',
             status='waiting', revision=revision+1, updated_at=?4
         WHERE target.session_id=?1 AND target.root_turn_id=?2
           AND target.terminal_reason IS NULL AND target.terminal_revision IS NULL
           AND target.completed_at IS NULL AND target.visible_final_message_id IS NULL
           AND EXISTS(SELECT 1 FROM thin_session_state WHERE session_id=?1 AND state='running')
           AND EXISTS(SELECT 1 FROM thin_restart_interruptions i WHERE i.session_id=?1
                      AND i.root_turn_id=?2 AND i.process_instance=?3)
           AND EXISTS(SELECT 1 FROM delivery_runs r
              JOIN chat_run_controls ctrl ON ctrl.session_id=r.session_id
                AND ctrl.root_turn_id=r.root_turn_id AND ctrl.objective_id=r.objective_id
              WHERE r.session_id=?1 AND r.root_turn_id=?2 AND r.objective_id=target.objective_id
                AND ctrl.status='active' AND ctrl.created_process_instance=?3
                AND r.stage='pr_open' AND {})",
        // A registered handoff must also prevent replay after revocation.
        // Only the valid grant can park or poll. A stale one may only fail locally.
        observation_owner(false)
    ))
    .bind(session)
    .bind(root)
    .bind(process)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

// Read-only projection. An expired grant may still own its local wait but
// must never make the remote observer eligible or authorize a new wake.
pub(crate) async fn pr_wait_for_display(
    db: &sqlx::SqlitePool,
    session: &str,
) -> sqlx::Result<Option<(i64, i64)>> {
    if !has_observations(db, Some(session)).await? {
        return Ok(None);
    }
    sqlx::query_as(&format!(
        "SELECT f.pr_number,t.updated_at FROM delivery_runs r
         JOIN thin_delivery_refs f ON f.session_id=r.session_id
         JOIN chat_turn_state t ON t.root_turn_id=r.root_turn_id AND t.session_id=r.session_id
           AND t.objective_id=r.objective_id
         WHERE r.session_id=? AND t.terminal_reason='thin_pr_observation'
           AND t.status='waiting' AND t.completed_at IS NULL AND t.terminal_revision IS NULL
           AND t.visible_final_message_id IS NULL
           AND ((r.stage='pr_open' AND t.recent_activity_kind='tool_recovery_waiting')
             OR (r.stage<>'pr_open' AND t.recent_activity_kind='thin_waiting_wake'))
           AND {} LIMIT 1",
        observation_owner(false)
    ))
    .bind(session)
    .fetch_optional(db)
    .await
}

pub(crate) async fn pr_observation_pending(
    db: &sqlx::SqlitePool,
    session: &str,
) -> sqlx::Result<bool> {
    if !has_observations(db, Some(session)).await? {
        return Ok(false);
    }
    sqlx::query_scalar(&format!("SELECT EXISTS(SELECT 1 FROM delivery_runs r WHERE r.session_id=? AND r.stage<>'pr_open' AND {})",observation_valid()))
        .bind(session).fetch_one(db).await
}

// If the host exited between writing the loop's wait marker and projecting
// it, recover just that transition. Do not synthesize it from a PR reference.
async fn recover_registered_waits(db: &sqlx::SqlitePool) -> sqlx::Result<()> {
    let rows: Vec<String> = sqlx::query_scalar(&format!(
        "SELECT r.objective_id FROM delivery_runs r
        JOIN chat_turn_state t ON t.root_turn_id=r.root_turn_id
        WHERE r.stage='pr_open' AND t.terminal_reason='thin_pr_observation'
          AND t.recent_activity_kind='tool_recovery_waiting' AND {}
          AND NOT EXISTS(SELECT 1 FROM chat_run_controls WHERE session_id=r.session_id
                         AND status IN ('active','cancel_requested')) LIMIT 32",
        observation_valid()
    ))
    .fetch_all(db)
    .await?;
    let store = crate::agent::objective::ObjectiveStore::new(db.clone());
    for id in rows {
        if let Ok(Some(objective)) = store.get(&id).await {
            if let Err(error) = park_pr_observation(db, &objective).await {
                tracing::warn!(%error,"PR wait projection deferred");
            }
        }
    }
    Ok(())
}

pub(crate) async fn park_pr_observation(
    db: &sqlx::SqlitePool,
    current: &crate::agent::objective::ObjectiveSnapshot,
) -> anyhow::Result<Option<PrObservationPhase>> {
    let (Some(session), Some(root)) = (&current.session_id, &current.root_turn_id) else {
        return Ok(None);
    };
    if !has_observations(db, Some(session)).await? {
        return Ok(None);
    }
    let row:Option<(String,i64)>=sqlx::query_as(&format!(
        "SELECT r.id,f.pr_number FROM delivery_runs r JOIN thin_delivery_refs f ON f.session_id=r.session_id
         JOIN chat_turn_state t ON t.root_turn_id=r.root_turn_id
         WHERE r.session_id=? AND r.objective_id=? AND r.root_turn_id=? AND r.stage='pr_open'
         AND t.terminal_reason='thin_pr_observation' AND t.status='waiting'
         AND t.recent_activity_kind='tool_recovery_waiting' AND {}
         ORDER BY ({}) DESC, r.created_at DESC LIMIT 1",observation_owner(false),observation_valid()))
        .bind(session).bind(&current.id).bind(root).fetch_optional(db).await?;
    let Some((run_id, number)) = row else {
        return Ok(None);
    };
    crate::agent::thin_state::apply_pr_observation(
        db,
        PrObservationChange {
            run_id,
            session_id: session.clone(),
            root_turn_id: root.clone(),
            objective_id: current.id.clone(),
            revision: current.revision,
            at: chrono::Utc::now().timestamp_millis(),
            phase: PrObservationPhase::Waiting,
            reason: format!("等待 PR #{number} 的检查和合并"),
            message_id: String::new(),
            event_id: String::new(),
            digest: String::new(),
        },
    )
    .await
    .map(Some)
}

impl PrObservationChange {
    // A wakeable legacy task can defer a revoked registration's local closeout.
    // Preserve the original loop marker without parking it or reviving a grant.
    pub(crate) async fn deferred_pr_wait(
        db: &sqlx::SqlitePool,
        session: &str,
        root: &str,
        objective: &str,
        revision: i64,
    ) -> sqlx::Result<Option<(i64, String, String, i64)>> {
        if !has_observations(db, Some(session)).await? {
            return Ok(None);
        }
        sqlx::query_as(&format!(
            "SELECT t.revision,coalesce(t.recent_activity_label,'外部状态尚未确认，系统正在只读对账'),
                    coalesce(t.waiting_reason,'等待安全观察器确认副作用状态'),t.updated_at
             FROM delivery_runs r JOIN objectives o ON o.id=r.objective_id
             JOIN chat_turn_state t ON t.root_turn_id=r.root_turn_id AND t.session_id=r.session_id
               AND t.objective_id=r.objective_id
             WHERE r.session_id=? AND r.root_turn_id=? AND r.objective_id=? AND o.revision=?
               AND o.status='waiting_system' AND r.stage='pr_open' AND t.status='waiting'
               AND t.terminal_reason='thin_pr_observation' AND t.recent_activity_kind='tool_recovery_waiting'
               AND t.completed_at IS NULL AND t.terminal_revision IS NULL AND t.visible_final_message_id IS NULL
               AND {} AND NOT ({}) LIMIT 1",
            observation_owner(false), observation_valid()
        ))
        .bind(session).bind(root).bind(objective).bind(revision)
        .fetch_optional(db).await
    }

    pub(crate) async fn record_in_tx(
        &mut self,
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        revision: i64,
    ) -> anyhow::Result<()> {
        if self.phase == PrObservationPhase::Waiting {
            let (pr,due,authorized):(i64,i64,bool)=sqlx::query_as(&format!(
                "SELECT f.pr_number,r.lease_expires_at,({}) FROM delivery_runs r JOIN thin_delivery_refs f ON f.session_id=r.session_id
                 JOIN objectives o ON o.id=r.objective_id WHERE r.id=? AND r.session_id=? AND r.objective_id=? AND r.root_turn_id=?
                 AND o.revision=? AND r.stage='pr_open' AND {}", observation_valid(), observation_owner(false)))
                .bind(&self.run_id).bind(&self.session_id).bind(&self.objective_id).bind(&self.root_turn_id)
                .bind(revision).fetch_one(&mut **tx).await?;
            // The runner is still active here. Resolve a revoked handoff under
            // the same write lock as the exact marker and state projection.
            // Never send it through technical recovery or install a monitor.
            if !authorized {
                self.phase = PrObservationPhase::RevokedBeforePark;
                self.event_id = uuid::Uuid::new_v4().to_string();
                self.message_id = format!("pr-observed:{}", self.event_id);
                self.reason = expired_reason(pr);
                return self.finish_in_tx(tx, "observation_expired").await;
            }
            // Record the owner without the authorization epoch in the same
            // transaction. A corrupt/missing grant must leave only local expiry.
            let parked = sqlx::query(
                "INSERT INTO delivery_run_events(id,run_id,event_kind,stage,status,detail_json,process_instance,created_at)
                 SELECT 'park:'||run_id,run_id,'thin_pr_parked','observing','waiting',
                        json_remove(detail_json,'$[5]'),'observer',?
                 FROM delivery_run_events WHERE run_id=? AND id='grant:'||run_id AND event_kind='thin_pr_registered'",
            )
            .bind(self.at)
            .bind(&self.run_id)
            .execute(&mut **tx)
            .await?;
            anyhow::ensure!(parked.rows_affected() == 1, "Missing PR registration");
            sqlx::query("UPDATE delivery_runs SET stage='observing',updated_at=? WHERE id=?")
                .bind(self.at)
                .bind(&self.run_id)
                .execute(&mut **tx)
                .await?;
            sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling,observed_at,closeout_queued,next_check_at)
                        VALUES (?,?,'ThroughMerge',0,0,?) ON CONFLICT(session_id) DO UPDATE SET pr_number=excluded.pr_number,
                        ceiling=excluded.ceiling,observed_at=0,completed_reason=NULL,merged_at=NULL,closeout_queued=0,
                        failure_keys=NULL,next_check_at=excluded.next_check_at")
                .bind(&self.session_id).bind(pr).bind(due).execute(&mut **tx).await?;
            return Ok(());
        }
        // Do not carry a grant, a successful result or even a failure over
        // to a later turn during the gap between selection and the write lock.
        let row = sqlx::query_as::<_, PendingObservation>(&format!(
            "{} AND r.id=?",
            pending_observation_sql()
        ))
        .bind(
            self.at
                .saturating_sub(crate::agent::thin_state::WAKE_EXPIRY_MS),
        )
        .bind(&self.run_id)
        .fetch_one(&mut **tx)
        .await?;
        anyhow::ensure!(
            row.revision == revision
                && row.session_id == self.session_id
                && row.root_turn_id == self.root_turn_id
                && row.objective_id == self.objective_id
                && row.digest() == self.digest,
            "stale PR observation"
        );
        let pr = row.pr_number;
        let merged = self.phase == PrObservationPhase::Merged;
        let stage = match row.verified_stage() {
            Some("merged") if merged => "merged",
            Some("merged") => "workspace_changed",
            Some(failure) if !merged => failure,
            None if self.phase == PrObservationPhase::RevokedBeforePark
                && row.revoked_before_park() =>
            {
                "observation_expired"
            }
            None if self.phase == PrObservationPhase::Failed && row.expired(self.at) => {
                "observation_expired"
            }
            _ => anyhow::bail!("unverified PR observation"),
        };
        // Before parking there is no monitor owned by this registration.
        // In particular, never close a previous monitor for the same PR.
        if !row.revoked_before_park() {
            let saved=sqlx::query("UPDATE thin_external_observations SET completed_reason=?,observed_at=?,merged_at=?,closeout_queued=1,
                    next_check_at=0 WHERE session_id=? AND pr_number=? AND ceiling='ThroughMerge' AND completed_reason IS NULL")
            .bind(&self.reason).bind(self.at).bind(merged.then_some(self.at)).bind(&self.session_id).bind(pr)
            .execute(&mut **tx).await?;
            anyhow::ensure!(saved.rows_affected() == 1, "PR monitor changed");
        }
        self.finish_in_tx(tx, stage).await
    }

    async fn finish_in_tx(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        stage: &str,
    ) -> anyhow::Result<()> {
        let merged = self.phase == PrObservationPhase::Merged;
        let status = if merged { "completed" } else { "failed" };
        sqlx::query("UPDATE delivery_runs SET status=?,stage=?,lease_owner=NULL,lease_expires_at=NULL,updated_at=?,
                     reached_ceiling=CASE WHEN ? THEN 'merged' ELSE reached_ceiling END WHERE id=?")
            .bind(status).bind(stage).bind(self.at).bind(merged).bind(&self.run_id).execute(&mut **tx).await?;
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES (?,?,'assistant',?,?)")
            .bind(&self.message_id).bind(&self.session_id).bind(&self.reason).bind(self.at).execute(&mut **tx).await?;
        sqlx::query("INSERT INTO delivery_run_events(id,run_id,event_kind,stage,status,detail_json,process_instance,created_at)
                     VALUES (?,?,'thin_pr_settled',?,?,'{}','observer',?)")
            .bind(format!("settled:{}", self.event_id)).bind(&self.run_id)
            .bind(stage).bind(status).bind(self.at).execute(&mut **tx).await?;
        Ok(())
    }
}

#[derive(sqlx::FromRow, serde::Serialize)]
struct PendingObservation {
    run_id: String,
    session_id: String,
    root_turn_id: String,
    objective_id: String,
    revision: i64,
    pr_number: i64,
    workspace_path: String,
    repo_identity: String,
    worktree_identity: String,
    canonical_pr_url: String,
    expected_head_sha: String,
    head_branch: String,
    base_branch: String,
    stage: String,
    updated_at: i64,
    authorized: bool,
    event_id: Option<String>,
    event_status: Option<String>,
    detail: Option<String>,
}

impl PendingObservation {
    fn digest(&self) -> String {
        use sha2::{Digest, Sha256};
        format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(self).expect("scalar observation fields"))
        )
    }

    fn expired(&self, now: i64) -> bool {
        now.saturating_sub(self.updated_at) >= crate::agent::thin_state::WAKE_EXPIRY_MS
    }

    fn revoked_before_park(&self) -> bool {
        self.stage == "pr_open" && !self.authorized
    }

    fn verified_stage(&self) -> Option<&str> {
        if !self.authorized {
            return None;
        }
        let facts: Value = serde_json::from_str(self.detail.as_deref()?).ok()?;
        let expected = json!({"url":self.canonical_pr_url, "number":self.pr_number,
            "headRefOid":self.expected_head_sha, "headRefName":self.head_branch, "baseRefName":self.base_branch});
        if facts["expected"] != expected {
            return None;
        }
        let observed = &facts["observed"];
        let stage = self.stage.as_str();
        let status = match stage {
            "merged" => "completed",
            "ci_failed"
            | "identity_or_queue_changed"
            | "disarmed"
            | "unknown"
            | "observation_failed"
            | "workspace_changed" => "failed",
            _ => return None,
        };
        let matches = match stage {
            "workspace_changed" | "observation_failed" => observed.is_null(),
            _ => observation_result(&expected, observed) == stage,
        };
        (matches && self.event_status.as_deref() == Some(status)).then_some(stage)
    }

    fn same_checkout(&self) -> bool {
        let path = Path::new(&self.workspace_path);
        observation_origin(path).is_some_and(|origin| {
            self.canonical_pr_url == format!("{origin}/pull/{}", self.pr_number)
        }) && observation_checkout(path, &self.head_branch, &self.expected_head_sha).is_some_and(
            |identity| {
                identity.repo_identity == self.repo_identity
                    && identity.worktree_identity == self.worktree_identity
            },
        )
    }
}

// A revoked grant cannot query GitHub, but the exact original turn may
// eventually report that its watch was lost. New tasks never inherit that wait.
fn pending_observation_sql() -> String {
    let valid = observation_valid();
    let owner = observation_owner(false);
    format!("SELECT r.id AS run_id,r.session_id,r.root_turn_id,r.objective_id,o.revision,f.pr_number,
        r.workspace_path,r.repo_identity,r.worktree_identity,r.canonical_pr_url,r.expected_head_sha,
        r.head_branch,r.base_branch,r.stage,r.updated_at,({valid}) AS authorized,
        e.id AS event_id,e.status AS event_status,e.detail_json AS detail
        FROM delivery_runs r JOIN objectives o ON o.id=r.objective_id
        JOIN thin_delivery_refs f ON f.session_id=r.session_id
        LEFT JOIN delivery_run_events e ON e.run_id=r.id AND e.event_kind='thin_pr_observed' AND e.stage=r.stage
        WHERE {owner} AND (
            (r.stage<>'pr_open' AND (r.lease_expires_at IS NULL OR (r.updated_at<=? AND NOT ({valid}))))
            OR (r.stage='pr_open' AND NOT ({valid}) AND EXISTS(
                SELECT 1 FROM chat_turn_state marker WHERE marker.session_id=r.session_id
                  AND marker.objective_id=r.objective_id AND marker.root_turn_id=r.root_turn_id
                  AND marker.terminal_reason='thin_pr_observation' AND marker.status='waiting'
                  AND marker.recent_activity_kind='tool_recovery_waiting')))
        AND NOT EXISTS(SELECT 1 FROM chat_run_controls c WHERE c.session_id=r.session_id
                       AND c.status IN ('active','cancel_requested'))")
}

fn expired_reason(number: i64) -> String {
    format!("PR #{number} 的复查凭据已失效，无法确认合并结果。")
}

// Local receipts must drain during GitHub backoff. No remote call is needed.
async fn settle_pending_observations(db: &sqlx::SqlitePool, now: i64) -> sqlx::Result<()> {
    let rows = sqlx::query_as::<_, PendingObservation>(&format!(
        "{} ORDER BY r.updated_at LIMIT 32",
        pending_observation_sql()
    ))
    .bind(now.saturating_sub(crate::agent::thin_state::WAKE_EXPIRY_MS))
    .fetch_all(db)
    .await?;
    for row in rows {
        let number = row.pr_number;
        let (phase, reason) = match row.verified_stage() {
            Some("merged") if row.same_checkout() => {
                (PrObservationPhase::Merged, format!("PR #{number} 已合并"))
            }
            Some("ci_failed") => (
                PrObservationPhase::Failed,
                format!("PR #{number} 的检查未通过，已保留原提交。"),
            ),
            Some("merged" | "workspace_changed" | "identity_or_queue_changed" | "disarmed") => (
                PrObservationPhase::Failed,
                format!("PR #{number} 的交付目标或队列状态已变化，已停止复查。"),
            ),
            Some("unknown" | "observation_failed") => (
                PrObservationPhase::Failed,
                format!("无法核实 PR #{number} 的状态，原提交已保留。"),
            ),
            None if row.revoked_before_park() => (
                PrObservationPhase::RevokedBeforePark,
                expired_reason(number),
            ),
            None if row.expired(now) => (PrObservationPhase::Failed, expired_reason(number)),
            _ => continue,
        };
        let digest = row.digest();
        let event_id = row
            .event_id
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let change = PrObservationChange {
            phase,
            session_id: row.session_id,
            objective_id: row.objective_id,
            root_turn_id: row.root_turn_id,
            revision: row.revision,
            at: now,
            run_id: row.run_id,
            message_id: format!("pr-observed:{event_id}"),
            event_id,
            reason,
            digest,
        };
        if let Err(error) = crate::agent::thin_state::apply_pr_observation(db, change).await {
            tracing::warn!(%error,"deferred PR receipt settlement");
        }
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn observation_wait_does_not_export_receipt_keys() {
    let output = observation_wait("observe:secret_fixture_binding");
    assert!(
        !format!("{:?} {:?}", output.content, output.metadata).contains("secret_fixture_binding")
    );
}

#[cfg(test)]
#[tokio::test]
async fn observation_empty_store_is_idle() {
    let db = crate::storage::db::connect("sqlite::memory:")
        .await
        .unwrap();
    observe_due_with(
        &db,
        true,
        || 100,
        |_, _| async { panic!("idle store queried GitHub") },
    )
    .await
    .unwrap();
}

#[cfg(test)]
#[tokio::test]
async fn observation_restart_and_settlement() {
    observation_case("legacy").await;
}

#[cfg(test)]
#[tokio::test]
async fn thin_observation_restart() {
    observation_case("thin").await;
}

#[cfg(test)]
async fn observation_case(mode: &str) {
    run_restart_case(mode, "current").await;
}

#[cfg(test)]
#[tokio::test]
async fn observation_restart_rejects_rebinding() {
    for case in [
        "pr",
        "turn",
        "binding",
        "pending",
        "parallel",
        "revoked",
        "later_run",
        "revision",
        "prebind",
    ] {
        run_restart_case("thin", case).await;
    }
}

#[cfg(test)]
#[tokio::test]
async fn observation_restart_expired_receipts_retire_only_their_own_wait() {
    for case in ["corrupt", "revoked_before_due", "bad_json"] {
        run_restart_case("thin", case).await;
    }
}

#[cfg(test)]
#[tokio::test]
async fn observation_restart_requires_the_registered_checkout() {
    for case in ["detached", "switched_after_read"] {
        run_restart_case("thin", case).await;
    }
}

#[cfg(test)]
#[tokio::test]
async fn observation_restart_merged_is_independent_of_cancelled_checks() {
    run_restart_case("thin", "cancelled_check").await;
}

#[cfg(test)]
#[tokio::test]
async fn observation_restart_rolls_back_and_retries_the_same_receipt() {
    run_restart_case("thin", "rollback").await;
}

#[cfg(test)]
#[tokio::test]
async fn observation_restart_reports_failed_checks_once() {
    run_restart_case("thin", "failure").await;
}

#[cfg(test)]
#[tokio::test]
async fn observation_restart_replaces_stale_monitor_after_binding() {
    run_restart_case("thin", "replace").await;
}

#[cfg(test)]
#[tokio::test]
async fn observation_restart_preserves_wakeable_task() {
    run_restart_case("thin", "wakeable").await;
}

#[cfg(test)]
async fn verify_interrupted_host(case: &str) {
    use crate::util::no_window::NoWindow;
    const CHILD: &str = "CF_030W_PR_REGISTRATION_CHILD";
    if std::env::var_os(CHILD).is_some() {
        run_restart_case("thin", case).await;
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let test = if case == "before_marker" {
        "observation_restart_after_registration_before_wait_marker"
    } else if case == "fenced_before_marker" {
        "observation_restart_fenced_before_marker"
    } else {
        "observation_restart_revoked_before_marker"
    };
    let module = module_path!().split_once("::").unwrap().1;
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .no_window()
        .env(CHILD, "1")
        .current_dir(temp.path())
        .args(["--exact", &format!("{module}::{test}"), "--nocapture"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let output = child.wait_with_output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(23),
        "{} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    // The parent owns the sandbox. Reopen the child's WAL without letting it
    // run any teardown, finish the tool, or create a waiting marker.
    let dirs: Vec<_> = std::fs::read_dir(temp.path())
        .unwrap()
        .map(|d| d.unwrap().path())
        .filter(|p| p.join("case.db").is_file())
        .collect();
    assert_eq!(dirs.len(), 1);
    let dir = &dirs[0];
    let uri = format!("sqlite://{}?mode=rw", dir.join("case.db").display());
    let db = crate::storage::db::connect(&uri).await.unwrap();
    let (owner,id,revision,due): (String,String,i64,i64) = sqlx::query_as(
        "SELECT c.created_process_instance, c.objective_id, c.objective_revision, r.lease_expires_at
         FROM chat_run_controls c JOIN chat_turn_state t ON t.root_turn_id=c.root_turn_id
         JOIN delivery_runs r ON r.root_turn_id=t.root_turn_id AND r.session_id=c.session_id
         WHERE c.run_instance_id='run' AND c.status='active' AND t.terminal_reason IS NULL
         AND t.status='active' AND r.status='waiting'")
        .fetch_one(&db).await.unwrap();
    assert!(owner.starts_with(&format!("{pid}:")));
    assert!(crate::agent::thin_restart::process_instance_exited(&owner));
    check_restarted_case(case, dir, db, &id, revision, due).await;
}

#[cfg(test)]
#[tokio::test]
async fn observation_restart_after_registration_before_wait_marker() {
    verify_interrupted_host("before_marker").await;
}

#[cfg(test)]
#[tokio::test]
async fn observation_restart_revoked_before_marker() {
    verify_interrupted_host("revoked_before_marker").await;
}

#[cfg(test)]
#[tokio::test]
async fn observation_restart_fenced_before_marker() {
    verify_interrupted_host("fenced_before_marker").await;
}

#[cfg(test)]
#[tokio::test]
async fn observation_restart_fenced_after_park() {
    run_restart_case("thin", "fenced_after_park").await;
}

#[cfg(test)]
#[tokio::test]
async fn observation_restart_live_revoked_before_park() {
    run_restart_case("thin", "live_revoked").await;
}

#[cfg(test)]
#[tokio::test]
async fn observation_restart_revoked_waiting_objective_survives_wakeable_task() {
    run_restart_case("thin", "revoked_wakeable").await;
}

#[cfg(test)]
#[tokio::test]
async fn observation_restart_live_fenced_before_park() {
    run_restart_case("thin", "live_fenced").await;
}

#[cfg(test)]
#[tokio::test]
async fn observation_restart_revoked_before_park() {
    run_restart_case("thin", "revoked_before_park").await;
}

#[cfg(test)]
#[tokio::test]
async fn observation_restart_revoked_during_poll() {
    run_restart_case("thin", "revoked_during_poll").await;
}

#[cfg(test)]
#[tokio::test]
async fn observation_restart_revoked_during_ci_only_poll() {
    run_restart_case("thin", "ci_revoked_during_poll").await;
}

#[cfg(test)]
#[tokio::test]
async fn observation_restart_corrupt_registration_expires_only_its_own_wait() {
    for case in ["broken_grant", "lost_grant", "broken_grant_rebound"] {
        run_restart_case("thin", case).await;
    }
}

#[cfg(test)]
#[tokio::test]
async fn observation_restart_eof_is_a_bounded_read_failure() {
    run_restart_case("thin", "read_eof").await;
}

#[cfg(test)]
#[tokio::test]
async fn observation_restart_recovers_from_network_interruption() {
    run_restart_case("thin", "network_recovery").await;
}

#[cfg(test)]
#[tokio::test]
async fn observation_restart_limits_consecutive_network_failures() {
    run_restart_case("thin", "network_exhaustion").await;
}

#[cfg(test)]
#[tokio::test]
async fn observation_restart_lost_host_return() {
    run_restart_case("thin", "lost_host").await;
}

#[cfg(test)]
#[tokio::test]
async fn observation_excludes_ineligible_delivery_policy() {
    for case in ["ci_only", "invalid_policy"] {
        run_restart_case("thin", case).await;
    }
}

#[cfg(test)]
#[tokio::test]
async fn observation_rejects_misattributed_receipts() {
    for case in [
        "target_changed",
        "source_changed",
        "number_changed",
        "merged_changed",
    ] {
        run_restart_case("thin", case).await;
    }
}

#[cfg(test)]
#[tokio::test]
async fn observation_wrong_control_must_not_register() {
    run_restart_case("thin", "other_control_revision").await;
}

#[cfg(test)]
#[tokio::test]
async fn observation_ci_only_needs_check_evidence_even_after_merge() {
    let sha = "a".repeat(40);
    let ctx = ExecCtx::new(".".into(), None);
    for (state, check, goal, expected) in [
        (
            "MERGED",
            "FAILURE",
            DeliveryCeiling::ThroughCiGreen,
            "blocked",
        ),
        (
            "MERGED",
            "CANCELLED",
            DeliveryCeiling::ThroughCiGreen,
            "blocked",
        ),
        (
            "MERGED",
            "PENDING",
            DeliveryCeiling::ThroughCiGreen,
            "blocked",
        ),
        (
            "MERGED",
            "SUCCESS",
            DeliveryCeiling::ThroughCiGreen,
            "delivered",
        ),
        (
            "OPEN",
            "MIXED",
            DeliveryCeiling::ThroughCiGreen,
            "delivered",
        ),
        (
            "MERGED",
            "SKIPPED",
            DeliveryCeiling::ThroughCiGreen,
            "blocked",
        ),
        (
            "MERGED",
            "NEUTRAL",
            DeliveryCeiling::ThroughCiGreen,
            "blocked",
        ),
        (
            "CLOSED",
            "SUCCESS",
            DeliveryCeiling::ThroughCiGreen,
            "blocked",
        ),
        (
            "MERGED",
            "CANCELLED",
            DeliveryCeiling::ThroughMerge,
            "delivered",
        ),
    ] {
        let mut ci = observation_facts(&sha);
        ci["state"] = json!(state);
        ci["statusCheckRollup"] = if check == "MIXED" {
            json!([{"state":"SUCCESS"},{"conclusion":"SKIPPED"},{"conclusion":"NEUTRAL"}])
        } else {
            json!([{"state":check}])
        };
        let input = json!({"state":"waiting","pr_number":42,"pr_url":ci["url"],
            "commit_sha":sha,"branch":"topic","base_branch":"main","ci":ci});
        let result = wait_for_delivery_result_with(
            Ok(input),
            &ctx,
            goal,
            None,
            |_, _| std::future::ready(Ok(ci.to_string())),
            std::time::Duration::ZERO,
        )
        .await
        .unwrap();
        assert_eq!(result["state"], expected, "{state} {check} {goal:?}");
    }
}

#[cfg(test)]
#[tokio::test]
async fn observation_rejects_foreign_first_merge() {
    let mut facts = json!({"url":"https://github.com/example/synthetic/pull/42","number":42,"state":"MERGED",
        "headRefName":"topic","headRefOid":"a".repeat(40),"baseRefName":"main","isCrossRepository":false,
        "isDraft":false,"statusCheckRollup":[],"labels":[]});
    let expected = json!({"state":"waiting","pr_number":42,"pr_url":facts["url"],"commit_sha":facts["headRefOid"],"branch":"topic","base_branch":"main"});
    for (field, replacement) in [
        ("headRefOid", json!("b".repeat(40))),
        ("number", json!(43)),
        ("url", json!("https://github.com/another/repo/pull/42")),
        ("headRefName", json!("other")),
        ("baseRefName", json!("other")),
        ("isCrossRepository", json!(true)),
    ] {
        let old = facts[field].clone();
        facts[field] = replacement;
        let mut input = expected.clone();
        input["ci"] = facts.clone();
        let out = wait_for_delivery_result_with(
            Ok(input),
            &ExecCtx::new(".".into(), None),
            DeliveryCeiling::ThroughMerge,
            None,
            |_, _| async { panic!("identity already changed") },
            std::time::Duration::ZERO,
        )
        .await
        .unwrap();
        assert_eq!(out["state"], "blocked", "{field}");
        facts[field] = old;
    }
}
#[cfg(test)]
async fn run_restart_case(mode: &str, case: &str) {
    use crate::agent::objective::{ObjectiveKind, ObjectiveStore};
    use crate::util::no_window::NoWindow;
    let before_marker = matches!(
        case,
        "before_marker" | "revoked_before_marker" | "fenced_before_marker"
    );
    let temp = if before_marker {
        tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap()
    } else {
        tempfile::tempdir().unwrap()
    };
    let repo = temp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let root = repo.as_path();
    for args in [
        vec!["init", "-b", "topic"],
        vec![
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "fixture",
        ],
        vec![
            "remote",
            "add",
            "origin",
            "https://github.com/example/synthetic.git",
        ],
    ] {
        assert!(std::process::Command::new("git")
            .no_window()
            .current_dir(root)
            .args(args)
            .status()
            .unwrap()
            .success());
    }
    let sha = delivery::git(root, &["rev-parse", "HEAD"]).unwrap();
    let uri = format!(
        "sqlite://{}?mode=rwc",
        temp.path().join("case.db").display()
    );
    let db = crate::storage::db::connect(&uri).await.unwrap();
    sqlx::raw_sql("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at) VALUES ('s','test','/synthetic','model',1,1); UPDATE sessions SET delivery_authorized=1 WHERE id='s'; INSERT INTO thin_delivery_refs(session_id,branch,pr_number,ceiling) VALUES ('s','topic',42,'ThroughMerge'); CREATE TABLE IF NOT EXISTS thin_delivery_heads(session_id TEXT PRIMARY KEY, branch TEXT NOT NULL, pr_number INTEGER NOT NULL, head_sha TEXT NOT NULL)").execute(&db).await.unwrap();
    sqlx::query("INSERT INTO thin_delivery_heads(session_id,branch,pr_number,head_sha) VALUES ('s','topic',42,?)").bind(&sha).execute(&db).await.unwrap();
    sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('turn','s','user','merge',1)").execute(&db).await.unwrap();
    sqlx::query("INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,next_action,started_at,updated_at) VALUES ('turn','s','delivering','waiting_system','await_system_recovery',1,1)").execute(&db).await.unwrap();
    sqlx::query("UPDATE sessions SET delivery_mode=? WHERE id='s'")
        .bind(mode)
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(crate::agent::thin::is_thin(&db, "s").await, mode == "thin");
    if mode == "thin" {
        crate::agent::thin_state::ensure(&db).await.unwrap();
        crate::agent::thin_state::save(&db, "s", &crate::agent::thin_state::ThinState::running())
            .await
            .unwrap();
    }
    let store = ObjectiveStore::new(db.clone());
    let created = store
        .ensure_chat_objective("s", "turn", ObjectiveKind::Delivery, "merged")
        .await
        .unwrap();
    if case == "revoked_wakeable" {
        // An original delivery objective can still be waiting_system during thin recovery.
        sqlx::query("UPDATE objectives SET status='waiting_system',decision_type='waiting' WHERE id=?")
            .bind(&created.id).execute(&db).await.unwrap();
        crate::agent::background_tasks::ensure_schema(&db).await.unwrap();
        sqlx::query("INSERT INTO background_tasks
            (id,session_id,root_turn_id,command,cwd,source,status,output_path,created_at,timeout_sec,wake_state)
            VALUES('legacy','s','turn','synthetic','.','agent_decided','running','out',1,60,'pending')")
            .execute(&db).await.unwrap();
    }
    let identity =
        delivery::capture_delivery_identity(&delivery::resolve_repo(root, None).unwrap()).unwrap();
    sqlx::query("INSERT INTO execution_workspaces(id,objective_id,session_id,repo_identity,repo_root,git_common_dir,worktree_path,worktree_identity,branch_name,base_ref,base_sha,head_sha,state,created_at,updated_at) VALUES ('w',?,'s',?,?,?,?,?,'topic','main',?,?,'active',1,1)").bind(&created.id).bind(&identity.repo_identity).bind(root.to_str()).bind(root.to_str()).bind(root.to_str()).bind(&identity.worktree_identity).bind(&sha).bind(&sha).execute(&db).await.unwrap();
    sqlx::query("INSERT INTO chat_run_controls(run_instance_id,session_id,root_turn_id,status,created_process_instance,created_at,updated_at) VALUES ('run','s','turn','active','fixture',1,1)").execute(&db).await.unwrap();
    sqlx::query("UPDATE chat_run_controls SET objective_id=?,objective_revision=? WHERE run_instance_id='run'")
        .bind(&created.id).bind(created.revision).execute(&db).await.unwrap();
    if before_marker {
        sqlx::query(
            "UPDATE chat_run_controls SET created_process_instance=? WHERE run_instance_id='run'",
        )
        .bind(crate::agent::objective::current_process_instance())
        .execute(&db)
        .await
        .unwrap();
    }
    if case == "other_control_revision" {
        sqlx::query("UPDATE chat_run_controls SET objective_revision=objective_revision+1")
            .execute(&db)
            .await
            .unwrap();
    }
    let mut ctx = ExecCtx::new(root.to_path_buf(), None);
    ctx.db = Some(db.clone());
    ctx.session_id = Some("s".into());
    ctx.root_turn_id = Some("turn".into());
    let facts = observation_facts(&sha);
    let ceiling = DeliveryCeiling::ThroughMerge;
    if matches!(case, "ci_only" | "invalid_policy") {
        let policy = if case == "ci_only" {
            "through_ci_green"
        } else {
            "unknown"
        };
        sqlx::query("UPDATE sessions SET delivery_ceiling=? WHERE id='s'")
            .bind(policy)
            .execute(&db)
            .await
            .unwrap();
        assert!(
            capture_observation_grant(&ctx).await.is_none(),
            "{case} cannot track a merge"
        );
        db.close().await;
        return;
    }
    let ceiling = if case == "ci_revoked_during_poll" {
        sqlx::query("UPDATE sessions SET delivery_ceiling='through_ci_green' WHERE id='s'")
            .execute(&db)
            .await
            .unwrap();
        DeliveryCeiling::ThroughCiGreen
    } else {
        ceiling
    };
    let grant = capture_observation_grant(&ctx).await;
    if mode == "legacy" || case == "other_control_revision" {
        assert!(
            grant.is_none(),
            "canonical engine must not enter thin observer"
        );
        db.close().await;
        return;
    }
    let lost_host = before_marker || matches!(case, "lost_host" | "revoked_before_park");
    if matches!(case, "revoked_during_poll" | "ci_revoked_during_poll") {
        assert_eq!(grant.is_some(), case == "revoked_during_poll");
        let calls = std::cell::Cell::new(0);
        let pending = json!({"state":"waiting","pr_number":42,"branch":"topic","commit_sha":sha,
            "pr_url":facts["url"],"effective_ceiling":ceiling.label(),"ci":facts});
        let observed = wait_for_delivery_result_with(
            Ok(pending.clone()), &ctx, ceiling, grant.as_deref(),
            |_, _| {
                calls.set(calls.get()+1);
                let db = db.clone();
                let mut reply = facts.clone();
                reply["state"] = json!("MERGED");
                reply["statusCheckRollup"] = json!([{"conclusion":"SUCCESS"}]);
                async move {
                    sqlx::raw_sql("UPDATE sessions SET delivery_authorized=0; UPDATE sessions SET delivery_authorized=1")
                        .execute(&db).await.unwrap();
                    Ok(reply.to_string())
                }
            },
            std::time::Duration::ZERO,
        ).await.unwrap();
        assert_eq!(calls.get(), 1);
        assert_eq!(
            observed["state"], "blocked",
            "do not accept a reply after revocation"
        );
        assert!(observed["local_observation_exhausted"].is_null());
        assert_eq!(
            observed["ci"]["state"], "OPEN",
            "discard the revoked response"
        );
        if grant.is_some() {
            let stale = wait_for_delivery_result_with(
                Ok(pending),
                &ctx,
                ceiling,
                grant.as_deref(),
                |_, _| async { panic!("re-granted session must not inherit the old poll") },
                std::time::Duration::ZERO,
            )
            .await
            .unwrap();
            assert_eq!(stale["state"], "blocked");
        }
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM delivery_runs")
                .fetch_one(&db)
                .await
                .unwrap(),
            0
        );
        db.close().await;
        return;
    }
    if case == "network_recovery" {
        let pending = json!({"state":"waiting","pr_number":42,"branch":"topic","commit_sha":sha,
            "pr_url":facts["url"],"effective_ceiling":ceiling.label(),"ci":facts});
        for (error, handoff) in [
            ("HTTP 503 Service Unavailable", true),
            ("HTTP 429 Too Many Requests", true),
            ("HTTP 401 Bad credentials", false),
            ("HTTP 403 Forbidden", false),
        ] {
            let observed = wait_for_delivery_result_with(
                Ok(pending.clone()),
                &ctx,
                ceiling,
                grant.as_deref(),
                |_, _| std::future::ready(Err(error.to_owned())),
                std::time::Duration::ZERO,
            )
            .await
            .unwrap();
            assert_eq!(
                observed["local_observation_exhausted"] == true,
                handoff,
                "foreground {error}"
            );
            assert_eq!(
                observed["state"],
                if handoff { "waiting" } else { "blocked" }
            );
            if handoff {
                register_observation(&ctx, grant.as_deref(), ceiling, &observed)
                    .await
                    .expect("authenticated handoff");
            }
        }
    }
    for error in [
        Some("GitHub CLI hourly budget exhausted"),
        Some("GitHub CLI background budget exhausted"),
        None,
    ] {
        let v = json!({"state":"waiting","pr_number":42,"branch":"topic","commit_sha":sha,"pr_url":facts["url"],"effective_ceiling":ceiling.label(),"ci":facts});
        let observed = wait_for_delivery_result_with(
            Ok(v),
            &ctx,
            ceiling,
            grant.as_deref(),
            |_, _| {
                std::future::ready(match error {
                    Some(e) => Err(e.into()),
                    None => Ok(facts.to_string()),
                })
            },
            std::time::Duration::ZERO,
        )
        .await
        .unwrap();
        assert_eq!(observed["local_observation_exhausted"], true);
        if case == "prebind" {
            sqlx::query("UPDATE objective_bindings SET resource_generation=resource_generation+1 WHERE resource_id='turn'").execute(&db).await.unwrap();
            assert!(
                register_observation(&ctx, grant.as_deref(), ceiling, &observed)
                    .await
                    .is_none()
            );
            assert_eq!(
                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM delivery_runs")
                    .fetch_one(&db)
                    .await
                    .unwrap(),
                0
            );
            return;
        }
        if case == "replace" {
            crate::agent::thin_derive::ensure_external(&db)
                .await
                .unwrap();
            sqlx::query("INSERT OR IGNORE INTO thin_external_observations(session_id,pr_number,ceiling,observed_at,completed_reason) VALUES ('s',41,'ThroughMerge',1,'PR #41 已合并')").execute(&db).await.unwrap();
        }
        register_observation(&ctx, grant.as_deref(), ceiling, &observed)
            .await
            .expect("durable receipt");
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM delivery_runs")
            .fetch_one(&db)
            .await
            .unwrap(),
        1
    );
    sqlx::query("INSERT INTO delivery_runs(id,run_kind,requested_ceiling,reached_ceiling,stage,status,last_observed_at,last_progress_at,app_version,app_build,process_instance,created_at,updated_at,lease_expires_at) VALUES ('old','thin_pr_read_only','through_merge','pr_open','pr_open','waiting',1,1,'old','old','old',1,1,1)").execute(&db).await.unwrap();
    if before_marker {
        // Crash after commit, before the host can emit a tool result or a wait marker.
        sqlx::query("UPDATE chat_turn_state SET status='active',phase='working',terminal_reason=NULL,recent_activity_kind='tool_running' WHERE root_turn_id='turn'")
            .execute(&db).await.unwrap();
    } else {
        sqlx::query("UPDATE chat_turn_state SET terminal_reason='thin_pr_observation',recent_activity_kind='tool_recovery_waiting',status='waiting' WHERE root_turn_id='turn'").execute(&db).await.unwrap();
    }
    use codefactory_agent_loop::run::{RunOutcome, StopReason};
    let outcome = RunOutcome {
        final_text: String::new(),
        final_message_id: None,
        completion_evidence: Default::default(),
        input_tokens: 0,
        output_tokens: 0,
        stop_reason: StopReason::PlatformIncident,
    };
    if matches!(
        case,
        "live_revoked" | "live_fenced" | "fenced_before_marker" | "revoked_wakeable"
    ) {
        if matches!(case, "live_revoked" | "revoked_wakeable") {
            sqlx::raw_sql("UPDATE sessions SET delivery_authorized=0; UPDATE sessions SET delivery_authorized=1")
                .execute(&db).await.unwrap();
        } else {
            crate::agent::stop_fence::record_stop(&db, "s", "revoked", None)
                .await
                .unwrap();
        }
        assert!(grant.is_some());
        assert!(!poll_grant_matches(&ctx, grant.as_deref()).await);
        assert_eq!(
            capture_observation_grant(&ctx).await.is_some(),
            matches!(case, "live_revoked" | "revoked_wakeable")
        );
    }
    if case == "revoked_wakeable" {
        use crate::commands::chat::{apply_chat_objective_outcome, persist_chat_objective_projection};
        let waiting = apply_chat_objective_outcome(
            &db, &created.id, created.revision, "turn", &outcome, None,
        ).await.unwrap();
        assert_eq!(waiting.status, crate::agent::objective::ObjectiveStatus::WaitingSystem);
        let before = pr_wait_for_display(&db, "s").await.unwrap().unwrap();
        assert_eq!(before.0, 42);
        for (session, root, id, revision) in [
            ("other", "turn", waiting.id.as_str(), waiting.revision),
            ("s", "other", waiting.id.as_str(), waiting.revision),
            ("s", "turn", "other", waiting.revision),
            ("s", "turn", waiting.id.as_str(), waiting.revision + 1),
        ] {
            assert!(PrObservationChange::deferred_pr_wait(&db, session, root, id, revision)
                .await.unwrap().is_none());
        }
        let mut projections = Vec::new();
        for _ in 0..2 {
            let event = persist_chat_objective_projection(&db, "turn", &waiting).await.unwrap();
            projections.push(matches!(event, Some(crate::openrouter::types::StreamEvent::TurnActivityUpdated {
                status, terminal_reason: Some(code), recent_activity_kind, ..
            }) if status == "waiting" && code == "thin_pr_observation" && recent_activity_kind == "tool_recovery_waiting"));
        }
        let after = pr_wait_for_display(&db, "s").await.unwrap();
        sqlx::query("UPDATE chat_run_controls SET status='completed',settled_at=2 WHERE run_instance_id='run'")
            .execute(&db).await.unwrap();
        let due = sqlx::query_scalar::<_,i64>("SELECT MAX(lease_expires_at) FROM delivery_runs")
            .fetch_one(&db).await.unwrap();
        let observe = || observe_due_with(&db, true, || due, |_, _| async { panic!("revoked grant polled GitHub") });
        observe().await.unwrap();
        assert_eq!(sqlx::query_scalar::<_,i64>("SELECT COUNT(*) FROM messages WHERE role='assistant'")
            .fetch_one(&db).await.unwrap(), 0);
        sqlx::query("UPDATE background_tasks SET status='completed',wake_state='none' WHERE id='legacy'")
            .execute(&db).await.unwrap();
        observe().await.unwrap();
        observe().await.unwrap();
        let summary: (String, i64, i64) = sqlx::query_as(
            "SELECT r.status, (SELECT COUNT(*) FROM messages WHERE role='assistant'),
             (SELECT COUNT(*) FROM delivery_run_events WHERE run_id=r.id AND event_kind='thin_pr_settled')
             FROM delivery_runs r WHERE session_id='s'"
        ).fetch_one(&db).await.unwrap();
        assert_eq!((projections, after, summary), (vec![true, true], Some(before), ("failed".into(), 1, 1)));
        assert_page_turn(&db, "failed").await;
        db.close().await;
        return;
    }
    if !lost_host && matches!(case, "live_revoked" | "live_fenced") {
        let closed = crate::commands::chat::apply_chat_objective_outcome(
            &db,
            &created.id,
            created.revision,
            "turn",
            &outcome,
            None,
        )
        .await
        .unwrap();
        assert_pr_turn_settlement(&db, &closed, "failed").await;
        if case == "live_revoked" {
            assert_page_turn(&db, "failed").await;
        } else {
            let event = crate::commands::chat::persist_chat_objective_projection(&db, "turn", &closed)
                .await
                .unwrap()
                .unwrap();
            let crate::openrouter::types::StreamEvent::TurnActivityUpdated {
                status,
                terminal_reason,
                ..
            } = event
            else {
                panic!("wrong event");
            };
            assert_eq!(status, "failed");
            assert!(terminal_reason.unwrap().contains("复查凭据"));
        }
    } else if !lost_host {
        let parked = crate::commands::chat::apply_chat_objective_outcome(
            &db,
            &created.id,
            created.revision,
            "turn",
            &outcome,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            parked.status,
            crate::agent::objective::ObjectiveStatus::WaitingSystem
        );
        assert!(!parked.requires_user_action && parked.remediation_id.is_none());
        assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM delivery_runs WHERE run_kind='thin_pr_read_only' AND next_action_authorized<>0").fetch_one(&db).await.unwrap(),0);
        if mode == "thin" {
            assert_eq!(
            sqlx::query_as::<_, (String, i64)>(
                "SELECT state, consecutive_failures FROM thin_session_state WHERE session_id='s'"
            )
            .fetch_one(&db)
            .await
            .unwrap(),
            ("waiting_wake".into(), 0)
        );
        }
    }
    if !before_marker {
        sqlx::query("UPDATE chat_run_controls SET status='completed',settled_at=2 WHERE run_instance_id='run'")
            .execute(&db).await.unwrap();
    }
    let due = sqlx::query_scalar::<_, i64>("SELECT MAX(lease_expires_at) FROM delivery_runs")
        .fetch_one(&db)
        .await
        .unwrap();
    let revoke_before_park = matches!(case, "revoked_before_marker" | "revoked_before_park");
    if revoke_before_park {
        sqlx::raw_sql(
            "UPDATE sessions SET delivery_authorized=0; UPDATE sessions SET delivery_authorized=1",
        )
        .execute(&db)
        .await
        .unwrap();
    }
    if before_marker {
        std::process::exit(23);
    }
    drop(ctx);
    db.close().await;
    let db = crate::storage::db::connect(&uri).await.unwrap();
    check_restarted_case(case, temp.path(), db, &created.id, created.revision, due).await;
}

#[cfg(test)]
fn observation_facts(sha: &str) -> Value {
    json!({"url":"https://github.com/example/synthetic/pull/42","number":42,"state":"OPEN","headRefName":"topic","headRefOid":sha,"baseRefName":"main","isCrossRepository":false,"isDraft":false,"statusCheckRollup":[],"labels":[{"name":"merge-queue: armed"}]})
}

#[cfg(test)]
async fn check_restarted_case(
    case: &str,
    dir: &Path,
    db: sqlx::SqlitePool,
    id: &str,
    revision: i64,
    due: i64,
) {
    use crate::agent::objective::ObjectiveStore;
    let repo = dir.join("repo");
    let root = repo.as_path();
    let uri = format!("sqlite://{}?mode=rw", dir.join("case.db").display());
    let sha = delivery::git(root, &["rev-parse", "HEAD"]).unwrap();
    let mut facts = observation_facts(&sha);
    let before_marker = matches!(
        case,
        "before_marker" | "revoked_before_marker" | "fenced_before_marker"
    );
    let lost_host = before_marker || matches!(case, "lost_host" | "revoked_before_park");
    let revoke_before_park = matches!(case, "revoked_before_marker" | "revoked_before_park");
    let calls = std::cell::Cell::new(0);
    if before_marker {
        use crate::agent::thin_restart::{self, ResumeOrigin};
        // Even an exited process ID cannot manufacture a wait without its
        // matching restart interruption. A revoked grant must not do so either.
        let owner: String = sqlx::query_scalar(
            "SELECT created_process_instance FROM chat_run_controls WHERE run_instance_id='run'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        for stale in [false, true] {
            let mut tx = crate::storage::db::begin_write(&db).await.unwrap();
            let process = if stale {
                sqlx::query("UPDATE sessions SET delivery_authorized=0 WHERE id='s'")
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                owner.as_str()
            } else {
                "2147483645:other"
            };
            restore_interrupted_pr_wait(&mut tx, "s", "turn", process, due)
                .await
                .unwrap();
            assert!(sqlx::query_scalar::<_, bool>(
                "SELECT terminal_reason IS NULL FROM chat_turn_state WHERE root_turn_id='turn'"
            )
            .fetch_one(&mut *tx)
            .await
            .unwrap());
            tx.rollback().await.unwrap();
        }
        thin_restart::capture_restart_interruptions(&db)
            .await
            .unwrap();
        thin_restart::reconcile_interrupted_tool_calls_on_startup(&db)
            .await
            .unwrap();
        assert_eq!(
            ObjectiveStore::new(db.clone())
                .reconcile_stale_chat_run_controls(
                    &crate::agent::objective::current_process_instance()
                )
                .await
                .unwrap(),
            1
        );
        crate::agent::thin_derive::reconcile_orphan_turns(&db)
            .await
            .unwrap();
        crate::agent::thin_derive::settle_merged_sessions(&db)
            .await
            .unwrap();
        for origin in [ResumeOrigin::Startup, ResumeOrigin::Heartbeat] {
            assert!(
                origin
                    .candidates(&db, due + 900_000, |_| false)
                    .await
                    .unwrap()
                    .is_empty(),
                "registered PR must not restart the model on {origin:?}"
            );
        }
        assert!(thin_restart::claim_restart(&db, "s", "turn")
            .await
            .unwrap()
            .is_none());
    }
    if before_marker || case == "lost_host" {
        assert_page_turn(&db, "waiting").await;
    }
    if revoke_before_park
        || matches!(
            case,
            "fenced_before_marker" | "live_revoked" | "live_fenced"
        )
    {
        for allowed in [true, false] {
            observe_due_with(
                &db,
                allowed,
                || due,
                |_, _| async { panic!("stale grant caused a remote read") },
            )
            .await
            .unwrap();
        }
        assert_expiry(&db, due, true).await;
        let retired:(String, i64,i64)=sqlx::query_as(
            "SELECT status,next_action_authorized,(SELECT count(*) FROM delivery_run_events e
             WHERE e.run_id=r.id AND event_kind='thin_pr_settled') FROM delivery_runs r WHERE session_id='s'"
        ).fetch_one(&db).await.unwrap();
        assert_eq!(retired, ("failed".into(), 0, 1));
        db.close().await;
        return;
    }
    if lost_host {
        observe_due_with(
            &db,
            false,
            || due,
            |_, _| async { panic!("must recover waiting locally") },
        )
        .await
        .unwrap();
    }
    assert!(pr_observation_pending(&db, "s").await.unwrap());
    assert!(
        crate::commands::chat::persisted_pr_wait(&db, "turn", id, revision)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        crate::commands::chat::persisted_pr_wait(&db, "turn", id, revision + 1)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        crate::agent::thin_state::sweep(&db, due + crate::agent::thin_state::WAKE_EXPIRY_MS)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        crate::agent::thin_derive::derive_state(&db, "s")
            .await
            .unwrap()
            .state,
        crate::agent::thin_state::SessionState::WaitingWake
    );
    if case == "failure" {
        facts["statusCheckRollup"] = json!([{"conclusion":"FAILURE","status":"COMPLETED"}]);
    } else {
        facts["state"] = json!("MERGED");
    }
    observe_due_with(
        &db,
        false,
        || due,
        |_, _| async { panic!("paused policy must not read GitHub") },
    )
    .await
    .unwrap();
    if case == "cancelled_check" {
        facts["statusCheckRollup"] = json!([{"conclusion":"CANCELLED","status":"COMPLETED"}]);
    }
    if case == "detached" {
        delivery::git(root, &["checkout", "--detach", "HEAD"]).unwrap();
    }
    if matches!(case, "broken_grant" | "lost_grant" | "broken_grant_rebound") {
        let op = if case == "lost_grant" {
            "DELETE FROM delivery_run_events WHERE event_kind='thin_pr_registered'"
        } else {
            "UPDATE delivery_run_events SET detail_json='{' WHERE event_kind='thin_pr_registered'"
        };
        assert_eq!(
            sqlx::query(op).execute(&db).await.unwrap().rows_affected(),
            1
        );
        if case == "broken_grant_rebound" {
            sqlx::query("UPDATE objective_bindings SET resource_generation=resource_generation+1 WHERE resource_id='turn'")
                .execute(&db).await.unwrap();
        }
        observe_due_with(
            &db,
            true,
            || due,
            |_, _| async { panic!("invalid registration queried GitHub") },
        )
        .await
        .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM messages WHERE role='assistant'")
                .fetch_one(&db)
                .await
                .unwrap(),
            0
        );
        assert_expiry(&db, due, case != "broken_grant_rebound").await;
        db.close().await;
        return;
    }
    if case == "fenced_after_park" {
        crate::agent::stop_fence::record_stop(&db, "s", "revoked", None)
            .await
            .unwrap();
        assert!(!pr_observation_pending(&db, "s").await.unwrap());
        assert_page_turn(&db, "waiting").await;
        observe_due_with(
            &db,
            true,
            || due,
            |_, _| async { panic!("fenced PR queried") },
        )
        .await
        .unwrap();
        assert_expiry(&db, due, true).await;
        assert!(crate::agent::stop_fence::stop_fence(&db, "s")
            .await
            .unwrap()
            .is_some());
        db.close().await;
        return;
    }
    if case == "revoked_before_due" {
        sqlx::query("UPDATE sessions SET delivery_authorized=0")
            .execute(&db)
            .await
            .unwrap();
        observe_due_with(
            &db,
            true,
            || due,
            |_, _| async { panic!("revoked PR queried") },
        )
        .await
        .unwrap();
        assert_page_turn(&db, "waiting").await;
        assert_expiry(&db, due, true).await;
        assert_page_turn(&db, "failed").await;
        db.close().await;
        return;
    }
    let network = matches!(case, "network_recovery" | "network_exhaustion" | "read_eof");
    let mut due = due;
    if network {
        for delay in [180_000, 360_000] {
            let attempts = std::cell::Cell::new(0);
            observe_due_with(
                &db,
                true,
                || due,
                |_, url| {
                    assert_eq!(url, facts["url"]);
                    attempts.set(attempts.get() + 1);
                    std::future::ready(Err(if case == "read_eof" {
                        "Post https://api.github.com/graphql: unexpected EOF"
                    } else {
                        "HTTP 503 Service Unavailable"
                    }
                    .into()))
                },
            )
            .await
            .unwrap();
            assert_eq!(attempts.get(), 1);
            let (next, receipts):(Option<i64>, i64) = sqlx::query_as(
                "SELECT lease_expires_at,(SELECT count(*) FROM delivery_run_events WHERE event_kind='thin_pr_observed')
                 FROM delivery_runs WHERE session_id='s' AND status='waiting' AND next_action_authorized=0"
            ).fetch_one(&db).await.unwrap();
            assert_eq!(
                (next, receipts),
                (Some(due + delay), 0),
                "only recheck the registered PR after backoff"
            );
            due += delay;
            observe_due_with(
                &db,
                true,
                || due - 1,
                |_, _| async { panic!("early retry") },
            )
            .await
            .unwrap();
        }
    }
    for time in [due - 1, due] {
        observe_due_with(
            &db,
            true,
            || time,
            |_, url| {
                assert_eq!(url, facts["url"]);
                calls.set(calls.get() + 1);
                std::future::ready(if case == "network_exhaustion" {
                    Err("connection reset by peer".into())
                } else {
                    Ok(facts.to_string())
                })
            },
        )
        .await
        .unwrap();
        assert_eq!(calls.get(), usize::from(time >= due && case != "detached"));
    }
    db.close().await;
    let mut db = crate::storage::db::connect(&uri).await.unwrap();
    if case == "switched_after_read" {
        delivery::git(root, &["checkout", "-b", "other"]).unwrap();
    }
    let change=match case {
        "corrupt"=>"UPDATE delivery_run_events SET detail_json='{}' WHERE event_kind='thin_pr_observed'",
        "bad_json"=>"UPDATE delivery_run_events SET detail_json='{' WHERE event_kind='thin_pr_observed'",
        "merged_changed"=>"UPDATE delivery_run_events SET detail_json=json_set(detail_json,'$.observed.state','OPEN') WHERE event_kind='thin_pr_observed'",
        "target_changed"=>"UPDATE delivery_runs SET base_branch='other' WHERE run_kind='thin_pr_read_only'",
        "source_changed"=>"UPDATE delivery_run_events SET detail_json=json_set(detail_json,'$.expected.headRefName','other','$.observed.headRefName','other') WHERE event_kind='thin_pr_observed'",
        "number_changed"=>"UPDATE delivery_run_events SET detail_json=json_set(detail_json,'$.expected.number',43,'$.observed.number',43) WHERE event_kind='thin_pr_observed'",
        "pr"=>"UPDATE thin_delivery_refs SET pr_number=43; UPDATE thin_external_observations SET pr_number=43,completed_reason='PR #43 已合并'",
        "turn"=>"INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('new','s','user','new task',99)",
        "binding"=>"UPDATE objective_bindings SET resource_generation=resource_generation+1 WHERE resource_id='turn'",
        "pending"=>"UPDATE objectives SET requested_acceptance='live_verification'",
        "parallel"=>"INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at) VALUES ('other','s','working','working',2,2)",
        "revoked"=>"UPDATE sessions SET delivery_authorized=0; UPDATE sessions SET delivery_authorized=1",
        "revision"=>"UPDATE objectives SET revision=revision+1",
        "later_run"=>"INSERT INTO chat_run_controls(run_instance_id,session_id,root_turn_id,status,created_process_instance,created_at,updated_at) VALUES ('run-new','s','turn','active','another',2,2)",
        "rollback"=>"CREATE TRIGGER fault BEFORE UPDATE OF state ON thin_session_state WHEN NEW.state='ended' BEGIN SELECT RAISE(ABORT,'offline'); END",
        _=>"SELECT 1",
    };
    sqlx::raw_sql(change).execute(&db).await.unwrap();
    if case == "wakeable" {
        // A previous release could leave a live process with a pending wake.
        crate::agent::background_tasks::ensure_schema(&db).await.unwrap();
        sqlx::query("INSERT INTO background_tasks
            (id,session_id,root_turn_id,command,cwd,source,status,output_path,created_at,timeout_sec,wake_state)
            VALUES('legacy','s','turn','synthetic','.','agent_decided','running','out',1,60,'pending')")
            .execute(&db).await.unwrap();
        observe_due_with(&db, false, || due + 1, |_, _| async {
            panic!("a persisted merge must not be polled again")
        }).await.unwrap();
        let held: (String, i64, i64) = sqlx::query_as(
            "SELECT t.status,
               (SELECT count(*) FROM messages WHERE session_id='s' AND role='assistant'),
               (SELECT count(*) FROM delivery_run_events WHERE event_kind='thin_pr_settled')
             FROM chat_turn_state t WHERE t.root_turn_id='turn'",
        ).fetch_one(&db).await.unwrap();
        assert_eq!(held, ("waiting".into(), 0, 0), "do not retire a live wait");
        sqlx::query("UPDATE background_tasks SET status='completed', wake_state='none' WHERE id='legacy'")
            .execute(&db).await.unwrap();
    }
    if case == "rollback" {
        observe_due_with(
            &db,
            false,
            || due + 1,
            |_, _| async { panic!("no second remote call") },
        )
        .await
        .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM messages WHERE role='assistant'")
                .fetch_one(&db)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM delivery_run_events WHERE event_kind='thin_pr_settled'"
            )
            .fetch_one(&db)
            .await
            .unwrap(),
            0
        );
        sqlx::query("DROP TRIGGER fault")
            .execute(&db)
            .await
            .unwrap();
    }
    for _ in 0..2 {
        db.close().await;
        db = crate::storage::db::connect(&uri).await.unwrap();
        observe_due_with(
            &db,
            false,
            || due + 500000,
            |_, _| async { panic!("terminal PR queried again") },
        )
        .await
        .unwrap();
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM delivery_run_events WHERE event_kind='thin_pr_observed'"
        )
        .fetch_one(&db)
        .await
        .unwrap(),
        1
    );
    let messages =
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM messages WHERE role='assistant'")
            .fetch_one(&db)
            .await
            .unwrap();
    let settled = sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM delivery_run_events WHERE id LIKE 'settled:%'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    if !matches!(
        case,
        "current"
            | "wakeable"
            | "rollback"
            | "failure"
            | "replace"
            | "lost_host"
            | "before_marker"
            | "detached"
            | "switched_after_read"
            | "cancelled_check"
            | "network_recovery"
            | "read_eof"
            | "network_exhaustion"
    ) {
        assert_eq!((messages, settled), (0, 0), "{case}");
        assert_ne!(
            sqlx::query_scalar::<_, String>(
                "SELECT state FROM thin_session_state WHERE session_id='s'"
            )
            .fetch_one(&db)
            .await
            .unwrap(),
            "ended"
        );
        if matches!(
            case,
            "revoked" | "corrupt" | "bad_json" | "later_run" | "turn" | "merged_changed"
        ) {
            assert_expiry(
                &db,
                due,
                matches!(case, "revoked" | "corrupt" | "bad_json" | "merged_changed"),
            )
            .await;
        }
        db.close().await;
        return;
    }
    assert_eq!((messages, settled), (1, 1));
    let expected = if matches!(
        case,
        "failure" | "detached" | "switched_after_read" | "network_exhaustion"
    ) {
        "failed"
    } else {
        "completed"
    };
    let (state,turn,run,text):(String,String,String,String)=sqlx::query_as(
        "SELECT h.state,t.status,r.status,m.content FROM thin_session_state h
          JOIN chat_turn_state t ON h.session_id=t.session_id JOIN delivery_runs r ON r.root_turn_id=t.root_turn_id
          JOIN messages m ON m.id=t.visible_final_message_id WHERE h.session_id='s'").fetch_one(&db).await.unwrap();
    assert_eq!(
        (state.as_str(), turn.as_str(), run.as_str()),
        ("ended", expected, expected)
    );
    assert!(text.contains(if case == "failure" {
        "检查未通过"
    } else if case == "network_exhaustion" {
        "无法核实"
    } else if matches!(case, "detached" | "switched_after_read") {
        "已停止复查"
    } else {
        "已合并"
    }));
    if matches!(case, "failure" | "current") {
        let closed = ObjectiveStore::new(db.clone()).get(id).await.unwrap().unwrap();
        assert_pr_turn_settlement(&db, &closed, expected).await;
        // The message prefix alone must not settle a different delivery run.
        let moved = sqlx::query("UPDATE delivery_runs SET root_turn_id='other' WHERE session_id='s'")
            .execute(&db).await.unwrap();
        assert_eq!(moved.rows_affected(), 1);
        assert_eq!(crate::commands::chat::committed_chat_settlement_status(
            &db, "s", "turn", &closed,
        ).await, "waiting_system");
    }
    assert!(!text.contains("observe:"));
    db.close().await;
}

#[cfg(test)]
async fn assert_pr_turn_settlement(
    db: &sqlx::SqlitePool,
    closed: &crate::agent::objective::ObjectiveSnapshot,
    expected: &str,
) {
    use crate::commands::chat;
    let event = chat::persist_chat_objective_projection(db, "turn", closed).await.unwrap().unwrap();
    let crate::openrouter::types::StreamEvent::TurnActivityUpdated { status, .. } = event else {
        panic!("missing PR activity");
    };
    assert_eq!(status, expected);
    let terminal = if expected == "failed" { "system_incident" } else { "completed" };
    use chat::committed_chat_settlement_status as settlement;
    assert_eq!(settlement(db, "s", "turn", closed).await, terminal, "PR closeout must settle the same turn");
    assert_eq!(settlement(db, "other", "turn", closed).await, "waiting_system");
    assert_eq!(settlement(db, "s", "other", closed).await, "waiting_system");
    let mut stale = closed.clone();
    stale.revision -= 1;
    assert_eq!(settlement(db, "s", "turn", &stale).await, "waiting_system");
    let mut foreign = closed.clone();
    foreign.id.push_str("-other");
    assert_eq!(settlement(db, "s", "turn", &foreign).await, "waiting_system");
}

#[cfg(test)]
async fn assert_page_turn(db: &sqlx::SqlitePool, expected: &str) {
    let page = crate::commands::session::load_message_page(db, "s", None, 1)
        .await
        .unwrap();
    let row = page
        .turn_states
        .iter()
        .find(|t| t.root_turn_id == "turn")
        .unwrap();
    assert!(row.is_current_objective_turn);
    assert_eq!(
        row.status, expected,
        "readback {:?} {:?}",
        row.terminal_reason, row.recent_activity_kind
    );
    assert_ne!(row.terminal_reason.as_deref(), Some("thin_pr_observation"));
}

#[cfg(test)]
async fn assert_expiry(db: &sqlx::SqlitePool, due: i64, owns_wait: bool) {
    let expired = due + crate::agent::thin_state::WAKE_EXPIRY_MS + 1;
    assert_eq!(
        crate::agent::thin_state::sweep(db, expired).await.unwrap(),
        0,
        "generic expiry must not consume a PR wait without checking its owner"
    );
    for _ in 0..2 {
        observe_due_with(
            db,
            false,
            || expired,
            |_, _| async { panic!("expired PR queried") },
        )
        .await
        .unwrap();
    }
    let actual:(String,String,Option<String>,i64)=sqlx::query_as(
        "SELECT h.state,t.status,h.failure_signature,(SELECT COUNT(*) FROM messages WHERE role='assistant')
         FROM thin_session_state h JOIN chat_turn_state t ON h.session_id=t.session_id WHERE t.root_turn_id='turn'"
    ).fetch_one(db).await.unwrap();
    if owns_wait {
        assert_eq!(
            actual,
            (
                "ended".into(),
                "failed".into(),
                Some("pr_observation_failed".into()),
                1
            )
        );
    } else {
        assert_eq!(actual, ("waiting_wake".into(), "waiting".into(), None, 0));
    }
}
