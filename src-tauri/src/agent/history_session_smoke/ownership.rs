// SPDX-License-Identifier: Apache-2.0
//! Fixed subcase of --history-session-smoke. No new CLI, endpoint, model or tool runner.
//! The two persistence futures overlap deliberately. Killing the old executor
//! would make a late callback impossible and turn the write fence test vacuous.

use crate::agent::{
    objective::current_process_instance,
    persistence::{dispatch_owner, with_write_owner, SqlitePersistence},
    thin_restart::{reconcile_interrupted_tool_calls_on_startup as sweep, INTERRUPTED_TOOL_NOTE},
};
use crate::openrouter::types::ToolCall;
use crate::storage::db::{begin_write, close_and_release_files, connect};
use crate::ChatRunControl;
use anyhow::{anyhow, ensure, Context, Result};
use codefactory_agent_loop::journal::{PersistResult, Persistence};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::{path::Path, time::Duration};
use tokio::sync::oneshot;
use uuid::Uuid;

const SESSION: &str = "m1-owner";
const ROOT: &str = "m1-user";
const STALE: &str = "tool receipt owner changed";
const FAULT: &str = "m1_notice_failure";

struct Registration(ChatRunControl);

impl Registration {
    fn new() -> Self {
        let current = ChatRunControl::pending();
        crate::register_session_executor(SESSION, &current);
        Self(current)
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        crate::unregister_session_executor(SESSION, &self.0);
    }
}

fn fixture_call(id: &str, name: &str) -> Result<ToolCall> {
    Ok(serde_json::from_value(json!({
        "id": id, "type": "function", "function": {"name":name,"arguments":"{}"}
    }))?)
}

fn trace(call: &ToolCall) -> String {
    crate::trajectory::trace_record_id(SESSION, &call.id)
}

