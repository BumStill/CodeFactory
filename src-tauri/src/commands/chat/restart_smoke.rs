// SPDX-License-Identifier: Apache-2.0
//! Production admission / wait / tool paths, orchestrated only by the history smoke.
use super::{
    admit_chat_run, admit_persisted_chat_turn, admit_scheduled_resume,
    apply_chat_objective_outcome, bind_thin_restart, clear_chat_running_if_current,
    consume_requested_chat_cancel, finish_restart_setup, prepare_restart_dispatch,
    settle_chat_run_control, start_restart_dispatch, thin_resume_contract, turn_directory,
    ChatRunningSetupGuard,
};
use crate::agent::{
    history_session_smoke::restart::{self, ANSWER, R, S},
    objective::{current_process_instance, ObjectiveStore},
    thin_restart::{self, ResumeOrigin, MODEL_WAKE},
    thin_state::{self, SessionState, ThinState},
    usage_windows::model_wait,
    TurnCapability,
};
use crate::{ChatCancelMap, ChatRunControl};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::{
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::time::timeout;

const PROMPT: &str = "Edit note.txt once locally and report the result.";
fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}
fn live(session: &str) -> bool {
    crate::session_executor_alive(session) != Some(false)
}
fn control() -> Arc<ChatRunControl> {
    Arc::new(ChatRunControl::pending())
}

// Use the same credential-blind candidate resolution as chat. Only the
// isolated loopback fixture exists here. Never resolve a key or open a route.
pub(crate) fn loopback_route(
    address: std::net::SocketAddr,
) -> Result<crate::agent::failover::ActiveRouteState> {
    use crate::agent::failover::{ActiveRouteState, EndpointHealthRegistry, RouteCandidatePlan};
    use crate::config::settings::{ApiStyle, Endpoint, Settings};
    ensure!(address.ip().is_loopback() && address.port() != 0);
    let name = "m1-loopback";
    let model = "synthetic-model";
    let base_url = format!("http://{address}");
    let endpoint = Endpoint {
        base_url: base_url.clone(),
        key_ref: Some("synthetic-loopback-only".into()),
        api_style: ApiStyle::Openai,
        custom_models: Vec::new(),
        active_model: Some(model.into()),
    };
    let settings = Settings {
        default_endpoint: name.into(),
        default_model: model.into(),
        endpoints: [(name.to_owned(), endpoint)].into(),
        ..Settings::default()
    };
    let mut resolved = super::resolve_route_candidates(&settings, model);
    ensure!(resolved.candidates.len() == 1);
    let route = resolved.candidates.pop().context("loopback candidate missing")?;
    ensure!(route.base_url == base_url && route.endpoint_name == name && route.model_id == model);
    Ok(ActiveRouteState::from_plan_with_health(
        RouteCandidatePlan::new(route),
        EndpointHealthRegistry::new(Duration::from_secs(60)),
    ))
}

pub(crate) struct First {
    startup: Value,
    seed_pid: u32,
    objective: String,
    revision: i64,
    seed_run: String,
    edit_run: String,
    before: i64,
    after: i64,
    due: i64,
}

async fn directory(
    db: &SqlitePool,
    work: &Path,
    objective: &str,
    entry: turn_directory::Entry,
) -> Result<()> {
    ensure!(!crate::agent::execution_workspace::is_git_repository(work));
    let turn = turn_directory::Turn {
        session: S,
        root: R,
        objective,
    };
    let actual = Box::pin(turn.resolve_chat_execution_cwd(
        || unreachable!("no managed Git worktree"),
        db,
        work.to_str().context("path")?,
        TurnCapability::Implement,
        false,
        entry,
    ))
    .await?;
    ensure!(actual == work);
    Ok(())
}

// No edit, dispatch, HTTP request or sleep in the command-line worker.
pub(crate) async fn seed(db: &SqlitePool, work: &Path) -> Result<()> {
    sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,permission_mode,created_at,updated_at,delivery_mode)
        VALUES (?,'synthetic',?,'synthetic-model','trusted',1,1,'thin')")
        .bind(S).bind(work.to_str().context("path")?).execute(db).await?;
    let ctl = ChatRunControl::pending();
    let a = Box::pin(admit_persisted_chat_turn(db, &ctl, S, Some(R), PROMPT)).await?;
    ensure!(a.root_turn_id == R && !a.already_settled && !a.cancel_requested);
    ensure!(a.contract.capability == TurnCapability::Implement);
    ensure!(a.directory_entry == turn_directory::Entry::FirstAdmission);
    Box::pin(directory(db, work, &a.objective.id, a.directory_entry)).await?;
    thin_state::save(db, S, &ThinState::running()).await?;
    restart::active(db).await?;
    Ok(())
}

