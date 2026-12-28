// SPDX-License-Identifier: Apache-2.0
//! Structured, append-only execution-route updates for long chat turns.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
#[cfg(not(test))]
use tauri::Emitter;
use uuid::Uuid;

use super::{ExecCtx, ToolOutput};
use crate::errors::Result;
use crate::openrouter::types::{FunctionDefinition, ToolDefinition};

const MAX_PLAN_STEPS: usize = 8;

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
struct UpdatePlanArgs {
    steps: Vec<PlanStep>,
    #[serde(default)]
    explanation: Option<String>,
    #[serde(default)]
    waiting_reason: Option<String>,
    #[serde(default)]
    next_action_owner: codefactory_agent_loop::types::NextActionOwner,
    #[serde(default)]
    change_reason: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
struct PlanStep {
    id: String,
    title: String,
    kind: String,
    status: String,
    #[serde(default)]
    external_job_id: Option<String>,
}

pub fn definition() -> ToolDefinition {
    ToolDefinition {
        r#type: "function".into(),
        function: FunctionDefinition {
            name: "update_plan".into(),
            description: "Publish or update the bounded execution route for an approved non-trivial chat task. Call before the first operational tool, whenever a step starts/completes, when work is waiting, and whenever the step set/order changes. This is UI state, not a user message. Do not provide percentages or ETA.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "steps": {
                        "type": "array",
                        "minItems": 2,
                        "maxItems": MAX_PLAN_STEPS,
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": { "type": "string", "description": "Stable short id within this root turn" },
                                "title": { "type": "string", "description": "Concise user-facing step title" },
                                "kind": {
                                    "type": "string",
                                    "enum": ["analysis", "implementation", "verification", "delivery", "external_job", "other"]
                                },
                                "status": {
                                    "type": "string",
                                    "enum": ["pending", "in_progress", "completed"]
                                },
                                "external_job_id": {
                                    "type": ["string", "null"],
                                    "description": "Existing task/job id only when kind=external_job"
                                }
                            },
                            "required": ["id", "title", "kind", "status"],
                            "additionalProperties": false
                        }
                    },
                    "explanation": { "type": ["string", "null"] },
                    "waiting_reason": { "type": ["string", "null"], "description": "Concrete current wait; null when not waiting" },
                    "next_action_owner": {
                        "type": "string",
                        "enum": ["system", "external", "user"],
                        "default": "system",
                        "description": "Who owns the next action while waiting. Use user only for an explicit human action; never infer it from waiting_reason text."
                    },
                    "change_reason": { "type": ["string", "null"], "description": "Required when an existing plan changes step ids, titles, kinds, or order" }
                },
                "required": ["steps"],
                "additionalProperties": false
            }),
        },
    }
}

fn non_empty(value: &Option<String>) -> bool {
    value.as_deref().is_some_and(|text| !text.trim().is_empty())
}

fn validate(args: &UpdatePlanArgs) -> std::result::Result<(), String> {
    if !(2..=MAX_PLAN_STEPS).contains(&args.steps.len()) {
        return Err(format!("update_plan requires 2-{MAX_PLAN_STEPS} steps"));
    }
    let mut ids = HashSet::new();
    let mut active = 0;
    for step in &args.steps {
        if step.id.trim().is_empty() || step.title.trim().is_empty() {
            return Err("every plan step needs a non-empty id and title".into());
        }
        if !ids.insert(step.id.as_str()) {
            return Err(format!("duplicate plan step id '{}'", step.id));
        }
        if !matches!(
            step.kind.as_str(),
            "analysis" | "implementation" | "verification" | "delivery" | "external_job" | "other"
        ) {
            return Err(format!("unsupported plan step kind '{}'", step.kind));
        }
        if !matches!(
            step.status.as_str(),
            "pending" | "in_progress" | "completed"
        ) {
            return Err(format!("unsupported plan step status '{}'", step.status));
        }
        if step.status == "in_progress" {
            active += 1;
        }
        if step.kind != "external_job" && step.external_job_id.is_some() {
            return Err("external_job_id is valid only for external_job steps".into());
        }
    }
    if active > 1 {
        return Err("at most one plan step may be in_progress".into());
    }
    Ok(())
}

