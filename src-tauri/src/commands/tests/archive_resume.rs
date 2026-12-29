#[tokio::test]
async fn dot045d_reopen_only_the_archived_generation_under_the_original_claim() {
    for mode in [
        "current",
        "replaced",
        "swapped",
        "no-seal",
        "changed-epoch",
        "cancelled",
        "occupied",
        "branch",
        "failed-activation",
        "unknown-tool",
    ] {
        Box::pin(reopen_case(mode)).await;
    }
}

#[tokio::test]
async fn dot045d_reopen_guard_staged() {
    Box::pin(reopen_case("staged")).await;
}

#[tokio::test]
async fn dot045d_packed_ref_keeps_unfinished_checkout_for_resume() {
    Box::pin(reopen_case("packed")).await;
}

#[tokio::test]
async fn dot045d_packed_ref_allows_finished_cleanup() {
    Box::pin(reopen_case("packed-finished")).await;
}

#[tokio::test]
async fn dot045d_reopen_guard_pending() {
    Box::pin(reopen_case("pending")).await;
}

#[tokio::test]
async fn dot045d_reopen_guard_readonly() {
    Box::pin(reopen_case("readonly")).await;
}

#[tokio::test]
async fn dot045d_reopen_guard_postreserve() {
    Box::pin(reopen_case("postreserve")).await;
}

#[tokio::test]
async fn dot045d_reopen_guard_permissions() {
    Box::pin(reopen_case("permissions")).await;
}

#[tokio::test]
async fn dot045d_reopen_guard_staging() {
    Box::pin(reopen_case("staging")).await;
}

#[tokio::test]
async fn dot045d_platform_staging_keeps_readonly_entry() {
    Box::pin(reopen_case("staging-readonly")).await;
}

#[tokio::test]
async fn dot045d_reopen_only_retires_its_own_surviving_ref() {
    Box::pin(reopen_case("leftover")).await;
    Box::pin(reopen_case("recreated")).await;
}

#[tokio::test]
async fn dot045d_reopen_after_close_before_retiring_checkout() {
    for mode in [
        "before-remove",
        "before-remove-switched",
        "before-remove-replaced",
    ] {
        Box::pin(reopen_case(mode)).await;
    }
}

#[tokio::test]
async fn dot045d_reopen_incomplete_cancel_projection() {
    Box::pin(reopen_case("terminal-status")).await;
}

#[tokio::test]
async fn dot045d_reopen_incomplete_staging_with_index_changes() {
    Box::pin(reopen_case("staging-index")).await;
}

#[tokio::test]
async fn dot045d_reopen_incomplete_binding_identity() {
    Box::pin(reopen_case("binding-identity")).await;
}