async fn counts(db: &SqlitePool) -> Result<[i64; 3]> {
    let has_table: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='thin_restart_claims')"
    ).fetch_one(db).await?;
    let claims = if has_table {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM thin_restart_claims")
            .fetch_one(db)
            .await?
    } else {
        0
    };
    let (preparations, active): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM thin_restart_preparations),
                (SELECT count(*) FROM chat_run_controls WHERE status='active' AND settled_at IS NULL)"
    ).fetch_one(db).await?;
    Ok([claims, preparations, active])
}

async fn history(db: &SqlitePool) -> Result<Vec<crate::storage::Message>> {
    let mut rows = crate::storage::load_agent_history(db, S).await?;
    let c = thin_resume_contract(db, S, R, PROMPT, &mut rows, TurnCapability::Deliver)
        .await?
        .context("missing thin contract")?;
    ensure!(c.capability == TurnCapability::Implement && !c.grants.explicit_read_only);
    Ok(rows)
}

async fn release(
    db: &SqlitePool,
    runs: &ChatCancelMap,
    guard: &mut ChatRunningSetupGuard,
) -> Result<()> {
    ensure!(settle_chat_run_control(db, &guard.control.run_instance_id)
        .await?
        .is_none());
    clear_chat_running_if_current(runs, S, &guard.control).await;
    guard.disarm();
    ensure!(!live(S) && runs.lock().await.is_empty());
    Ok(())
}

async fn attempts(db: &SqlitePool) -> Result<[i64; 2]> {
    let (wait, retry): (i64, i64) = sqlx::query_as(
        "SELECT w.attempts, t.attempts FROM model_availability_waits w
         JOIN model_transient_retries t USING(session_id)
         WHERE w.session_id=? AND t.endpoint='m1-loopback'
         AND (SELECT count(*) FROM model_transient_retries)=1",
    )
    .bind(S)
    .fetch_one(db)
    .await?;
    Ok([wait, retry])
}

