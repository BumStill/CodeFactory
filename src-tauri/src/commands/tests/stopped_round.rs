// SPDX-License-Identifier: Apache-2.0

#[cfg(test)]
mod stopped_round {
    use super::*;

    #[tokio::test]
    async fn dot010r_next_start_preserves_local_work_without_replaying() -> anyhow::Result<()> {
        Box::pin(dot010r_settle_and_restart(RestartCase::Untracked)).await
    }

    #[tokio::test]
    async fn dot010r_next_start_clean_answer_stays_retired() -> anyhow::Result<()> {
        Box::pin(dot010r_settle_and_restart(RestartCase::Clean)).await
    }

    #[tokio::test]
    async fn dot010r_next_start_retains_unpushed_commit_past_supervision() -> anyhow::Result<()> {
        Box::pin(dot010r_settle_and_restart(RestartCase::Unpushed)).await
    }

    #[tokio::test]
    async fn dot010r_next_start_retires_unrelated_legacy_identity() -> anyhow::Result<()> {
        Box::pin(dot010r_settle_and_restart(RestartCase::Unrelated)).await
    }

    #[derive(Clone, Copy, PartialEq)]
    enum RestartCase {
        Clean,
        Untracked,
        Unpushed,
        Unrelated,
    }

    async fn dot010r_settle_and_restart(case: RestartCase) -> anyhow::Result<()> {
        use crate::commands::chat::{
            admit_persisted_chat_turn, apply_chat_objective_outcome, settle_chat_run_control,
        };
        use crate::agent::{
            execution_workspace::{allocate_or_attach, latest_for_session, ExecutionWorkspaceRequest},
            objective::{current_process_instance, ObjectiveKind, ObjectiveStatus, ObjectiveStore},
            thin_derive,
            thin_restart::{self, ResumeOrigin},
            thin_state, turn_view,
        };
        use crate::commands::session::{load_message_page, materialize_session_and_first_message};
        use crate::storage::db::{close_and_release_files, connect_startup};
        use codefactory_agent_loop::run::{RunOutcome, StopReason};

        // The production Git probe intentionally bounds parallel filesystem work.
        static FIXTURE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let _guard = FIXTURE.lock().await;
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join("source");
        fs::create_dir(&repo)?;
        git(&repo, &["init", "-b", "main"]);
        git(&repo, &["commit", "--allow-empty", "-m", "base"]);
        let url = format!(
            "sqlite://{}?mode=rwc",
            tmp.path().join("fixture.db").display()
        );
        let mut db = connect_startup(&url).await?;
        let session = uuid::Uuid::new_v4().to_string();
        let prompt = "检查项目，必要时新建 local-result.txt。";
        materialize_session_and_first_message(
            &db,
            &session,
            "project",
            repo.to_str().unwrap(),
            "chatgpt",
            "fixture",
            "fixed",
            "root",
            prompt,
            chrono::Utc::now().timestamp_millis(),
        )
        .await?;
        let run = crate::ChatRunControl::pending();
        let turn = Box::pin(admit_persisted_chat_turn(
            &db,
            &run,
            &session,
            Some("root"),
            prompt,
        ))
        .await?;
        assert!(!turn.already_settled && !turn.cancel_requested);
        assert_eq!(turn.objective.kind, ObjectiveKind::LocalMutation);
        let id = &turn.objective.id;
        let ws = allocate_or_attach(
            &db,
            ExecutionWorkspaceRequest {
                objective_id: id.clone(),
                session_id: Some(session.clone()),
                source_cwd: repo.clone(),
                workspace_container: tmp.path().join("managed"),
                process_instance: current_process_instance(),
            },
        )
        .await?;
        thin_state::save(&db, &session, &thin_state::ThinState::running()).await?;
        // Only the tool output and assistant message are fixtures. Settlement owns every terminal field.
        let dirty = case != RestartCase::Clean;
        let draft = ws.worktree_path.join("local-result.txt");
        if dirty {
            fs::write(&draft, "local draft")?;
        }
        if case == RestartCase::Unpushed {
            git(&ws.worktree_path, &["add", "local-result.txt"]);
            git(
                &ws.worktree_path,
                &["commit", "-m", "only in this workspace"],
            );
        }
        let tip = git(&ws.worktree_path, &["rev-parse", "HEAD"]);
        assert_eq!(tip != ws.head_sha, case == RestartCase::Unpushed);
        let answer = if dirty {
            "已在工作区写入本地草稿。"
        } else {
            "项目无需改动。"
        };
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('reply',?,'assistant',?,?)")
            .bind(&session).bind(answer).bind(chrono::Utc::now().timestamp_millis()).execute(&db).await?;
        let outcome = RunOutcome {
            final_text: answer.into(),
            final_message_id: Some("reply".into()),
            stop_reason: StopReason::Finished,
            completion_evidence: codefactory_agent_core::CompletionEvidence {
                completed: true,
                ..Default::default()
            },
            input_tokens: 1,
            output_tokens: 1,
        };
        Box::pin(apply_chat_objective_outcome(
            &db,
            id,
            turn.objective.revision,
            "root",
            &outcome,
            None,
        ))
        .await?;
        assert!(settle_chat_run_control(&db, &run.run_instance_id)
            .await?
            .is_none());
        drop(run);

        if matches!(case, RestartCase::Untracked | RestartCase::Unpushed) {
            use crate::commands::liveness_store::run_supervision_cycle;
            let at = ObjectiveStore::new(db.clone())
                .get(id)
                .await?
                .unwrap()
                .updated_at;
            if case == RestartCase::Unpushed {
                // Simulate the lease left by the executor just before settlement.
                sqlx::query(
                    "INSERT OR REPLACE INTO session_liveness_leases(
                    session_id,objective_id,root_turn_id,owner_kind,owner_id,started_at,
                    heartbeat_at,deadline_at,display_kind,display_summary,status,updated_at)
                    VALUES (?,?,'root','model','original',?,?,?,'model','fixture','active',?)",
                )
                .bind(&session)
                .bind(id)
                .bind(at)
                .bind(at)
                .bind(at + 60_000)
                .bind(at)
                .execute(&db)
                .await?;
            }
            let first = run_supervision_cycle(&db, at + 5_000).await?;
            let active: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM session_liveness_leases WHERE session_id=? AND status='active'",
            )
            .bind(&session)
            .fetch_one(&db)
            .await?;
            let later = run_supervision_cycle(&db, at + 61_000).await?;
            let events: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM session_liveness_events WHERE session_id=?")
                    .bind(&session)
                    .fetch_one(&db)
                    .await?;
            assert_eq!(
                (active, first.len(), later.len(), events),
                (0, 0, 0, 0),
                "stopped work must not count as a live model or a recovery"
            );
        }

        if case == RestartCase::Untracked {
            // The supervisor may already have captured a deadline before the
            // model settled. A vetoed decision is not a successful recovery.
            let store = ObjectiveStore::new(db.clone());
            let before = store.get(id).await?.unwrap();
            let resolution = crate::agent::objective_supervisor::resolve_liveness_failure(
                &store,
                id,
                before.updated_at + 61_000,
            )
            .await;
            assert_eq!(store.get(id).await?.unwrap().revision, before.revision);
            assert_eq!(resolution, ("no_recovery_path", "decision_withheld"));
        }

        // A prior independent compatibility identity must not inherit this turn's protection.
        if case == RestartCase::Unrelated {
            sqlx::query("INSERT INTO objectives(id,kind,session_id,root_turn_id,status,decision_type,domain,requested_acceptance,created_at,updated_at)
                VALUES ('older','local_mutation',?,'prior','active','continue','chat','validated_change',1,1)")
                .bind(&session).execute(&db).await?;
        }

        // Check real settlement first, then reopen the database twice with distinct restart identities.
        for stage in ["settled", "next-process-1", "next-process-2"] {
            if stage != "settled" {
                close_and_release_files(db).await;
                db = connect_startup(&url).await?;
            }
            let store = ObjectiveStore::new(db.clone());
            assert_eq!(crate::session_executor_alive(&session), Some(false));
            if stage != "settled" {
                thin_restart::capture_restart_interruptions(&db).await?;
                assert_eq!(store.reconcile_stale_chat_run_controls(stage).await?, 0);
                thin_derive::reconcile_orphan_turns(&db).await?;
                let changed = store.reconcile_stale_active_objectives(stage).await?;
                if case == RestartCase::Unrelated {
                    assert_eq!(
                        store.get("older").await?.unwrap().status,
                        ObjectiveStatus::LegacyOrphan,
                        "{stage}"
                    );
                    assert_eq!(
                        changed,
                        usize::from(stage == "next-process-1"),
                        "preservation is not recovery"
                    );
                }
                store.reconcile_stale_chat_turns().await?;
                turn_view::reconcile_legacy_projections(&db).await?;
                let later = chrono::Utc::now().timestamp_millis()
                    + thin_restart::RUNNING_WITHOUT_EXECUTOR_GRACE_MS
                    + 1;
                for origin in [
                    ResumeOrigin::Startup,
                    ResumeOrigin::Heartbeat,
                    ResumeOrigin::ModelAvailability,
                ] {
                    assert!(
                        origin.candidates(&db, later, |_| false).await?.is_empty(),
                        "{stage}"
                    );
                }
                assert!(
                    thin_restart::claim_restart(&db, &session, "root")
                        .await?
                        .is_none(),
                    "{stage}"
                );
            }

            if stage == "next-process-1" {
                let now = chrono::Utc::now().timestamp_millis();
                if case == RestartCase::Untracked {
                    sqlx::query(
                        "UPDATE execution_workspaces SET updated_at=?,lease_expires_at=? WHERE id=?",
                    )
                    .bind(now - 25 * 3600 * 1000)
                    .bind(now - 1)
                    .bind(&ws.id)
                    .execute(&db)
                    .await?;
                    let pass = crate::agent::execution_workspace::run_cleanup_pass(
                        &db,
                        &tmp.path().join("managed"),
                        "stop-test",
                    )
                    .await?;
                    assert_eq!(pass.closed, 0, "archived a stopped round");
                }
                if matches!(case, RestartCase::Untracked | RestartCase::Unpushed) {
                    use crate::commands::liveness_store::{
                        run_supervision_cycle, STALE_OBJECTIVE_AGE_MS,
                    };
                    let before = store.get(id).await?.unwrap();
                    run_supervision_cycle(&db, now + STALE_OBJECTIVE_AGE_MS + 1).await?;
                    let after = store.get(id).await?.unwrap();
                    assert_eq!(
                        (after.revision, after.updated_at),
                        (before.revision, before.updated_at),
                        "a sweep must not manufacture progress"
                    );
                }
            }
            let obj = store
                .get_by_root_turn("root")
                .await?
                .expect("original objective");
            assert_eq!(&obj.id, id);
            assert_eq!(
                obj.status,
                if dirty {
                    ObjectiveStatus::Active
                } else {
                    ObjectiveStatus::LegacyOrphan
                },
                "{stage}"
            );
            assert!(obj.remediation_id.is_none() && obj.next_observation_at.is_none());
            let state = thin_state::load(&db, &session).await?.expect("thin state");
            assert_eq!(state.state, thin_state::SessionState::Ended);
            assert_eq!(
                state.failure_signature.as_deref(),
                dirty.then_some("round_stopped")
            );
            assert!(state.wake_source.is_none());
            assert!(
                matches!(turn_view::read(&db, &session).await?, turn_view::TurnView::Ended { reason }
                if !reason.is_empty() && (!dirty || reason.contains(if case == RestartCase::Unpushed { "未推送" } else { "未提交" })))
            );
            let closed: bool = sqlx::query_scalar(
                "SELECT (SELECT COUNT(*) FROM chat_run_controls)=1 AND (SELECT COUNT(*) FROM chat_turn_state)=1
                 AND EXISTS (SELECT 1 FROM chat_turn_state t JOIN chat_run_controls c USING(session_id,root_turn_id,objective_id)
                   WHERE t.session_id=? AND t.root_turn_id='root' AND t.objective_id=? AND t.status='finalizing'
                   AND t.completed_at IS NOT NULL AND t.terminal_reason IS NOT NULL AND t.recent_activity_kind='thin_ended'
                   AND t.visible_final_message_id IS ? AND c.status='completed' AND c.settled_at IS NOT NULL)
                 AND NOT EXISTS (SELECT 1 FROM wakeup_schedules)
                 AND NOT EXISTS (SELECT 1 FROM objective_remediations)
                 AND NOT EXISTS (SELECT 1 FROM sessions WHERE delivery_authorized=1)"
            ).bind(&session).bind(id).bind((!dirty).then_some("reply")).fetch_one(&db).await?;
            assert!(
                closed,
                "{stage}: unexpected turn, run, success receipt, wake or authorization"
            );
            let retired: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM objective_events WHERE objective_id=? AND event_type='status_transition' AND status='legacy_orphan'"
            ).bind(id).fetch_one(&db).await?;
            assert_eq!(retired, if dirty { 0 } else { 1 });
            let page = load_message_page(&db, &session, None, 4).await?;
            assert_eq!(page.messages.len(), 2);
            assert_eq!(page.messages[0].id, "root");
            let reply = &page.messages[1];
            assert_eq!(
                (
                    reply.id.as_str(),
                    reply.role.as_str(),
                    reply.content.as_str()
                ),
                ("reply", "assistant", answer)
            );
            assert_ne!(
                reply.completion_state.as_deref(),
                Some("rejected_candidate")
            );
            let mut expected = ws.view();
            if !dirty {
                // A clean answer hands its workspace to the normal asynchronous cleanup.
                expected.state = "cleanup_pending".into();
            }
            assert_eq!(
                latest_for_session(&db, &session).await?,
                Some(expected),
                "{stage}"
            );
            assert_eq!(git(&ws.worktree_path, &["rev-parse", "HEAD"]), tip);
            assert_eq!(
                git(
                    &ws.worktree_path,
                    &["status", "--porcelain=v1", "--untracked-files=all"]
                ),
                if dirty && case != RestartCase::Unpushed {
                    "?? local-result.txt"
                } else {
                    ""
                }
            );
            if dirty {
                assert_eq!(fs::read_to_string(&draft)?, "local draft");
            }
            assert!(!repo.join("local-result.txt").exists());
        }
        if matches!(case, RestartCase::Untracked | RestartCase::Unpushed) {
            use codefactory_agent_core::ToolKind;
            use codefactory_agent_loop::policy::capability_denial;
            let store = ObjectiveStore::new(db.clone());
            let saved = tmp.path().join("owner-saved.txt");
            for (root, reply, prompt) in [
                (
                    "review",
                    "review-reply",
                    "只读审查原工作区的 local-result.txt，不要修改文件。",
                ),
                (
                    "finish",
                    "finish-reply",
                    "我已自行另存草稿。只读审查原工作区是否干净，不要修改文件。",
                ),
            ] {
                let finish = root == "finish";
                if finish {
                    if case == RestartCase::Unpushed {
                        break;
                    } // No synthetic publication.
                      // The fixture owner takes the draft between turns, with no executor running.
                    fs::rename(&draft, &saved)?;
                    assert_eq!(fs::read_to_string(&saved)?, "local draft");
                }
                let prior = store.get(id).await?.unwrap();
                let control = crate::ChatRunControl::pending();
                let next = Box::pin(admit_persisted_chat_turn(
                    &db,
                    &control,
                    &session,
                    Some(root),
                    prompt,
                ))
                .await?;
                assert!(!next.already_settled && !next.cancel_requested);
                assert_eq!(&next.objective.id, id);
                assert_eq!(next.objective.revision, prior.revision + 1);
                assert_eq!(next.objective.resume_cursor.as_deref(), Some(root));
                assert_eq!(next.directory_entry, Entry::FirstAdmission);
                let cap = next.contract.capability;
                assert_eq!(cap, TurnCapability::ReviewOnly);
                let cwd = Turn {
                    session: &session,
                    root: &next.root_turn_id,
                    objective: &next.objective.id,
                }
                .resolve_chat_execution_cwd(
                    || panic!("must not allocate"),
                    &db,
                    repo.to_str().unwrap(),
                    cap,
                    false,
                    next.directory_entry,
                )
                .await?;
                assert_eq!(cwd, ws.worktree_path);
                check_tool(&db, &session, root, &cwd).await?;
                assert!(check_tool(&db, &session, root, &repo).await.is_err());
                let args = serde_json::json!({"path":"local-result.txt"});
                assert!(
                    capability_denial(cap, "read_file", "read_file", &ToolKind::ReadOnly, &args)
                        .is_none()
                );
                assert!(
                    capability_denial(cap, "edit_file", "edit_file", &ToolKind::Mutation, &args)
                        .is_some()
                );
                assert_eq!(git(&cwd, &["rev-parse", "HEAD"]), tip);
                assert_eq!(
                    git(&cwd, &["status", "--porcelain=v1", "--untracked-files=all"]),
                    if !finish && case == RestartCase::Untracked {
                        "?? local-result.txt"
                    } else {
                        ""
                    }
                );
                if !finish {
                    assert_eq!(
                        fs::read_to_string(cwd.join("local-result.txt"))?,
                        "local draft"
                    );
                }
                let text = if finish {
                    "原工作区已干净。"
                } else {
                    "原工作区可读，草稿内容为 local draft。"
                };
                sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES (?,?,'assistant',?,?)")
                    .bind(reply).bind(&session).bind(text).bind(chrono::Utc::now().timestamp_millis()).execute(&db).await?;
                let result = RunOutcome {
                    final_text: text.into(),
                    final_message_id: Some(reply.into()),
                    stop_reason: StopReason::Finished,
                    completion_evidence: codefactory_agent_core::CompletionEvidence {
                        completed: true,
                        ..Default::default()
                    },
                    input_tokens: 1,
                    output_tokens: 1,
                };
                Box::pin(apply_chat_objective_outcome(
                    &db,
                    id,
                    next.objective.revision,
                    root,
                    &result,
                    None,
                ))
                .await?;
                assert!(settle_chat_run_control(&db, &control.run_instance_id)
                    .await?
                    .is_none());
                drop(control);
                assert_eq!(
                    store.get(id).await?.unwrap().status,
                    if finish {
                        ObjectiveStatus::LegacyOrphan
                    } else {
                        ObjectiveStatus::Active
                    }
                );
                let intact: bool = sqlx::query_scalar(
                    "SELECT (SELECT COUNT(*) FROM chat_run_controls)=?
                       AND (SELECT COUNT(*) FROM chat_run_controls WHERE root_turn_id='root')=1
                       AND NOT EXISTS (SELECT 1 FROM chat_run_controls WHERE status<>'completed' OR settled_at IS NULL)
                       AND EXISTS (SELECT 1 FROM chat_turn_state WHERE root_turn_id=? AND objective_id=?
                                   AND completed_at IS NOT NULL AND visible_final_message_id IS ?)
                       AND NOT EXISTS (SELECT 1 FROM sessions WHERE delivery_authorized=1 OR delivery_ceiling IS NOT NULL)
                       AND NOT EXISTS (SELECT 1 FROM delivery_runs) AND NOT EXISTS (SELECT 1 FROM wakeup_schedules)"
                ).bind(if finish { 3_i64 } else { 2 }).bind(root).bind(id).bind(finish.then_some(reply)).fetch_one(&db).await?;
                assert!(intact, "{root}: replay, delivery or incorrect settlement");
                assert!(thin_restart::claim_restart(&db, &session, "root")
                    .await?
                    .is_none());
                assert_eq!(git(&cwd, &["rev-parse", "HEAD"]), tip);
                assert!(git(&cwd, &["remote"]).is_empty());
                if !finish {
                    assert_eq!(fs::read_to_string(&draft)?, "local draft");
                    continue;
                }
                assert_eq!(
                    latest_for_session(&db, &session).await?.unwrap().state,
                    "cleanup_pending"
                );
                // Age only the settled checkout. Do not supply a terminal state or release a lease.
                let old = chrono::Utc::now().timestamp_millis() - 25 * 3600 * 1000;
                sqlx::query("UPDATE execution_workspaces SET updated_at=? WHERE id=?")
                    .bind(old)
                    .bind(&ws.id)
                    .execute(&db)
                    .await?;
                let pass = crate::agent::execution_workspace::run_cleanup_pass(
                    &db,
                    &tmp.path().join("managed"),
                    "after-manual-close",
                )
                .await?;
                assert_eq!(pass.closed, 1);
                assert_eq!(
                    latest_for_session(&db, &session).await?.unwrap().state,
                    "closed"
                );
                assert!(!cwd.try_exists()?);
                assert_eq!(fs::read_to_string(&saved)?, "local draft");
            }
        }
        close_and_release_files(db).await;
        Ok(())
    }
}
