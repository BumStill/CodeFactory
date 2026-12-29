//! Exercise the handoff between archive cleanup and chat restart, without
//! accepting a user database, project or recovery token as an input.
use super::turn_directory::{check_tool, identity, load, Binding, Turn};
use crate::agent::execution_workspace::{
    allocate_or_attach, run_cleanup_pass, verify_objective_workspace, ExecutionWorkspaceRequest,
};
use crate::agent::objective::{current_process_instance, ObjectiveKind, ObjectiveStore};
use crate::agent::TurnCapability;
use crate::storage::db::{connect, connect_startup};
use anyhow::{ensure, Context, Result};
use codefactory_agent_loop::tool::MutationPermit;
use std::fs;
use std::path::{Path, PathBuf};

// Use the same Git runner (including Windows path handling) as cleanup.
type Git = fn(&Path, &[&str]) -> Result<String>;
const SESSION: &str = "archive-resume";
const FIRST: &str = "first";
const LAST: &str = "follow-up";

#[cfg_attr(test, derive(serde::Serialize, serde::Deserialize))]
struct Archived {
    objective: String,
    checkout: PathBuf,
    branch: String,
    tip: String,
    process: String,
    execution: String,
}

fn db_url(dir: &Path) -> String {
    format!("sqlite://{}?mode=rwc", dir.join("resume.db").display())
}