pub(crate) async fn interrupt(db: &SqlitePool, work: &Path, seed_pid: u32) -> Result<First> {
    let (seed_run, owner, objective, revision, progress): (String, String, String, i64, i64) =
        sqlx::query_as("SELECT c.run_instance_id,c.created_process_instance,o.id,o.revision,t.updated_at
         FROM chat_run_controls c JOIN chat_turn_state t USING(session_id,root_turn_id,objective_id)
         JOIN objectives o ON o.id=t.objective_id AND c.objective_revision=o.revision
         JOIN sessions s ON s.id=c.session_id AND s.delivery_mode='thin'
         WHERE c.status='active' AND c.session_id=? AND c.root_turn_id=? AND t.completed_at IS NULL")
        .bind(S).bind(R).fetch_one(db).await?;
    let dead = thin_restart::process_instance_exited(&owner);
    ensure!(dead && seed_pid != std::process::id() && owner.starts_with(&format!("{seed_pid}:")));
    thin_restart::capture_restart_interruptions(db).await?;
    ensure!(
        ObjectiveStore::new(db.clone())
            .reconcile_stale_chat_run_controls(&current_process_instance())
            .await?
            == 1
    );

    let runs = ChatCancelMap::default();
    let reserved = AtomicBool::new(false);
    let busy_owner = control();
    admit_chat_run(&runs, &reserved, S, busy_owner.clone()).await?;
    ensure!(ResumeOrigin::Startup.candidates(db, now(), live).await? == [S]);
    let ctl = control();
    let mut pending = Box::pin(admit_scheduled_resume(
        db,
        &runs,
        &reserved,
        S,
        R,
        Some((&objective, revision)),
        ctl.clone(),
    ));
    ensure!(timeout(Duration::from_millis(40), pending.as_mut())
        .await
        .is_err());
    let busy = counts(db).await?;
    ensure!(
        busy == [0, 0, 0]
            && runs
                .lock()
                .await
                .get(S)
                .is_some_and(|c| Arc::ptr_eq(c, &busy_owner))
    );
    reserved.store(true, Ordering::SeqCst);
    clear_chat_running_if_current(&runs, S, &busy_owner).await;
    // Poll the SAME future past a 500ms update-reservation recheck.
    ensure!(timeout(Duration::from_millis(620), pending.as_mut())
        .await
        .is_err());
    let held = counts(db).await?;
    ensure!(held == [0, 0, 0] && !live(S) && runs.lock().await.is_empty());
    reserved.store(false, Ordering::SeqCst);
    let (mut guard, key) = timeout(Duration::from_secs(10), pending.as_mut())
        .await??
        .context("lost deferred startup")?;
    drop(pending);
    let released = counts(db).await?;
    ensure!(released == [1, 1, 1] && key == format!("turn:{R}"));
    ensure!(consume_requested_chat_cancel(db, &ctl.run_instance_id)
        .await?
        .is_none());
    let mut rows = history(db).await?;
    let first = prepare_restart_dispatch(db, &mut guard, &key).await?;
    let duplicate = start_restart_dispatch(db, S, &key, &ctl).await?;
    ensure!(first && !duplicate);
    Box::pin(directory(
        db,
        work,
        &objective,
        turn_directory::Entry::Resume,
    ))
    .await?;
    ensure!(
        thin_restart::restart_file_proofs(db, S, R, &ctl.run_instance_id, work)
            .await?
            .is_some_and(|files| files.is_empty())
    );
    ensure!(finish_restart_setup(db, &mut guard, &key, progress, &mut rows).await?);
    restart::active(db).await?;
    Box::pin(restart::edit(db, work, &ctl, false)).await?;
    let error = Box::pin(restart::offline_error()).await?;
    let before = now();
    let state = Box::pin(thin_state::settle_error(db, S, R, &error)).await?;
    let after = now();
    ensure!(
        state.state == SessionState::WaitingWake
            && state.wake_source.as_deref() == Some("model-availability")
    );
    let due = model_wait::load(db, S)
        .await?
        .and_then(|w| w.resume_at_ms)
        .context("no retry")?;
    ensure!((before + 60_250..=after + 60_250).contains(&due));
    ensure!(attempts(db).await? == [1, 1]);
    release(db, &runs, &mut guard).await?;
    let startup = json!({"busy":busy,"reserved":held,"released":released,
                         "dispatch":[first,duplicate],"dead_seed":dead});
    Ok(First {
        startup,
        seed_pid,
        objective,
        revision,
        seed_run,
        edit_run: ctl.run_instance_id.clone(),
        before,
        after,
        due,
    })
}

type Binding = (String, String, i64, String);
async fn bindings(db: &SqlitePool, f: &First) -> Result<Vec<Binding>> {
    let rows: Vec<Binding> = sqlx::query_as(
        "SELECT root_turn_id,objective_id,objective_revision,run_instance_id FROM chat_run_controls
         WHERE session_id=? AND status='completed' AND settled_at IS NOT NULL
         AND cancel_requested_at IS NULL ORDER BY rowid",
    )
    .bind(S)
    .fetch_all(db)
    .await?;
    ensure!(rows
        .iter()
        .all(|(r, o, v, _)| r == R && o == &f.objective && *v == f.revision));
    ensure!(rows.len() >= 2 && rows[0].3 == f.seed_run && rows[1].3 == f.edit_run);
    ensure!(
        rows.len() as i64
            == sqlx::query_scalar::<_, i64>("SELECT count(*) FROM chat_run_controls")
                .fetch_one(db)
                .await?
    );
    Ok(rows)
}

async fn wait_state(db: &SqlitePool, f: &First, due: i64) -> Result<()> {
    ensure!(bindings(db, f).await?.len() == 2 && counts(db).await? == [1, 1, 0]);
    ensure!(attempts(db).await? == [1, 1]);
    let ok: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sessions s JOIN thin_session_state h ON h.session_id=s.id
         JOIN model_availability_waits w ON w.session_id=s.id
         JOIN chat_turn_state t ON t.session_id=s.id JOIN objectives o ON o.id=t.objective_id
         JOIN thin_restart_claims c USING(root_turn_id)
         JOIN thin_restart_preparations p USING(claim_key)
         JOIN tool_calls k ON k.id=s.id||':once'
         WHERE s.id=? AND s.delivery_mode='thin' AND h.state='waiting_wake'
          AND h.wake_source='model-availability' AND w.resume_at_ms=? AND w.updated_at<=w.resume_at_ms
          AND t.root_turn_id=? AND t.status='waiting' AND t.completed_at IS NULL
          AND t.terminal_reason IS NULL AND t.visible_final_message_id IS NULL
          AND o.id=? AND o.revision=? AND o.status IN ('active','waiting_system')
          AND c.session_id=s.id AND c.claim_key='turn:'||t.root_turn_id AND p.phase='started'
          AND p.run_instance_id=? AND k.tool_name='edit_file' AND k.status='done'
          AND json_extract(k.metadata,'$.write_owner.run')=p.run_instance_id
          AND json_type(k.metadata,'$.native_file')='object'
          AND (SELECT count(*) FROM tool_calls)=1)"
    ).bind(S).bind(due).bind(R).bind(&f.objective).bind(f.revision)
        .bind(&f.edit_run).fetch_one(db).await?;
    ensure!(ok, "original wait, owner, or native write receipt missing");
    Ok(())
}