async fn reopen_case(mode: &str) {
    use crate::agent::objective::{
        DecisionRouter, ObjectiveKind, ObjectiveStore, RecoveryDomain, RouteSignal,
    };

    use crate::agent::execution_workspace::{
        allocate_or_attach, reopen::archive_worktree_arg, run_cleanup_pass,
        ExecutionWorkspaceRequest,
    };
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("src");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]);
    fs::write(repo.join("old.txt"), "tracked").unwrap();
    git(&repo, &["add", "old.txt"]);
    git(&repo, &["commit", "-m", "test"]);
    let url = format!(
        "sqlite://{}?mode=rwc",
        tmp.path().join("synthetic.db").display()
    );
    let db = crate::storage::db::connect(&url).await.unwrap();
    fixture(&db, &repo).await;

    sqlx::query("UPDATE sessions SET delivery_mode=? WHERE id='s'")
        .bind("legacy")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at) VALUES ('r','s','working','working',1,1)")
                .execute(&db).await.unwrap();
    let store = ObjectiveStore::new(db.clone());
    let original = store
        .ensure_chat_objective("s", "r", ObjectiveKind::LocalMutation, "validated_change")
        .await
        .unwrap();
    let turn = Turn {
        session: "s",
        root: "r",
        objective: &original.id,
    };
    let ws = allocate_or_attach(
        &db,
        ExecutionWorkspaceRequest {
            objective_id: original.id.clone(),
            session_id: Some("s".into()),
            source_cwd: repo.clone(),
            workspace_container: tmp.path().join("managed"),
            process_instance: crate::agent::objective::current_process_instance(),
        },
    )
    .await
    .unwrap();
    let work = &ws.worktree_path;
    let binding = Binding {
        objective: original.id.clone(),
        source: identity(&repo).unwrap(),
        execution: identity(work).unwrap(),
    };
    sqlx::query("INSERT INTO gate_events(id,session_id,kind,content,created_at) VALUES ('turn-directory:r','s','turn_directory',?,1)")
                .bind(serde_json::to_string(&binding).unwrap()).execute(&db).await.unwrap();

    fs::write(work.join("local.txt"), "unpublished").unwrap();
    git(work, &["add", "local.txt"]);
    git(work, &["commit", "-m", "local only"]);
    let head = git(work, &["rev-parse", "HEAD"]);
    fs::write(work.join("draft.txt"), "unsaved").unwrap();
    if mode == "staging-readonly" {
        let path = work.join("local.txt");
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(path, permissions).unwrap();
    }
    let now = Utc::now().timestamp_millis();
    fs::remove_file(work.join("old.txt")).unwrap();
    if mode == "staged" {
        fs::write(work.join("local.txt"), "index only").unwrap();
        git(work, &["add", "local.txt"]);
        fs::write(work.join("local.txt"), "newer edits").unwrap();
    }
    if mode == "pending" {
        sqlx::query("CREATE TRIGGER pending BEFORE UPDATE OF failure_code ON execution_workspaces
         WHEN OLD.failure_code='archive_remove_pending' AND NEW.failure_code IS NULL BEGIN SELECT RAISE(IGNORE); END")
            .execute(&db).await.unwrap();
    }
    if mode == "readonly" {
        sqlx::query(
            "UPDATE messages SET content='only analyze, do not change any files' WHERE id='r'",
        )
        .execute(&db)
        .await
        .unwrap();
    }
    // A cleanup can precede the first durable retry; the new sweep protects already pending retries.
    sqlx::query("UPDATE execution_workspaces SET updated_at=?,lease_expires_at=? WHERE id=?")
        .bind(now - 25 * 3600000)
        .bind(now - 24 * 3600000)
        .bind(&ws.id)
        .execute(&db)
        .await
        .unwrap();
    let before_remove = mode.starts_with("before-remove");
    if before_remove {
        git(&repo, &["worktree", "lock", &archive_worktree_arg(work)]);
    }
    let locked = matches!(mode, "leftover" | "recreated");
    let lock = repo
        .join(".git/refs/heads")
        .join(format!("{}.lock", ws.branch_name));
    if locked {
        fs::write(&lock, "busy").unwrap();
    }
    let packed = mode == "packed";
    if packed || mode == "packed-finished" {
        git(&repo, &["pack-refs", "--all", "--prune"]);
        assert!(!repo.join(".git/refs/heads").join(&ws.branch_name).exists());
        assert_eq!(git(&repo, &["rev-parse", &ws.branch_name]), head);
        if !packed {
            sqlx::query("UPDATE chat_turn_state SET completed_at=2 WHERE root_turn_id='r'")
                .execute(&db)
                .await
                .unwrap();
        }
    }
    let outcome = run_cleanup_pass(&db, &tmp.path().join("managed"), "archive-test")
        .await
        .unwrap();
    if mode == "packed-finished" {
        assert_eq!(outcome.closed, 1);
        assert!(!work.exists());
        assert_eq!(git(&repo, &["branch", "--list", &ws.branch_name]), "");
        return;
    }
    if mode == "staged" {
        assert!(work.exists(), "lost index-only edits");
        assert_eq!(git(work, &["show", ":local.txt"]), "index only");
        assert_eq!(
            fs::read_to_string(work.join("local.txt")).unwrap(),
            "newer edits"
        );
        return;
    }
    if packed {
        let branch = git(&repo, &["branch", "--list", &ws.branch_name]);
        assert_eq!(
            (
                outcome.preserved,
                outcome.closed,
                work.is_dir(),
                branch.contains(&ws.branch_name)
            ),
            (1, 0, true, true),
            "no loose ref generation: retain both the checkout and the branch"
        );
        assert!(sqlx::query_scalar::<_, bool>(
            "SELECT state='active' AND closed_at IS NULL AND failure_code IS NULL
                AND NOT EXISTS(SELECT 1 FROM gate_events WHERE kind='workspace_close')
             FROM execution_workspaces WHERE id=?"
        )
        .bind(&ws.id)
        .fetch_one(&db)
        .await
        .unwrap());
    } else if locked {
        fs::remove_file(lock).unwrap();
        assert_eq!(git(&repo, &["rev-parse", &ws.branch_name]), head);
        if mode == "recreated" {
            git(&repo, &["branch", "-D", &ws.branch_name]);
            git(&repo, &["branch", &ws.branch_name, &head]);
        }
    } else if before_remove {
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT failure_code FROM execution_workspaces")
                .fetch_one(&db)
                .await
                .unwrap(),
            "archive_remove_pending"
        );
        git(&repo, &["worktree", "unlock", &archive_worktree_arg(work)]);
        if mode == "before-remove-switched" {
            git(work, &["switch", "--detach", "HEAD"]);
        }
        if mode == "before-remove-replaced" {
            fs::rename(work, work.with_extension("original")).unwrap();
            fs::create_dir(work).unwrap();
        }
        fs::write(work.join("draft.txt"), "later edit").unwrap();
    } else if mode == "pending" {
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT failure_code FROM execution_workspaces")
                .fetch_one(&db)
                .await
                .unwrap(),
            "archive_remove_pending"
        );
        sqlx::query("DROP TRIGGER pending")
            .execute(&db)
            .await
            .unwrap();
    } else {
        assert_eq!(outcome.closed, 1);
    }

    let waiting = DecisionRouter::route(
        &original,
        RouteSignal::TechnicalFailure {
            domain: RecoveryDomain::Chat,
            failure_code: "provider_timeout".into(),
            failure_signature: "provider_timeout:archive".into(),
            next_observation_at: now - 1,
            resume_cursor: Some("r".into()),
        },
    )
    .unwrap();
    store
        .apply_decision(original.revision, waiting)
        .await
        .unwrap();
    assert_eq!(work.exists(), before_remove || packed);
    assert_eq!(
        git(&repo, &["branch", "--list", &ws.branch_name]).contains(&ws.branch_name),
        locked || before_remove || packed
    );
    db.close().await;
    let db = crate::storage::db::connect(&url).await.unwrap();
    let store = ObjectiveStore::new(db.clone());
    let claim = store
        .claim_due_remediations("original", 1, 60000)
        .await
        .unwrap()
        .pop()
        .unwrap();
    let permit = codefactory_agent_loop::tool::MutationPermit {
        objective_id: claim.objective.id.clone(),
        remediation_id: claim.remediation_id.clone(),
        owner: "original".into(),
        claim_epoch: claim.claim_epoch,
        binding_id: claim.binding_id.clone(),
        resource_generation: claim.resource_generation,
    };
    assert_eq!(permit.objective_id, original.id);
    assert!(permit.binding_id.is_some());
    assert!(store.claim_is_current(&permit).await.unwrap());
    let run = crate::ChatRunControl::pending();
    super::super::register_chat_run_control(&db, &run, "s")
        .await
        .unwrap();
    super::super::bind_chat_run_root(&db, &run.run_instance_id, "s", "r")
        .await
        .unwrap();
    super::super::bind_chat_run_objective(
        &db,
        &run.run_instance_id,
        "s",
        "r",
        &original.id,
        claim.objective.revision,
    )
    .await
    .unwrap();
    if mode == "replaced" {
        for table in ["objective_remediations", "objectives"] {
            sqlx::query(&format!(
                "UPDATE {table} SET lease_expires_at=1 WHERE lease_owner='original'"
            ))
            .execute(&db)
            .await
            .unwrap();
        }
        let successor = store
            .claim_due_remediations("successor", 1, 60000)
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert!(successor.claim_epoch > claim.claim_epoch);
        assert!(!store.claim_is_current(&permit).await.unwrap());
    }
    let container = || Ok(tmp.path().join("managed"));
    let package: Option<String> =
        sqlx::query_scalar("SELECT failure_detail FROM execution_workspaces WHERE id=?")
            .bind(&ws.id)
            .fetch_one(&db)
            .await
            .unwrap();
    let package = package
        .as_deref()
        .map(|s| Path::new(s.strip_prefix("工作区归档： ").unwrap()));
    if packed {
        assert!(package.is_none());
    } else {
        assert!(package.unwrap().is_file());
    }
    match mode {
        "terminal-status" => {
            sqlx::query("UPDATE chat_turn_state SET status='cancelled' WHERE root_turn_id='r'")
                .execute(&db)
                .await
                .unwrap();
        }
        "binding-identity" => {
            sqlx::query("UPDATE objective_bindings SET identity_digest=substr(identity_digest,1,length(identity_digest)-1)||CASE substr(identity_digest,-1) WHEN '0' THEN '1' ELSE '0' END WHERE id=?")
                .bind(&permit.binding_id).execute(&db).await.unwrap();
        }
        "staging" | "staging-index" | "staging-readonly" => {
            let slot = work.parent().unwrap().join(".restore-fixture");
            fs::create_dir(&slot).unwrap();
            let checkout = slot.join(work.file_name().unwrap());
            fs::create_dir(&checkout).unwrap();
            let target = identity_at(&checkout, work).unwrap();
            sqlx::query("UPDATE gate_events SET content=json_set(content,'$.prepared',?,'$.staging','.restore-fixture') WHERE kind='workspace_close'")
                .bind(target).execute(&db).await.unwrap();
            git(
                &repo,
                &[
                    "worktree",
                    "add",
                    "--detach",
                    "--no-checkout",
                    &archive_worktree_arg(&checkout),
                    &head,
                ],
            );
            assert!(
                checkout.join(".git").is_file(),
                "Git did not register the staged checkout at the requested path"
            );
            if mode == "staging-readonly" {
                let path = checkout.join("local.txt");
                fs::write(&path, "unpublished").unwrap();
                let mut permissions = fs::metadata(&path).unwrap().permissions();
                permissions.set_readonly(true);
                fs::set_permissions(path, permissions).unwrap();
            }
            if mode == "staging-index" {
                git(&checkout, &["read-tree", "HEAD"]);
                fs::write(checkout.join("local.txt"), "index only").unwrap();
                git(&checkout, &["add", "local.txt"]);
                fs::remove_file(checkout.join("local.txt")).unwrap();
            }
        }
        "postreserve" => {
            sqlx::query("CREATE TRIGGER cancel_on_prepare AFTER UPDATE ON gate_events WHEN NEW.kind='workspace_close' AND json_extract(NEW.content,'$.prepared') IS NOT NULL BEGIN UPDATE chat_run_controls SET cancel_requested_at=1; END")
                .execute(&db).await.unwrap();
        }
        "permissions" => {
            sqlx::query("UPDATE sessions SET permission_mode='safe'")
                .execute(&db)
                .await
                .unwrap();
        }
        "swapped" => {
            let package = package.unwrap();
            let mut bytes = fs::read(package).unwrap();
            bytes[0] ^= 1;
            fs::write(package, bytes).unwrap();
        }
        "no-seal" => {
            assert_eq!(
                sqlx::query("DELETE FROM gate_events WHERE kind='workspace_close'")
                    .execute(&db)
                    .await
                    .unwrap()
                    .rows_affected(),
                1
            );
        }
        "changed-epoch" => {
            sqlx::query("UPDATE sessions SET delivery_auth_epoch=delivery_auth_epoch+2")
                .execute(&db)
                .await
                .unwrap();
        }
        "cancelled" => {
            sqlx::query("UPDATE chat_run_controls SET cancel_requested_at=123")
                .execute(&db)
                .await
                .unwrap();
        }
        "unknown-tool" => {
            sqlx::query("UPDATE chat_turn_state SET terminal_reason='tool_result_unknown'")
                .execute(&db)
                .await
                .unwrap();
        }
        "occupied" => {
            fs::create_dir(work).unwrap();
            fs::write(work.join("external"), "external").unwrap();
        }
        "branch" => {
            git(&repo, &["branch", &ws.branch_name, "main"]);
        }
        "failed-activation" => {
            sqlx::query("CREATE TRIGGER refuse_restore BEFORE UPDATE OF state ON execution_workspaces WHEN NEW.state='active' BEGIN SELECT RAISE(IGNORE); END")
                .execute(&db).await.unwrap();
        }
        "current" => {
            assert!(turn
                .prepare_claimed_workspace(
                    &db,
                    &repo,
                    TurnCapability::ReviewOnly,
                    &run,
                    &permit,
                    || panic!()
                )
                .await
                .unwrap()
                .is_none());
            assert!(turn
                .resolve_chat_execution_cwd(
                    || panic!("no ordinary reattach"),
                    &db,
                    repo.to_str().unwrap(),
                    TurnCapability::Implement,
                    false,
                    Entry::Resume
                )
                .await
                .is_err());
            assert!(!work.exists());
            sqlx::query("UPDATE chat_turn_state SET phase='recovering',status='waiting_system'")
                .execute(&db)
                .await
                .unwrap();
        }
        _ => (),
    }
    let resume = || {
        turn.prepare_claimed_workspace(
            &db,
            &repo,
            TurnCapability::Implement,
            &run,
            &permit,
            container,
        )
    };
    let resumed = resume().await;
    if packed {
        // Reuse the original active checkout through ordinary reattachment.
        assert!(resumed.unwrap().is_none());
    } else if !matches!(
        mode,
        "current" | "pending" | "staging" | "staging-readonly" | "leftover" | "before-remove"
    ) {
        assert!(resumed.is_err(), "unexpected recovery in {mode}");
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT state FROM execution_workspaces WHERE id=?")
                .bind(&ws.id)
                .fetch_one(&db)
                .await
                .unwrap(),
            "closed"
        );
        assert!(package.unwrap().exists());
        assert_eq!(
            load(&db, "s", "r").await.unwrap().unwrap().execution,
            binding.execution
        );
        if mode == "staging-index" {
            let checkout = work
                .parent()
                .unwrap()
                .join(".restore-fixture")
                .join(work.file_name().unwrap());
            assert_eq!(git(&checkout, &["show", ":local.txt"]), "index only");
            assert!(!work.exists());
            return;
        }
        if before_remove {
            assert_eq!(
                fs::read_to_string(work.join("draft.txt")).unwrap(),
                "later edit"
            );
            if mode == "before-remove-switched" {
                assert_eq!(git(work, &["branch", "--show-current"]), "");
            }
            return;
        }
        if mode == "recreated" {
            assert_eq!(git(&repo, &["rev-parse", &ws.branch_name]), head);
            assert!(!work.exists());
            return;
        }
        if mode == "occupied" {
            assert_eq!(
                fs::read_to_string(work.join("external")).unwrap(),
                "external"
            );
            return;
        }
        if mode != "failed-activation" {
            assert!(!work.exists());
            if mode == "branch" {
                assert_eq!(
                    git(&repo, &["rev-parse", &ws.branch_name]),
                    git(&repo, &["rev-parse", "main"])
                );
            } else {
                assert_eq!(git(&repo, &["branch", "--list", &ws.branch_name]), "");
            }
            return;
        }
        // Publication succeeded but activation failed. A retry may adopt
        // that precise directory. It must not re-extract over a later edit.
        check_tool(&db, "s", "r", work).await.unwrap_err();
        fs::write(work.join("draft.txt"), "later edit").unwrap();
        sqlx::query("DROP TRIGGER refuse_restore")
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(resume().await.unwrap().as_ref(), Some(work));
    } else {
        assert_eq!(resumed.unwrap().as_ref(), Some(work));
    }
    assert!(resume().await.unwrap().is_none());
    if !packed {
        assert!(package.unwrap().is_file());
    }
    let attached = crate::agent::execution_workspace::attach_existing(
        &db,
        &original.id,
        &crate::agent::objective::current_process_instance(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(&attached.worktree_path, work);
    if mode == "staging-readonly" {
        let path = work.join("local.txt");
        assert_eq!(fs::read(&path).unwrap(), b"unpublished");
        assert!(fs::metadata(path).unwrap().permissions().readonly());
    }
    assert_eq!(git(work, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        fs::read_to_string(work.join("draft.txt")).unwrap(),
        if mode == "failed-activation" || before_remove {
            "later edit"
        } else {
            "unsaved"
        }
    );
    check_tool(&db, "s", "r", work).await.unwrap();
    assert!(!repo.join("draft.txt").exists());
    assert!(!work.join("old.txt").exists());
    assert_eq!(git(work, &["branch", "--show-current"]), ws.branch_name);
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");
    assert!(store.claim_is_current(&permit).await.unwrap());
}