// Deterministically seed admission, not tool rows, receipts or notice outcomes.
// Both generations have the same user, session and root throughout the handoff.
async fn admit(db: &SqlitePool, control: &ChatRunControl, previous: Option<&str>) -> Result<()> {
    let mut tx = begin_write(db).await?;
    let (msg, at) = if let Some(prior) = previous {
        let retired = sqlx::query(
            "UPDATE chat_run_controls SET status='completed',settled_at=3,updated_at=3
            WHERE run_instance_id=? AND session_id=? AND status='active' AND root_turn_id=?",
        )
        .bind(prior)
        .bind(SESSION)
        .bind(ROOT)
        .execute(&mut *tx)
        .await?;
        ensure!(
            retired.rows_affected() == 1,
            "M1 old run missing at handoff"
        );
        ("m1-after", 4_i64)
    } else {
        sqlx::raw_sql("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode)
              VALUES ('m1-owner','fixture','/synthetic','fixture',1,1,'thin');
            INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('m1-user','m1-owner','user','fixture',1);
            INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at)
              VALUES ('m1-user','m1-owner','tool','running',1,1);")
          .execute(&mut *tx).await?;
        ("m1-before", 2_i64)
    };
    sqlx::query(
        "INSERT INTO messages(id,session_id,role,content,created_at) VALUES (?,?,'assistant','',?)",
    )
    .bind(msg)
    .bind(SESSION)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    sqlx::query("INSERT INTO chat_run_controls(run_instance_id,session_id,root_turn_id,status,created_process_instance,created_at,updated_at)
         VALUES (?,?,?,'active',?,?,?)")
      .bind(&control.run_instance_id).bind(SESSION).bind(ROOT).bind(current_process_instance())
      .bind(at).bind(at).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(())
}

async fn declare(
    p: &SqlitePersistence,
    control: &ChatRunControl,
    message: &str,
    call: &ToolCall,
    running: bool,
) -> Result<String> {
    p.record_tool_call_started(message, call).await?;
    let (run, msg, attempt) =
        dispatch_owner(SESSION, &trace(call)).context("M1 missing scoped tool owner")?;
    ensure!(
        run == control.run_instance_id && msg == message && !attempt.is_empty(),
        "M1 wrong bound owner"
    );
    if running {
        ensure!(
            p.tool_execution_started_at_ms(call, 42).await? == 42,
            "M1 missing dispatch observation"
        );
        // The persistence clock is production. 'running' models an inflight legacy row.
        let r = sqlx::query(
            "UPDATE tool_calls SET status='running' WHERE id=? AND status='pending'
            AND json_extract(metadata,'$.execution_started_at_ms')=42",
        )
        .bind(trace(call))
        .execute(&p.db)
        .await?;
        ensure!(r.rows_affected() == 1, "M1 inflight fixture not reached");
    }
    Ok(attempt)
}

// Compare stored state across a refused callback, including any provider replay,
// notice and marker. Keep contents in the isolated process, never in the receipt.
async fn snapshot(db: &SqlitePool) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar("SELECT json_array('tool',id,message_id,tool_name,arguments,status,result,error,metadata,duration_ms,created_at) FROM tool_calls
            UNION ALL SELECT json_array('message',id,role,content,completion_state,session_id,seq) FROM messages
            UNION ALL SELECT json_array('event',id,kind,content,message_id) FROM gate_events
            UNION ALL SELECT json_array('owner',run_instance_id,status,root_turn_id,settled_at) FROM chat_run_controls
            ORDER BY 1").fetch_all(db).await?)
}

fn fenced<T>(attempt: PersistResult<T>) -> Result<bool> {
    let correct = attempt.is_err_and(|e| e.message == STALE);
    ensure!(
        correct,
        "M1 stale action accepted or rejected for the wrong reason"
    );
    Ok(correct)
}

async fn deny(p: &SqlitePersistence, call: &ToolCall, run_changed: bool) -> Result<Value> {
    let before = snapshot(&p.db).await?;
    let (run, _, attempt) =
        dispatch_owner(SESSION, &trace(call)).context("M1 lost stale binding")?;
    let (active,stored_run,stored_attempt):(String,String,String)=sqlx::query_as(
        "SELECT c.run_instance_id,json_extract(t.metadata,'$.write_owner.run'),json_extract(t.metadata,'$.write_owner.attempt')
         FROM chat_run_controls c JOIN tool_calls t ON t.id=? WHERE c.status='active' AND c.root_turn_id=? AND c.session_id=?")
        .bind(trace(call)).bind(ROOT).bind(SESSION).fetch_one(&p.db).await?;
    ensure!(
        stored_run == run
            && (active != run) == run_changed
            && (attempt == stored_attempt) == run_changed,
        "M1 did not isolate run and attempt replacement"
    );
    let metadata = fenced(
        p.record_tool_call_metadata(call, &json!({"probe":"late"}))
            .await,
    )?;
    let dispatch = fenced(p.tool_execution_started_at_ms(call, 88).await)?;
    let mut evidence = json!({"dispatch_rejected":dispatch,"metadata_rejected":metadata});
    if run_changed {
        let extra = fixture_call("forbidden", "read_file")?;
        evidence["declaration_rejected"] = json!(fenced(
            p.record_tool_call_started("m1-before", &extra).await
        )?);
    }
    // Do this last. A failed terminal write drops its fresh binding.
    let outcome = fenced(
        p.record_tool_call_outcome(call, "done", Some("late"), None, 1)
            .await,
    )?;
    let unchanged = before == snapshot(&p.db).await?;
    ensure!(unchanged, "M1 stale callback changed persisted state");
    evidence["result_rejected"] = json!(outcome);
    evidence["unchanged"] = json!(unchanged);
    Ok(evidence)
}

async fn live_rows(db: &SqlitePool) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT json_array(id,status,result,error,duration_ms,metadata)
       FROM tool_calls WHERE message_id='m1-after' ORDER BY id",
    )
    .fetch_all(db)
    .await?)
}