async fn model_owner(
    db: &SqlitePool,
    runs: &ChatCancelMap,
    f: &First,
) -> Result<ChatRunningSetupGuard> {
    let ctl = control();
    let (guard, key) =
        admit_scheduled_resume(db, runs, &AtomicBool::new(false), S, R, None, ctl.clone())
            .await?
            .context("lost model wake")?;
    ensure!(key == format!("model:{R}"));
    ensure!(bind_thin_restart(db, &ctl, S, R, &f.objective, f.revision)
        .await?
        .is_none());
    ensure!(counts(db).await? == [1, 1, 1]);
    Ok(guard)
}

// Explicit policy-clock probe. No tools, no real-time wake and no wait edits.
// Only the claim DELETE is tentative; rollback restores the original wait.
pub(crate) async fn boundary(db: &SqlitePool, f: &First) -> Result<Value> {
    wait_state(db, f, f.due).await?;
    let origin = ResumeOrigin::ModelAvailability;
    let early = origin.candidates(db, f.due - 1, live).await?;
    let due = origin.candidates(db, f.due, live).await?;
    let busy = origin.candidates(db, f.due, |_| true).await?;
    ensure!(early.is_empty() && due == [S] && busy.is_empty());
    let runs = ChatCancelMap::default();
    let mut guard = model_owner(db, &runs, f).await?;
    restart::active(db).await?;
    let run = &guard.control.run_instance_id;
    let mut tx = crate::storage::db::begin_write(db).await?;
    let premature = model_wait::claim_wake_response(&mut tx, S, R, run, f.due - 1).await?;
    let stale = model_wait::claim_wake_response(&mut tx, S, R, &f.edit_run, f.due).await?;
    ensure!(!premature && !stale);
    ensure!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM model_availability_waits")
            .fetch_one(&mut *tx)
            .await?
            == 1
    );
    let claimed = model_wait::claim_wake_response(&mut tx, S, R, run, f.due).await?;
    ensure!(
        claimed
            && sqlx::query_scalar::<_, i64>("SELECT count(*) FROM model_availability_waits")
                .fetch_one(&mut *tx)
                .await?
                == 0
    );
    tx.rollback().await?;
    release(db, &runs, &mut guard).await?;
    ensure!(model_wait::load(db, S).await?.and_then(|w| w.resume_at_ms) == Some(f.due));
    let tries = attempts(db).await?;
    ensure!(tries == [1, 1]);
    Ok(json!({"selection":[early.len(),due.len(),busy.len()],
              "claim":[premature,stale,claimed],"attempts":tries}))
}

// This ONLY runs on the closed-file copy, before reopening for actual admission.
// Move the wait as a unit, preserving its exact duration, identity and retry budget.
pub(crate) async fn historical_wait(db: &SqlitePool, f: &First) -> Result<i64> {
    wait_state(db, f, f.due).await?;
    let delta = 60_251_i64;
    let shifted = sqlx::query(
        "UPDATE model_availability_waits
        SET resume_at_ms=resume_at_ms-?1,updated_at=updated_at-?1
        WHERE session_id=?2 AND resume_at_ms=?3 AND attempts=1",
    )
    .bind(delta)
    .bind(S)
    .bind(f.due)
    .execute(db)
    .await?;
    ensure!(shifted.rows_affected() == 1);
    Ok(f.due - delta)
}