fn structure_changed(previous: &[PlanStep], next: &[PlanStep]) -> bool {
    previous
        .iter()
        .map(|step| (&step.id, &step.title, &step.kind, &step.external_job_id))
        .ne(next
            .iter()
            .map(|step| (&step.id, &step.title, &step.kind, &step.external_job_id)))
}

fn sanitize(args: &mut UpdatePlanArgs) {
    for step in &mut args.steps {
        step.id = crate::trajectory::redact_text(step.id.trim(), 80);
        step.title = crate::trajectory::redact_text(step.title.trim(), 160);
        step.external_job_id = step
            .external_job_id
            .take()
            .map(|value| crate::trajectory::redact_text(value.trim(), 160));
    }
    args.explanation = args
        .explanation
        .take()
        .map(|value| crate::trajectory::redact_text(value.trim(), 500));
    args.waiting_reason = args
        .waiting_reason
        .take()
        .map(|value| crate::trajectory::redact_text(value.trim(), 500));
    args.change_reason = args
        .change_reason
        .take()
        .map(|value| crate::trajectory::redact_text(value.trim(), 500));
}

pub async fn execute(args: Value, ctx: &ExecCtx) -> Result<ToolOutput> {
    let mut args: UpdatePlanArgs = serde_json::from_value(args)?;
    if let Err(message) = validate(&args) {
        return Ok(ToolOutput::err(message));
    }
    let Some(db) = ctx.db.clone() else {
        return Ok(ToolOutput::err("update_plan requires persisted chat state"));
    };
    let Some(session_id) = ctx.session_id.as_deref() else {
        return Ok(ToolOutput::err("update_plan requires a current session"));
    };
    let Some(root_turn_id) = ctx.root_turn_id.as_deref() else {
        return Ok(ToolOutput::err(
            "update_plan requires a real user root turn",
        ));
    };
    #[cfg(not(test))]
    let Some(app) = ctx.app.clone() else {
        return Ok(ToolOutput::err(
            "update_plan is unavailable in this runtime",
        ));
    };

    sanitize(&mut args);
    if let Err(message) = validate(&args) {
        return Ok(ToolOutput::err(message));
    }

    let mut tx = crate::storage::db::begin_write(&db).await?;
    // Compare only the latest committed snapshot under the same writer lock as INSERT.
    #[derive(sqlx::FromRow)]
    struct Snapshot {
        revision: i64,
        plan_json: String,
        explanation: Option<String>,
        waiting_reason: Option<String>,
        next_action_owner: String,
        change_reason: Option<String>,
    }
    let previous = sqlx::query_as::<_, Snapshot>(
        "SELECT revision, plan_json, explanation, waiting_reason, next_action_owner, change_reason FROM chat_plan_events
         WHERE session_id = ? AND root_turn_id = ?
         ORDER BY revision DESC LIMIT 1",
    )
    .bind(session_id)
    .bind(root_turn_id)
    .fetch_optional(&mut *tx)
    .await?;
    let mut explanation_only = false;
    let mut progress = false;
    if let Some(last) = &previous {
        let previous_steps: Vec<PlanStep> =
            serde_json::from_str(&last.plan_json).unwrap_or_default();
        let changed = structure_changed(&previous_steps, &args.steps);
        if changed && !non_empty(&args.change_reason) {
            return Ok(ToolOutput::err(
                "change_reason is required when plan steps or order change",
            ));
        }
        // Keep edits to both explanatory fields in history. Neither changes
        // the actual steps, waiting boundary or owner.
        explanation_only = previous_steps == args.steps
            && last.waiting_reason == args.waiting_reason
            && last.next_action_owner == args.next_action_owner.as_str();
        // Only changes to step status within the same active plan qualify.
        // A new plan, a handoff or a wait is a different boundary.
        progress = !changed
            && previous_steps != args.steps
            && last.waiting_reason.is_none()
            && args.waiting_reason.is_none()
            && last.next_action_owner == "system"
            && args.next_action_owner.as_str() == "system";
        if explanation_only
            && last.explanation == args.explanation
            && last.change_reason == args.change_reason
        {
            tx.commit().await?;
            return Ok(ToolOutput::ok(format!(
                "Plan revision {} unchanged; do not repeat update_plan until the plan changes. Continue with the current step or wait as required.",
                last.revision
            )).with_metadata(json!({"plan_change": "unchanged"})));
        }
    }

    let next = if non_empty(&args.waiting_reason) || args.next_action_owner.as_str() != "system" {
        "Wait for the indicated action before resuming."
    } else if args.steps.iter().all(|step| step.status == "completed") {
        "Report the verified result."
    } else {
        "Continue the current step or start the next pending step."
    };
    let revision = previous.map_or(1, |last| last.revision + 1);
    let created_at = chrono::Utc::now().timestamp_millis();
    sqlx::query(
        "INSERT INTO chat_plan_events
         (id, session_id, root_turn_id, revision, plan_json, explanation,
          waiting_reason, next_action_owner, change_reason, created_at)
         VALUES (?,?,?,?,?,?,?,?,?,?)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(session_id)
    .bind(root_turn_id)
    .bind(revision)
    .bind(serde_json::to_string(&args.steps)?)
    .bind(&args.explanation)
    .bind(&args.waiting_reason)
    .bind(args.next_action_owner.as_str())
    .bind(&args.change_reason)
    .bind(created_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let steps: Vec<codefactory_agent_loop::types::PlanStepEvent> = args
        .steps
        .iter()
        .map(|step| codefactory_agent_loop::types::PlanStepEvent {
            id: step.id.clone(),
            title: step.title.clone(),
            kind: step.kind.clone(),
            status: step.status.clone(),
            external_job_id: step.external_job_id.clone(),
        })
        .collect();
    #[cfg(not(test))]
    {
        let event_name = format!("stream:{session_id}");
        app.emit(
            &event_name,
            codefactory_agent_loop::types::StreamEvent::PlanUpdated {
                root_turn_id: root_turn_id.to_string(),
                revision,
                steps,
                explanation: args.explanation,
                waiting_reason: args.waiting_reason,
                next_action_owner: args.next_action_owner,
                change_reason: args.change_reason,
                created_at,
            },
        )
        .ok();
    }
    #[cfg(test)]
    let _ = steps;

    if explanation_only {
        return Ok(ToolOutput::ok(format!(
            "Plan revision {revision}: explanation recorded; no work progress. {next} Please do not repeat update_plan just to rephrase the explanation."
        )).with_metadata(json!({"plan_change":"explanation_only"})));
    }
    let saved = ToolOutput::ok(format!("Plan revision {revision} saved."));
    Ok(if progress {
        saved.with_metadata(json!({"plan_change": "progress"}))
    } else {
        saved
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> Value {
        json!({"steps": [step("a", "completed"), step("b", "in_progress")]})
    }

    async fn context(dir: &tempfile::TempDir, root: &str) -> ExecCtx {
        let url = format!(
            "sqlite://{}?mode=rwc",
            dir.path().join("plans.db").display()
        );
        let db = crate::storage::db::connect(&url).await.unwrap();
        sqlx::query("INSERT OR IGNORE INTO sessions(id,title,cwd,model_id,created_at,updated_at) VALUES ('s','synthetic','/synthetic','model',1,1)")
            .execute(&db).await.unwrap();
        let mut ctx = ExecCtx::new("/synthetic".into(), Some(db));
        ctx.session_id = Some("s".into());
        ctx.root_turn_id = Some(root.into());
        ctx
    }

    async fn revisions(ctx: &ExecCtx) -> Vec<i64> {
        sqlx::query_scalar("SELECT revision FROM chat_plan_events WHERE session_id=? AND root_turn_id=? ORDER BY revision")
            .bind(ctx.session_id.as_deref()).bind(ctx.root_turn_id.as_deref())
            .fetch_all(ctx.db.as_ref().unwrap()).await.unwrap()
    }

    #[tokio::test]
    async fn plan_progress_receipt_requires_same_steps_and_active_system_work() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(&dir, "progress").await;
        let mut p = json!({"steps": [
            step("a", "completed"), step("b", "in_progress"), step("c", "pending")
        ]});
        let first = execute(p.clone(), &ctx).await.unwrap();
        assert!(!first.is_error && first.metadata.is_none());
        p["steps"][1]["status"] = json!("completed");
        p["steps"][2]["status"] = json!("in_progress");
        p["explanation"] = json!("Inspect the failed test log");
        let advanced = execute(p.clone(), &ctx).await.unwrap();
        assert!(!advanced.is_error);
        assert_eq!(advanced.metadata, Some(json!({"plan_change": "progress"})));
        assert_eq!(revisions(&ctx).await, [1, 2]);

        p["steps"][2]["title"] = json!("different work");
        p["change_reason"] = json!("replace the last step");
        let changed = execute(p.clone(), &ctx).await.unwrap();
        assert!(!changed.is_error && changed.metadata.is_none());
        p["waiting_reason"] = json!("waiting for input");
        p["next_action_owner"] = json!("user");
        p["steps"][2]["status"] = json!("pending");
        let waiting = execute(p.clone(), &ctx).await.unwrap();
        assert!(!waiting.is_error && waiting.metadata.is_none());
        p["steps"][2]["status"] = json!("in_progress");
        let still_waiting = execute(p, &ctx).await.unwrap();
        assert!(!still_waiting.is_error && still_waiting.metadata.is_none());
        assert_eq!(revisions(&ctx).await, [1, 2, 3, 4, 5]);
        ctx.db.as_ref().unwrap().close().await;
    }

    #[tokio::test]
    async fn explanation_edits_preserve_history_without_reporting_progress() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(&dir, "notes").await;
        let mut p = plan();
        let mut replies = Vec::new();
        for note in ["start", "checking", "reviewing", "new finding"] {
            p["explanation"] = json!(note);
            let out = execute(p.clone(), &ctx).await.unwrap();
            assert!(!out.is_error);
            assert!(!out.content.contains(note) || note == "start");
            use codefactory_agent_core::{CompletionGate, ProgressTracker};
            use codefactory_agent_loop::{
                policy,
                tool::{ToolExecutionStatus, ToolInvocationResult},
            };
            let (command, _) = policy::completion_command_and_kind("update_plan", &p);
            // Desktop classifies native tools outside the read-only list as mutations.
            let kind = codefactory_agent_core::ToolKind::Mutation;
            let result = ToolInvocationResult {
                content: out.content.clone(),
                is_error: false,
                status: ToolExecutionStatus::Done,
                command,
                kind,
                return_code: None,
                stdout: String::new(),
                stderr: String::new(),
                error: None,
                metadata: out.metadata.clone(),
                next_working_directory: None,
                duration_ms: 1,
            };
            let mut gate = CompletionGate::default();
            let before = gate.evidence();
            if !replies.is_empty() {
                let mut shell_gate = CompletionGate::default();
                let mut shell_tracker = ProgressTracker::new(1);
                let mut shell_seq = 0;
                policy::record_completion_outcome(
                    &mut shell_gate,
                    &mut shell_tracker,
                    &mut shell_seq,
                    dir.path(),
                    "ordinary",
                    &result,
                );
                assert!(
                    shell_tracker.mutation_seen(),
                    "same-name command bypassed gate"
                );
            }
            let mut tracker = ProgressTracker::new(1);
            let mut seq = 0;
            let record = policy::record_tool_completion(
                "update_plan",
                &mut gate,
                &mut tracker,
                &mut seq,
                dir.path(),
                "plan",
                &result,
            );
            assert!(record.succeeded);
            assert_eq!(tracker.mutation_seen(), replies.is_empty());
            if !replies.is_empty() {
                assert!(tracker.read_only_exhausted());
                for (name, marker, failed, external) in [
                    ("bash", true, false, false),
                    ("update_plan", false, false, false),
                    ("update_plan", true, true, false),
                    ("update_plan", true, false, true),
                ] {
                    let mut fake = result.clone();
                    if external {
                        fake.command = "mcp:update_plan".into();
                    }
                    if !marker {
                        fake.metadata = None;
                    }
                    if failed {
                        fake.is_error = true;
                        fake.status = ToolExecutionStatus::Error;
                    }
                    let mut control = CompletionGate::default();
                    let mut probe = ProgressTracker::new(1);
                    let observed = policy::record_tool_completion(
                        name,
                        &mut control,
                        &mut probe,
                        &mut seq,
                        dir.path(),
                        "counterexample",
                        &fake,
                    );
                    assert_eq!(observed.succeeded, !failed);
                    if !failed {
                        assert!(probe.mutation_seen());
                    } else {
                        assert_eq!(control.evidence().last_failure_sequence, Some(seq));
                    }
                }
            }
            if !replies.is_empty() {
                let mut expected = before;
                expected.outcome_count += 1;
                assert_eq!(gate.evidence(), expected);
            }
            replies.push(out.content);
        }
        let notes: Vec<String> =
            sqlx::query_scalar("SELECT explanation FROM chat_plan_events ORDER BY revision")
                .fetch_all(ctx.db.as_ref().unwrap())
                .await
                .unwrap();
        assert_eq!(notes, ["start", "checking", "reviewing", "new finding"]);
        assert_eq!(revisions(&ctx).await, [1, 2, 3, 4]);
        assert_eq!(replies[0], "Plan revision 1 saved.");
        assert!(
            replies[1..].iter().all(|r| r.contains("no work progress")
                && r.contains("do not repeat")
                && r.contains("current step")),
            "{replies:?}"
        );
    }

    #[tokio::test]
    async fn repeated_plan_annotations_trigger_the_stuck_hint_until_a_real_write() {
        use codefactory_agent_core::{
            completion_evidence_made_progress, CompletionGate, ProgressTracker, ToolKind,
        };
        use codefactory_agent_loop::{
            policy,
            tool::{ToolExecutionStatus, ToolInvocationResult},
        };
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = context(&dir, "stuck").await;
        ctx.cwd = dir.path().to_owned();
        let mut gate = CompletionGate::default();
        let mut tracker = ProgressTracker::new(3);
        let mut seq = 0;
        let mut args = plan();
        for i in 0..5 {
            if i == 2 {
                args["explanation"] = json!("checking");
            }
            if i == 3 {
                args["change_reason"] = json!("reviewing");
            }
            let (tool, input) = if i == 4 {
                (
                    "write_file",
                    json!({"path":"lib.rs","content":"fn main() {}"}),
                )
            } else {
                ("update_plan", args.clone())
            };
            let (command, _) = policy::completion_command_and_kind(tool, &input);
            let out = crate::tools::dispatch(tool, input, &ctx).await.unwrap();
            assert!(!out.is_error, "{}", out.content);
            let result = ToolInvocationResult {
                command,
                kind: ToolKind::Mutation,
                status: ToolExecutionStatus::Done,
                metadata: out.metadata,
                content: out.content,
                is_error: false,
                return_code: out.return_code,
                stdout: String::new(),
                stderr: String::new(),
                error: None,
                next_working_directory: None,
                duration_ms: 1,
            };
            let before = gate.evidence();
            let record = policy::record_tool_completion(
                tool,
                &mut gate,
                &mut tracker,
                &mut seq,
                dir.path(),
                &format!("tool-{i}"),
                &result,
            );
            assert!(record.succeeded);
            assert_eq!(
                completion_evidence_made_progress(&before, &gate.evidence()),
                matches!(i, 0 | 4),
                "tool {i}"
            );
            assert_eq!(tracker.read_only_exhausted(), i == 3);
            assert_eq!(record.progress_prompt.is_some(), i == 3);
        }
        assert_eq!(
            std::fs::read_to_string(dir.path().join("lib.rs")).unwrap(),
            "fn main() {}"
        );
        assert_eq!(revisions(&ctx).await, [1, 2, 3]);
    }

    #[tokio::test]
    async fn concurrent_wait_notes_and_resume_after_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(&dir, "wait").await;
        let mut p = plan();
        p["next_action_owner"] = json!("user");
        p["waiting_reason"] = json!("choose");
        assert!(!execute(p.clone(), &ctx).await.unwrap().is_error);
        p["explanation"] = json!("choose directory");
        let (a, b) = tokio::join!(execute(p.clone(), &ctx), execute(p.clone(), &ctx));
        let replies = [a.unwrap().content, b.unwrap().content];
        assert!(replies
            .iter()
            .any(|r| r.contains("Wait for") && r.contains("no work progress")));
        assert!(replies.iter().any(|r| r.contains("revision 2 unchanged")));
        ctx.db.unwrap().close().await;
        let ctx = context(&dir, "wait").await;
        p["explanation"] = Value::Null;
        let cleared = execute(p, &ctx).await.unwrap();
        assert!(cleared.content.contains("revision 3: explanation recorded"));
        assert_eq!(
            execute(plan(), &ctx).await.unwrap().content,
            "Plan revision 4 saved."
        );
        let mut edited = plan();
        edited["steps"][1]["title"] = json!("verify choice");
        edited["change_reason"] = json!("user edit");
        assert_eq!(
            execute(edited.clone(), &ctx).await.unwrap().content,
            "Plan revision 5 saved."
        );
        edited["steps"][1]["status"] = json!("completed");
        assert_eq!(
            execute(edited, &ctx).await.unwrap().content,
            "Plan revision 6 saved."
        );
        assert_eq!(revisions(&ctx).await, [1, 2, 3, 4, 5, 6]);
    }

    #[tokio::test]
    async fn identical_triple_and_restart_keep_one_revision_per_goal() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(&dir, "one").await;
        let mut replies = Vec::new();
        for _ in 0..3 {
            let out = execute(plan(), &ctx).await.unwrap();
            assert!(!out.is_error);
            replies.push(out.content);
        }
        assert_eq!(revisions(&ctx).await, [1]);
        assert!(replies[1..]
            .iter()
            .all(|s| s.contains("revision 1 unchanged") && s.contains("do not repeat")));
        ctx.db.unwrap().close().await;
        let mut ctx = context(&dir, "one").await;
        let mut same = plan();
        same["next_action_owner"] = json!("system");
        same["steps"][0]["title"] = json!(" a ");
        assert!(!execute(same, &ctx).await.unwrap().is_error);
        assert_eq!(revisions(&ctx).await, [1]);
        ctx.root_turn_id = Some("two".into());
        assert!(!execute(plan(), &ctx).await.unwrap().is_error);
        assert_eq!(revisions(&ctx).await, [1]);
    }

    #[tokio::test]
    async fn real_transitions_and_failed_write_are_not_suppressed() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(&dir, "goal").await;
        let db = ctx.db.as_ref().unwrap();
        let mut p = plan();
        assert!(!execute(p.clone(), &ctx).await.unwrap().is_error);
        let mut invalid = plan();
        invalid["steps"][0]["title"] = json!("new");
        assert!(execute(invalid, &ctx).await.unwrap().is_error);
        sqlx::query("CREATE TRIGGER fail_plan BEFORE INSERT ON chat_plan_events BEGIN SELECT RAISE(ABORT,'synthetic conflict'); END")
            .execute(db).await.unwrap();
        p["waiting_reason"] = json!("approval");
        assert!(execute(p.clone(), &ctx).await.is_err());
        assert_eq!(revisions(&ctx).await, [1]);
        sqlx::query("DROP TRIGGER fail_plan")
            .execute(db)
            .await
            .unwrap();
        for (key, value) in [
            ("waiting_reason", "approval"),
            ("next_action_owner", "user"),
            ("waiting_reason", "choice"),
            ("explanation", "choose target"),
            ("change_reason", "new evidence"),
        ] {
            p[key] = json!(value);
            assert!(!execute(p.clone(), &ctx).await.unwrap().is_error);
        }
        p["steps"][1]["status"] = json!("completed");
        assert!(!execute(p, &ctx).await.unwrap().is_error);
        assert!(!execute(plan(), &ctx).await.unwrap().is_error);
        assert_eq!(revisions(&ctx).await, (1..=8).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn concurrent_duplicates_follow_latest_not_history() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(&dir, "goal").await;
        for reason in ["first", "second", "first"] {
            let mut p = plan();
            p["waiting_reason"] = json!(reason);
            let (a, b) = tokio::join!(execute(p.clone(), &ctx), execute(p, &ctx));
            let results = [a.unwrap(), b.unwrap()];
            assert!(results.iter().all(|r| !r.is_error));
            assert_eq!(
                results
                    .iter()
                    .filter(|r| r.content.contains("saved"))
                    .count(),
                1
            );
        }
        assert_eq!(revisions(&ctx).await, [1, 2, 3]);
    }

    #[tokio::test]
    async fn m231_concurrent_plan_revisions_are_serialized() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::storage::db::connect(&format!(
            "sqlite://{}?mode=rwc",
            dir.path().join("plans.db").display()
        ))
        .await
        .unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at) VALUES ('m231-plan','synthetic','/synthetic','model',1,1)").execute(&db).await.unwrap();
        let mut tasks = Vec::new();
        for i in 0..8 {
            let db = db.clone();
            tasks.push(tokio::spawn(async move {
                let mut ctx = ExecCtx::new(std::path::PathBuf::from("/synthetic"), Some(db));
                ctx.session_id = Some("m231-plan".into());
                ctx.root_turn_id = Some("m231-root".into());
                execute(
                    json!({"explanation":format!("transition {i}"), "steps": [
                        {"id":"a","title":"a","kind":"analysis","status":"completed"},
                        {"id":"b","title":"b","kind":"verification","status":"in_progress"}
                    ]}),
                    &ctx,
                )
                .await
            }));
        }
        for task in tasks {
            assert!(
                !task
                    .await
                    .unwrap()
                    .expect("concurrent plan must commit")
                    .is_error
            );
        }
        let revisions: Vec<i64> = sqlx::query_scalar(
            "SELECT revision FROM chat_plan_events WHERE session_id='m231-plan' ORDER BY revision",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(revisions, (1..=8).collect::<Vec<_>>());
        db.close().await;
    }

    fn step(id: &str, status: &str) -> PlanStep {
        PlanStep {
            id: id.into(),
            title: id.into(),
            kind: "implementation".into(),
            status: status.into(),
            external_job_id: None,
        }
    }

    #[test]
    fn structured_plan_rejects_multiple_active_steps() {
        let args = UpdatePlanArgs {
            steps: vec![step("a", "in_progress"), step("b", "in_progress")],
            explanation: None,
            waiting_reason: None,
            next_action_owner: Default::default(),
            change_reason: None,
        };
        assert_eq!(
            validate(&args).unwrap_err(),
            "at most one plan step may be in_progress"
        );
    }

    #[test]
    fn structural_change_is_detected_independently_of_status() {
        let before = vec![step("a", "in_progress"), step("b", "pending")];
        let same = vec![step("a", "completed"), step("b", "in_progress")];
        let changed = vec![step("a", "completed"), step("c", "in_progress")];
        assert!(!structure_changed(&before, &same));
        assert!(structure_changed(&before, &changed));
    }

    #[test]
    fn sanitized_step_ids_remain_unique() {
        let common_prefix = "a".repeat(80);
        let mut args = UpdatePlanArgs {
            steps: vec![
                step(&format!("{common_prefix}x"), "in_progress"),
                step(&format!("{common_prefix}y"), "pending"),
            ],
            explanation: None,
            waiting_reason: None,
            next_action_owner: Default::default(),
            change_reason: None,
        };
        assert!(validate(&args).is_ok());

        sanitize(&mut args);

        assert!(validate(&args).is_err());
    }

    #[test]
    fn update_plan_schema_exposes_structured_next_action_owner() {
        let parameters = definition().function.parameters;
        assert_eq!(
            parameters["properties"]["next_action_owner"]["enum"],
            json!(["system", "external", "user"]),
        );
    }

    #[test]
    fn missing_next_action_owner_fails_safe_to_system() {
        let args: UpdatePlanArgs = serde_json::from_value(json!({
            "steps": [
                {"id": "a", "title": "a", "kind": "analysis", "status": "completed"},
                {"id": "b", "title": "b", "kind": "verification", "status": "pending"}
            ],
            "waiting_reason": "需要检查权限配置"
        }))
        .expect("legacy arguments remain valid");

        assert_eq!(
            args.next_action_owner,
            codefactory_agent_loop::types::NextActionOwner::System,
        );
    }
}