async fn reconcile(db: &SqlitePool, current: &ChatRunControl) -> Result<Value> {
    let live = live_rows(db).await?;
    let live_count:i64=sqlx::query_scalar("SELECT COUNT(*) FROM tool_calls WHERE message_id='m1-after'
       AND json_extract(metadata,'$.write_owner.run')=? AND result IS NULL AND error IS NULL
       AND ((id='m1-owner:live1' AND status='pending') OR (id='m1-owner:live2' AND status='running'))")
       .bind(&current.run_instance_id).fetch_one(db).await?;
    ensure!(
        live_count == 2 && live.len() == 2,
        "M1 missing simultaneous live tools"
    );
    let before = snapshot(db).await?;
    sqlx::query("CREATE TRIGGER m1_reject_notice BEFORE INSERT ON messages WHEN NEW.completion_state='turn_notice'
          BEGIN SELECT RAISE(ABORT,'m1_notice_failure'); END").execute(db).await?;
    let failed = sweep(db).await;
    sqlx::query("DROP TRIGGER m1_reject_notice")
        .execute(db)
        .await?;
    let rolled_back = failed.is_err_and(|error| error.to_string().contains(FAULT))
        && before == snapshot(db).await?;
    ensure!(
        rolled_back,
        "M1 notice failure did not roll back the whole sweep"
    );
    let settled = sweep(db).await?;
    let once = snapshot(db).await?;
    let repeat = sweep(db).await?;
    ensure!(
        settled == 2 && repeat == 0 && once == snapshot(db).await? && live == live_rows(db).await?,
        "M1 live row changed, stale tools missed or duplicate notice"
    );
    Ok(
        json!({"rollback_intact":rolled_back,"settled":settled,"live_unchanged":live_count,"repeat":repeat}),
    )
}

async fn exercise(db: &SqlitePool) -> Result<(Value, Vec<String>)> {
    let p = SqlitePersistence {
        db: db.clone(),
        session_id: SESSION.into(),
        anonymous: false,
    };
    let (ready, await_ready) = oneshot::channel::<String>();
    let (release, await_release) = oneshot::channel::<()>();
    let (done, await_done) = oneshot::channel::<()>();
    let first = async {
        let old = Registration::new();
        admit(db, &old.0, None).await?;
        with_write_owner(Some(&old.0.cancel), async {
            let a = fixture_call("old1", "read_file")?;
            let b = fixture_call("old2", "read_file")?;
            declare(&p, &old.0, "m1-before", &a, false).await?;
            let previous = declare(&p, &old.0, "m1-before", &b, true).await?;
            // Same run, replaced attempt. Install only the competition precondition.
            let r = sqlx::query(
                "UPDATE tool_calls SET metadata=json_set(metadata,'$.write_owner.attempt',?)
                WHERE id=? AND json_extract(metadata,'$.write_owner.attempt')=?",
            )
            .bind(Uuid::new_v4().to_string())
            .bind(trace(&b))
            .bind(previous)
            .execute(db)
            .await?;
            ensure!(r.rows_affected() == 1, "M1 replacement not installed");
            let swapped = deny(&p, &b, false).await?;
            ready
                .send(old.0.run_instance_id.clone())
                .map_err(|_| anyhow!("M1 handoff lost"))?;
            await_release.await?;
            let stale = deny(&p, &a, true).await?;
            done.send(())
                .map_err(|_| anyhow!("M1 late callback not observed"))?;
            Ok::<_, anyhow::Error>((stale, swapped))
        })
        .await
    };
    let second = async {
        let prior = await_ready.await?;
        let new = Registration::new();
        admit(db, &new.0, Some(&prior)).await?;
        with_write_owner(Some(&new.0.cancel), async {
            let a = fixture_call("live1", "list_dir")?;
            let b = fixture_call("live2", "grep")?;
            let first = declare(&p, &new.0, "m1-after", &a, false).await?;
            let second = declare(&p, &new.0, "m1-after", &b, true).await?;
            ensure!(first != second, "M1 live attempts share an identity");
            let observation = reconcile(db, &new.0).await?;
            release
                .send(())
                .map_err(|_| anyhow!("M1 missing old callback"))?;
            await_done.await?;
            ensure!(
                crate::session_executor_run(SESSION).as_deref()
                    == Some(new.0.run_instance_id.as_str()),
                "M1 lost the new executor"
            );
            // Positive control: the same writer gate must still permit both live results.
            ensure!(
                p.tool_execution_started_at_ms(&a, 77).await? == 77,
                "M1 new dispatch blocked"
            );
            p.record_tool_call_metadata(&a, &json!({"current_call":"live1"})).await?;
            for call in [&a, &b] {
                p.record_tool_call_outcome(call, "done", Some("fresh"), None, 1)
                    .await?;
            }
            let (bound, marked): (i64, i64) = sqlx::query_as(
                "SELECT count(*), count(*) FILTER (WHERE id=?2 AND json_extract(metadata,'$.current_call')='live1')
                 FROM tool_calls WHERE message_id='m1-after' AND status='done'
                   AND json_extract(metadata,'$.write_owner.run')=?1
                   AND ((id=?2 AND json_extract(metadata,'$.write_owner.attempt')=?3
                     AND json_extract(metadata,'$.execution_started_at_ms')=77)
                   OR (id=?4 AND json_extract(metadata,'$.write_owner.attempt')=?5
                     AND json_extract(metadata,'$.execution_started_at_ms')=42
                     AND json_type(metadata,'$.current_call') IS NULL))",
            ).bind(&new.0.run_instance_id).bind(trace(&a)).bind(first).bind(trace(&b))
                .bind(second).fetch_one(db).await?;
            ensure!((bound, marked) == (2, 1), "M1 live binding or metadata lost");
            let stopped = sqlx::query(
                "UPDATE chat_run_controls SET status='completed',settled_at=5,updated_at=5
                WHERE run_instance_id=? AND session_id=? AND root_turn_id=? AND status='active'",
            )
            .bind(&new.0.run_instance_id)
            .bind(SESSION)
            .bind(ROOT)
            .execute(db)
            .await?;
            ensure!(
                stopped.rows_affected() == 1,
                "M1 new executor no longer owned the root"
            );
            Ok::<_, anyhow::Error>((observation, bound, marked))
        })
        .await
    };
    // No tasks or processes outlive this join on failure, timeout or cancellation.
    let ((stale, swapped), (startup, bound, marked)) =
        tokio::try_join!(Box::pin(first), Box::pin(second))?;
    ensure!(
        crate::session_executor_alive(SESSION) == Some(false),
        "M1 registry leak"
    );
    let report = json!({
        "stale_run":stale,"stale_attempt":swapped,"startup":startup,
        "current_write":{"verified_attempts":bound,"metadata":marked}
    });
    Ok((report, snapshot(db).await?))
}

async fn verify_rows(db: &SqlitePool) -> Result<Value> {
    let notice = crate::commands::chat::interrupted_step_text("read_file");
    let (users,roots,owners,tools,unknown,done,results,notices,markers,active):
        (i64,i64,i64,i64,i64,i64,i64,i64,i64,i64)=sqlx::query_as(
        "SELECT
          (SELECT count(*) FROM messages WHERE role='user'),
          (SELECT count(*) FROM chat_turn_state WHERE session_id='m1-owner' AND root_turn_id='m1-user'),
          (SELECT count(*) FROM chat_run_controls WHERE session_id='m1-owner' AND root_turn_id='m1-user' AND status='completed'),
          (SELECT count(*) FROM tool_calls),
          (SELECT count(*) FROM tool_calls WHERE message_id='m1-before' AND status='error' AND error=? AND result IS NULL),
          (SELECT count(*) FROM tool_calls WHERE message_id='m1-after' AND status='done' AND result='fresh' AND error IS NULL),
          (SELECT count(*) FROM messages WHERE role='tool'),
          (SELECT count(*) FROM messages WHERE completion_state='turn_notice'),
          (SELECT count(*) FROM gate_events WHERE kind='notice_marker'),
          (SELECT count(*) FROM chat_run_controls WHERE status IN ('active','cancel_requested'))")
        .bind(INTERRUPTED_TOOL_NOTE).fetch_one(db).await?;
    ensure!(
        (users, roots, owners, tools, unknown, done, results, notices, markers, active)
            == (1, 1, 2, 4, 2, 2, 2, 1, 1, 0),
        "M1 final user/root/tool/notice counts differ"
    );
    let valid:bool=sqlx::query_scalar(
        "SELECT
          (SELECT count(*) FROM chat_turn_state)=1
          AND (SELECT count(*) FROM messages WHERE id='m1-user' AND role='user' AND session_id='m1-owner')=1
          AND (SELECT count(*) FROM messages WHERE role='system' AND content=? AND completion_state='turn_notice' AND session_id='m1-owner')=1
          AND (SELECT count(*) FROM gate_events WHERE session_id='m1-owner' AND kind='notice_marker' AND content='startup-interrupted-tools')=1
          AND (SELECT count(*) FROM tool_calls t JOIN chat_run_controls c ON c.run_instance_id=json_extract(t.metadata,'$.write_owner.run')
             WHERE c.root_turn_id='m1-user' AND c.session_id='m1-owner' AND c.status='completed'
              AND json_type(t.metadata,'$.probe') IS NULL
              AND ((t.message_id='m1-before' AND c.settled_at=3) OR (t.message_id='m1-after' AND c.settled_at=5)))=4
          AND (SELECT count(*) FROM messages m JOIN tool_calls t ON m.id=t.id||':result'
               WHERE m.role='tool' AND m.session_id='m1-owner' AND t.message_id='m1-after'
                 AND t.id='m1-owner:'||json_extract(m.content,'$.tool_call_id')
                 AND json_extract(m.content,'$.content')='fresh' AND json_extract(m.content,'$.status')='done')=2")
       .bind(notice).fetch_one(db).await?;
    ensure!(valid, "M1 wrong user, owner, notice, marker or replay");
    Ok(
        json!({"users":users,"roots":roots,"owners":owners,"tools":tools,"unknown":unknown,"done":done,
             "results":results,"notices":notices,"markers":markers,"active":active}),
    )
}

async fn reopen(db: &SqlitePool, (mut report, before): (Value, Vec<String>)) -> Result<Value> {
    let intact = before == snapshot(db).await?;
    ensure!(intact, "M1 changed a tool or its owner on reopen");
    report["current_write"]["reopened_intact"] = json!(intact);
    let marked = sweep(db).await?;
    ensure!(
        marked == 0 && before == snapshot(db).await?,
        "M1 reopen changed an outcome"
    );
    report["startup"]["reopened"] = json!(marked);
    report["final_rows"] = verify_rows(db).await?;
    report["schema"] = json!("codefactory.m1.ownership.v1");
    report["cases"] = json!(2);
    Ok(report)
}

pub(super) async fn run(root: &Path) -> Result<Value> {
    // Only the existing parent, never a caller-supplied worker state directory.
    let path = root.join("m1-ownership.db");
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    let url = format!("sqlite:{}", path.display());
    let db = connect(&url).await?;
    let result = tokio::time::timeout(Duration::from_secs(30), Box::pin(exercise(&db))).await;
    close_and_release_files(db).await;
    let report = result.context("M1 handoff timeout")??;
    let reopened = connect(&url).await?;
    let final_result =
        tokio::time::timeout(Duration::from_secs(15), Box::pin(reopen(&reopened, report))).await;
    close_and_release_files(reopened).await;
    final_result.context("M1 reopen timeout")?
}