pub(crate) async fn wake(db: &SqlitePool, work: &Path, f: &First, due: i64) -> Result<Value> {
    wait_state(db, f, due).await?;
    let checked = now();
    ensure!(checked >= due && due < f.due);
    let origin = ResumeOrigin::ModelAvailability;
    ensure!(origin.candidates(db, checked, live).await? == [S]);
    let runs = ChatCancelMap::default();
    let mut guard = model_owner(db, &runs, f).await?;
    let ctl = guard.control.clone();
    ensure!(origin.candidates(db, checked, live).await?.is_empty());
    history(db).await?;
    Box::pin(directory(
        db,
        work,
        &f.objective,
        turn_directory::Entry::Resume,
    ))
    .await?;
    let proofs = thin_restart::restart_file_proofs(db, S, R, &ctl.run_instance_id, work)
        .await?
        .context("prior success unverifiable")?;
    ensure!(proofs.len() == 1 && proofs.contains_key(&work.join("note.txt").canonicalize()?));
    restart::active(db).await?;
    let stale = MODEL_WAKE
        .scope(
            (S.into(), R.into(), f.edit_run.clone()),
            model_wait::clear_after_response(db, S, Some(&ctl.cancel)),
        )
        .await?;
    ensure!(!stale && attempts(db).await? == [1, 1]);
    let answer = MODEL_WAKE
        .scope((S.into(), R.into(), ctl.run_instance_id.clone()), async {
            ensure!(model_wait::wake_is_current(db, S).await?);
            ensure!(model_wait::clear_after_response(db, S, Some(&ctl.cancel)).await?);
            ensure!(model_wait::load(db, S).await?.is_none());
            ensure!(
                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM model_transient_retries")
                    .fetch_one(db)
                    .await?
                    == 0
            );
            ensure!(thin_state::load(db, S).await?.is_some_and(|h| h.state
                == SessionState::Running
                && h.waiting_for.is_none()
                && h.wake_source.is_none()
                && h.reason.is_none()));
            Box::pin(restart::edit(db, work, &ctl, true)).await?;
            restart::answer(db).await
        })
        .await?;
    let outcome = codefactory_agent_loop::run::RunOutcome {
        final_text: ANSWER.into(),
        final_message_id: Some(answer.clone()),
        completion_evidence: Default::default(),
        input_tokens: 0,
        output_tokens: 0,
        stop_reason: codefactory_agent_loop::run::StopReason::Finished,
    };
    Box::pin(apply_chat_objective_outcome(
        db,
        &f.objective,
        f.revision,
        R,
        &outcome,
        None,
    ))
    .await?;
    release(db, &runs, &mut guard).await?;
    Ok(
        json!({"historical_due_ms":due,"checked_ms":checked,"stale_response_rejected":!stale,
              "write_proofs":proofs.len(),"answer":answer,"run":ctl.run_instance_id}),
    )
}