async fn archive(dir: &Path, git: Git, simulate_exit: bool) -> Result<Archived> {
    let repo = dir.join("source");
    let container = dir.join("managed");
    fs::create_dir(&repo)?;
    git(&repo, &["init", "-b", "main"])?;
    git(&repo, &["config", "user.name", "CodeFactory Smoke"])?;
    git(
        &repo,
        &["config", "user.email", "smoke@codefactory.invalid"],
    )?;
    git(&repo, &["config", "commit.gpgsign", "false"])?;
    fs::write(repo.join("removed"), "base")?;
    git(&repo, &["add", "removed"])?;
    git(&repo, &["commit", "-m", "base"])?;

    let db = connect(&db_url(dir)).await?;
    sqlx::query(
        "INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode)
                 VALUES (?,'archive',?,'fixture',1,1,'legacy')",
    )
    .bind(SESSION)
    .bind(repo.to_str().context("fixture path")?)
    .execute(&db)
    .await?;
    let store = ObjectiveStore::new(db.clone());
    let mut previous = None;
    for (time, root, prior) in [(1, FIRST, None), (2, LAST, Some(FIRST))] {
        sqlx::query(
            "INSERT INTO messages(id,session_id,role,content,created_at)
                     VALUES (?,?,'user','Implement the local change',?)",
        )
        .bind(root)
        .bind(SESSION)
        .bind(time)
        .execute(&db)
        .await?;
        sqlx::query("INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at)
                     VALUES (?,?,'planning','active',?,?)")
            .bind(root).bind(SESSION).bind(time).bind(time).execute(&db).await?;
        let objective = store
            .ensure_or_continue_chat_objective(
                SESSION,
                root,
                prior,
                ObjectiveKind::LocalMutation,
                "validated_change",
            )
            .await?;
        let ws = allocate_or_attach(
            &db,
            ExecutionWorkspaceRequest {
                objective_id: objective.id.clone(),
                session_id: Some(SESSION.into()),
                source_cwd: repo.clone(),
                workspace_container: container.clone(),
                process_instance: current_process_instance(),
            },
        )
        .await?;
        let checkout = &ws.worktree_path;
        let binding = Binding {
            objective: objective.id.clone(),
            source: identity(&repo)?,
            execution: identity(checkout)?,
        };
        sqlx::query(
            "INSERT INTO gate_events(id,session_id,kind,content,created_at)
                     VALUES (?,?,'turn_directory',?,?)",
        )
        .bind(format!("turn-directory:{root}"))
        .bind(SESSION)
        .bind(serde_json::to_string(&binding)?)
        .bind(time)
        .execute(&db)
        .await?;
        if prior.is_some() {
            ensure!(
                previous.as_ref() == Some(&ws.id)
                    && objective.root_turn_id.as_deref() == Some(FIRST)
                    && objective.resume_cursor.as_deref() == Some(LAST),
                "follow-up detached from original workspace"
            );
        }
        fs::write(checkout.join("progress"), root)?;
        git(checkout, &["add", "progress"])?;
        git(checkout, &["commit", "-m", root])?;
        previous = Some(ws.id.clone());
        if root == FIRST {
            continue;
        }
        fs::write(checkout.join("draft"), "unfinished")?;
        fs::remove_file(checkout.join("removed"))?;
        let tip = git(checkout, &["rev-parse", "HEAD"])?;
        let stale = chrono::Utc::now().timestamp_millis() - 25 * 3600 * 1000;
        sqlx::query("UPDATE execution_workspaces SET updated_at=?,lease_expires_at=? WHERE id=?")
            .bind(stale)
            .bind(stale)
            .bind(&ws.id)
            .execute(&db)
            .await?;
        let closed = run_cleanup_pass(&db, &container, "archive-smoke").await?;
        ensure!(
            closed.closed == 1
                && closed.preserved == 0
                && !checkout.try_exists()?
                && git(&repo, &["branch", "--list", &ws.branch_name])?.is_empty(),
            "workspace not archived"
        );
        // Closing a pool does not change the process token. Only the packaged
        // single-process smoke substitutes this owner, never a retry or claim.
        if simulate_exit {
            ensure!(
                sqlx::query(
                    "UPDATE objectives SET last_observed_process_instance='prior-smoke-process'
                                 WHERE id=? AND status='active'"
                )
                .bind(&objective.id)
                .execute(&db)
                .await?
                .rows_affected()
                    == 1
            );
        }
        db.close().await;
        return Ok(Archived {
            objective: objective.id,
            checkout: ws.worktree_path,
            branch: ws.branch_name,
            tip,
            process: current_process_instance(),
            execution: binding.execution,
        });
    }
    anyhow::bail!("missing follow-up")
}

async fn reopen(dir: &Path, git: Git, old: Archived, cancel: bool) -> Result<()> {
    let work = &old.checkout;
    let db = connect_startup(&db_url(dir)).await?;
    // A subprocess may see /private/var even when its parent used /var.
    // As in chat startup, keep the exact session spelling for authorization.
    let repo = PathBuf::from(
        sqlx::query_scalar::<_, String>("SELECT cwd FROM sessions WHERE id=?")
            .bind(SESSION)
            .fetch_one(&db)
            .await?,
    );
    ensure!(repo.canonicalize()? == dir.join("source").canonicalize()?);
    ensure!(
        !work.try_exists()?
            && work
                .parent()
                .context("workspace parent")?
                .canonicalize()?
                .starts_with(dir.join("managed").canonicalize()?)
    );
    let store = ObjectiveStore::new(db.clone());
    ensure!(
        store
            .reconcile_stale_active_objectives(&current_process_instance())
            .await?
            == 1
    );
    ensure!(store.reconcile_stale_chat_turns().await? == 0);
    let owner = "archive-worker";
    let mut claims = store.claim_due_remediations(owner, 2, 60_000).await?;
    ensure!(claims.len() == 1, "expected a single recovery claim");
    let claim = claims.remove(0);
    ensure!(
        claim.failure_code == "process_restarted"
            && claim.objective.id == old.objective
            && claim.objective.root_turn_id.as_deref() == Some(FIRST)
            && claim.objective.resume_cursor.as_deref() == Some(LAST),
        "wrong chat turn reclaimed"
    );
    let permit = MutationPermit {
        objective_id: old.objective.clone(),
        remediation_id: claim.remediation_id,
        owner: owner.into(),
        claim_epoch: claim.claim_epoch,
        binding_id: claim.binding_id,
        resource_generation: claim.resource_generation,
    };
    ensure!(store.claim_is_current(&permit).await?);
    let run = crate::ChatRunControl::pending();
    super::register_chat_run_control(&db, &run, SESSION).await?;
    super::bind_chat_run_root(&db, &run.run_instance_id, SESSION, LAST).await?;
    ensure!(super::bind_chat_run_objective(
        &db,
        &run.run_instance_id,
        SESSION,
        LAST,
        &old.objective,
        claim.objective.revision
    )
    .await?
    .is_none());
    let turn = Turn {
        session: SESSION,
        root: LAST,
        objective: &old.objective,
    };
    let prepare = || {
        turn.prepare_claimed_workspace(&db, &repo, TurnCapability::Implement, &run, &permit, || {
            Ok(dir.join("managed"))
        })
    };
    if cancel {
        store.request_chat_session_cancel(SESSION).await?;
        ensure!(
            sqlx::query_scalar::<_, bool>(
                "SELECT status='requested' FROM chat_session_cancel_intents WHERE session_id=?"
            )
            .bind(SESSION)
            .fetch_one(&db)
            .await?
        );
        ensure!(
            prepare().await.is_err()
                && !work.try_exists()?
                && git(&repo, &["branch", "--list", &old.branch])?.is_empty()
                && sqlx::query_scalar::<_, bool>(
                    "SELECT state='closed' AND closed_at IS NOT NULL
                FROM execution_workspaces WHERE objective_id=?"
                )
                .bind(&old.objective)
                .fetch_one(&db)
                .await?,
            "cancelled archive was reopened"
        );
    } else {
        ensure!(
            prepare().await?.as_ref() == Some(work),
            "did not restore the original path"
        );
        ensure!(
            git(work, &["rev-parse", "HEAD"])? == old.tip
                && git(work, &["branch", "--show-current"])? == old.branch
                && git(work, &["show", "HEAD~1:progress"])? == FIRST
                && fs::read_to_string(work.join("progress"))? == LAST
                && fs::read_to_string(work.join("draft"))? == "unfinished"
                && !work.join("removed").try_exists()?,
            "commits or pending changes lost"
        );
        ensure!(
            load(&db, SESSION, LAST)
                .await?
                .context("missing follow-up binding")?
                .execution
                == identity(work)?
        );
        check_tool(&db, SESSION, LAST, work).await?;
        verify_objective_workspace(&db, &old.objective, work).await?;
        fs::write(work.join("draft"), "post-recovery")?;
        ensure!(
            prepare().await?.is_none()
                && fs::read_to_string(work.join("draft"))? == "post-recovery"
                && store.claim_is_current(&permit).await?,
            "repeat recovery overwrote a later edit"
        );
    }
    ensure!(load(&db, SESSION, FIRST).await?.context("missing original binding")?.execution == old.execution
        && sqlx::query_scalar::<_,bool>(
            "SELECT status='completed' AND terminal_reason='superseded_by_user_reprompt' AND completed_at IS NOT NULL
             FROM chat_turn_state WHERE session_id=? AND root_turn_id=?")
            .bind(SESSION).bind(FIRST).fetch_one(&db).await?, "original turn was reactivated or rebound");
    ensure!(
        git(&repo, &["status", "--porcelain"])?.is_empty()
            && fs::read_to_string(repo.join("removed"))? == "base",
        "source checkout changed"
    );
    db.close().await;
    Ok(())
}

pub(crate) async fn run(git: Git) -> Result<serde_json::Value> {
    for cancel in [false, true] {
        let dir = tempfile::tempdir()?;
        let old = Box::pin(archive(dir.path(), git, true)).await?;
        ensure!(old.process == current_process_instance());
        Box::pin(reopen(dir.path(), git, old, cancel)).await?;
    }
    Ok(serde_json::json!({
        "mode": "reopened_database_simulated_prior_owner",
        "resumed_latest_turn": true, "restored_local_changes": true,
        "repeat_safe": true, "cancel_blocked": true
    }))
}

// Only the test binary may start a child. The packaged entry has no option
// to select an existing directory, read a proof, or supply an owner.
#[cfg(test)]
pub(crate) async fn across_processes(git: Git) -> Result<()> {
    const SEED: &str = "CODEFACTORY_TEST_045D_ARCHIVE_SEED";
    const PREFIX: &str = "cf-archive-follow-up-";
    if std::env::var_os(SEED).is_some() {
        let dir = std::env::current_dir()?;
        ensure!(
            dir.canonicalize()?.parent() == Some(std::env::temp_dir().canonicalize()?.as_path())
                && dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(PREFIX))
                && dir.read_dir()?.next().is_none()
        );
        let old = Box::pin(archive(&dir, git, false)).await?;
        fs::write(dir.join("proof.json"), serde_json::to_vec(&old)?)?;
        return Ok(());
    }
    for cancel in [false, true] {
        let temp = tempfile::Builder::new().prefix(PREFIX).tempdir()?;
        let dir = temp.path();
        let child = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "agent::execution_workspace::dot045d_archive_followup_across_startup",
                "--nocapture",
            ])
            .env(SEED, "1")
            .current_dir(dir)
            .output()?;
        ensure!(
            child.status.success(),
            "archive seed failed: {}",
            String::from_utf8_lossy(&child.stderr)
        );
        let old: Archived = serde_json::from_slice(&fs::read(dir.join("proof.json"))?)?;
        ensure!(old.process != current_process_instance());
        Box::pin(reopen(dir, git, old, cancel)).await?;
    }
    Ok(())
}