// Reopen once more. Require the visible response and both journal rows bound to
// the original task. Never turn an absent or stale receipt into success.
pub(crate) async fn receipt(
    db: &SqlitePool,
    work: &Path,
    f: &First,
    probe: Value,
    wake: Value,
) -> Result<Value> {
    let owners = bindings(db, f).await?;
    ensure!(owners.len() == 3 && wake["run"].as_str() == Some(owners[2].3.as_str()));
    ensure!(owners[2].3 != f.edit_run && owners[2].3 != f.seed_run && f.seed_run != f.edit_run);
    let (mode, answer, replies, active_error): (String, String, i64, bool) = sqlx::query_as(
        "SELECT s.delivery_mode,a.id,
             (SELECT count(*) FROM messages m WHERE m.session_id=s.id AND m.role='assistant'
                AND length(trim(m.content))>0 AND COALESCE(m.completion_state,'')=''
                AND NOT EXISTS(SELECT 1 FROM gate_events g WHERE g.message_id=m.id AND g.kind='rejected_candidate')),
             (o.failure_code IS NOT NULL OR o.failure_signature IS NOT NULL OR h.failure_signature IS NOT NULL)
         FROM sessions s JOIN chat_turn_state t ON t.session_id=s.id
         JOIN objectives o ON o.id=t.objective_id JOIN messages a ON a.id=t.visible_final_message_id
         JOIN thin_session_state h ON h.session_id=s.id
         WHERE s.id=? AND s.delivery_mode='thin' AND t.root_turn_id=? AND t.objective_id=?
           AND a.session_id=s.id AND a.role='assistant' AND a.content=?
           AND COALESCE(a.completion_state,'')='' AND NOT EXISTS (
             SELECT 1 FROM gate_events g WHERE g.message_id=a.id AND g.kind='rejected_candidate')
           AND a.seq>(SELECT seq FROM messages WHERE id=t.root_turn_id AND session_id=s.id AND role='user')
           AND t.completed_at IS NOT NULL AND t.status='finalizing' AND t.phase='finalizing'
           AND t.recent_activity_kind='thin_ended' AND t.terminal_reason=h.reason
           AND t.waiting_reason IS NULL AND h.state='ended' AND h.reason='任务已结束'
           AND h.waiting_for IS NULL AND h.wake_source IS NULL AND h.question IS NULL
           AND h.consecutive_failures=0 AND o.session_id=s.id AND o.root_turn_id=t.root_turn_id
           AND o.revision=? AND o.completed_at IS NOT NULL AND o.status='legacy_orphan'",
    )
    .bind(S)
    .bind(R)
    .bind(&f.objective)
    .bind(ANSWER)
    .bind(f.revision + 1)
    .fetch_one(db)
    .await?;
    ensure!(wake["answer"].as_str() == Some(answer.as_str()) && replies == 1 && !active_error);
    let state = thin_state::load(db, S)
        .await?
        .context("missing settled state")?;
    let outcome = thin_state::worker_outcome_status(
        state.reason.as_deref(),
        state.failure_signature.as_deref(),
        state.consecutive_failures,
    );
    ensure!(
        outcome == "done",
        "a failed or cancelled turn is not a successful wake"
    );
    let (roots, users, jobs, waits, claims, total): (i64, i64, i64, i64, i64, i64) =
        sqlx::query_as(
            "SELECT (SELECT count(*) FROM chat_turn_state),
        (SELECT count(*) FROM messages WHERE role='user' AND completion_state IS NULL),
        (SELECT count(*) FROM objectives),(SELECT count(*) FROM model_availability_waits),
        (SELECT count(*) FROM thin_restart_claims),(SELECT count(*) FROM tool_calls)",
        )
        .fetch_one(db)
        .await?;
    ensure!((roots, users, jobs, waits, claims, total) == (1, 1, 1, 0, 1, 2));
    let (written, reused): (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER(WHERE id=?1||':once' AND json_extract(metadata,'$.write_owner.run')=?2
               AND json_type(metadata,'$.native_file')='object'
               AND COALESCE(json_extract(metadata,'$.receipt_replayed'),0)=0),
             count(*) FILTER(WHERE id=?1||':repeat' AND json_extract(metadata,'$.write_owner.run')=?3
               AND json_extract(metadata,'$.receipt_replayed')=1)
         FROM tool_calls WHERE tool_name='edit_file' AND status='done'"
    ).bind(S).bind(&f.edit_run).bind(&owners[2].3).fetch_one(db).await?;
    let bytes = std::fs::read_to_string(work.join("note.txt"))?;
    ensure!((written, reused) == (1, 1) && bytes == "base+ok");
    let mut reselected = 0;
    for origin in [
        ResumeOrigin::Startup,
        ResumeOrigin::Heartbeat,
        ResumeOrigin::ModelAvailability,
    ] {
        reselected += origin
            .candidates(db, now().max(f.due) + 86_400_000, live)
            .await?
            .len();
    }
    ensure!(reselected == 0 && !live(S));
    Ok(json!({
        "schema":"codefactory.m1_restart.v1","delivery_mode":mode,"synthetic_response":true,
        "terminal":{"visible_replies":replies,"active_error":active_error,"outcome":outcome},
        "seed_pid":f.seed_pid,"verifier_pid":std::process::id(),"startup":f.startup,
        "fault":"loopback_incomplete_http_response","before_ms":f.before,"after_ms":f.after,"due_ms":f.due,
        "selection":probe["selection"],"claim":probe["claim"],"attempts":probe["attempts"],
        "historical_copy":true,"wall_clock_wait_observed":false,"historical_due_ms":wake["historical_due_ms"],
        "checked_ms":wake["checked_ms"],"stale_response_rejected":wake["stale_response_rejected"],
        "write_proofs":wake["write_proofs"],"edits":[written,reused],"bytes":bytes,
        "owners":owners.len(),"bindings":owners,"roots":roots,"user_requests":users,
        "objectives":jobs,"waits_left":waits,"restart_claims":claims,"reselected":reselected
    }))
}
