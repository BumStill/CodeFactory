// SPDX-License-Identifier: Apache-2.0
use super::{ObjectiveKind, ObjectiveStatus, ObjectiveStore};
use codefactory_agent_loop::tool::MutationPermit;

async fn add_turn(db: &sqlx::SqlitePool, root: &str) {
    sqlx::query(
        "INSERT INTO messages(id,session_id,role,content,created_at)
         VALUES (?1,'s','user',?1,1)",
    )
    .bind(root)
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at)
         VALUES (?,'s','planning','active',1,1)",
    )
    .bind(root)
    .execute(db)
    .await
    .unwrap();
}

async fn chat(url: &str, continuation: bool) -> (sqlx::SqlitePool, super::ObjectiveSnapshot) {
    chat_mode(url, continuation, "legacy").await
}

async fn chat_mode(
    url: &str,
    continuation: bool,
    mode: &str,
) -> (sqlx::SqlitePool, super::ObjectiveSnapshot) {
    let db = crate::storage::db::connect(url).await.unwrap();
    sqlx::query(
        "INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode)
         VALUES ('s','synthetic','/synthetic','test',1,1,?)",
    )
    .bind(mode)
    .execute(&db)
    .await
    .unwrap();
    let store = ObjectiveStore::new(db.clone());
    add_turn(&db, "A").await;
    let original = store
        .ensure_chat_objective("s", "A", ObjectiveKind::LocalMutation, "validated_change")
        .await
        .unwrap();
    if !continuation {
        return (db, original);
    }
    add_turn(&db, "B").await;
    let continued = store
        .ensure_or_continue_chat_objective(
            "s",
            "B",
            Some("A"),
            ObjectiveKind::LocalMutation,
            "validated_change",
        )
        .await
        .unwrap();
    assert_eq!(continued.id, original.id);
    assert_eq!(continued.status, ObjectiveStatus::Active);
    assert_eq!(continued.root_turn_id.as_deref(), Some("A"));
    assert_eq!(continued.resume_cursor.as_deref(), Some("B"));
    (db, continued)
}

/// A user continuation takes the same Objective from A to B. Startup must
/// keep B live and issue the first recovery permit for B's own binding.
#[tokio::test]
async fn dot045d_restart_claim_stays_on_the_continuation_root() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!(
        "sqlite://{}?mode=rwc",
        dir.path().join("cursor.db").display()
    );
    let (db, continued) = chat(&url, true).await;
    let binding = sqlx::query_as::<_, (String, i64)>(
        "SELECT id,resource_generation FROM objective_bindings
         WHERE objective_id=? AND domain='chat' AND resource_kind='chat_root_turn' AND resource_id='B'",
    ).bind(&continued.id).fetch_one(&db).await.unwrap();
    let turns = |pool: sqlx::SqlitePool| async move {
        sqlx::query_as::<_, (String, String, Option<String>, bool)>(
            "SELECT root_turn_id,status,terminal_reason,completed_at IS NULL
             FROM chat_turn_state WHERE session_id='s' ORDER BY root_turn_id",
        )
        .fetch_all(&pool)
        .await
        .unwrap()
    };
    let before = turns(db.clone()).await;
    assert_eq!(
        before,
        vec![
            (
                "A".into(),
                "completed".into(),
                Some("superseded_by_user_reprompt".into()),
                false
            ),
            ("B".into(), "active".into(), None, true),
        ],
    );
    db.close().await;

    // Run the two startup passes in lib.rs order. Only the process identity
    // changes. Never update a cursor, binding, lease or remediation by hand.
    let db = crate::storage::db::connect_startup(&url).await.unwrap();
    let store = ObjectiveStore::new(db.clone());
    assert_eq!(
        store
            .reconcile_stale_active_objectives("restart")
            .await
            .unwrap(),
        1
    );
    let closed = store.reconcile_stale_chat_turns().await.unwrap();
    let after = turns(db.clone()).await;
    let mut claims = store
        .claim_due_remediations("worker", 2, 60_000)
        .await
        .unwrap();
    assert_eq!(claims.len(), 1);
    let claim = claims.pop().unwrap();
    assert_eq!(claim.objective.id, continued.id);
    assert_eq!(claim.objective.root_turn_id.as_deref(), Some("A"));
    assert_eq!(claim.objective.status, ObjectiveStatus::WaitingSystem);
    assert_eq!(claim.failure_code, "process_restarted");
    let permit = MutationPermit {
        objective_id: claim.objective.id.clone(),
        remediation_id: claim.remediation_id.clone(),
        owner: "worker".into(),
        claim_epoch: claim.claim_epoch,
        binding_id: claim.binding_id.clone(),
        resource_generation: claim.resource_generation,
    };
    assert!(store.claim_is_current(&permit).await.unwrap());
    let (cursor, bound_root) = sqlx::query_as::<_, (String, String)>(
        "SELECT r.resume_cursor,b.resource_id
         FROM objective_remediations r
         JOIN objective_bindings b ON b.id=r.binding_id AND b.objective_id=r.objective_id
         WHERE r.id=? AND b.id=? AND b.resource_generation=?
           AND b.domain='chat' AND b.resource_kind='chat_root_turn'",
    )
    .bind(&permit.remediation_id)
    .bind(&permit.binding_id)
    .bind(permit.resource_generation)
    .fetch_one(&db)
    .await
    .unwrap();
    eprintln!(
        "045D before={before:?} after={after:?} closed={closed} current=true objective={:?} remediation={cursor} binding={bound_root}",
        claim.objective.resume_cursor,
    );
    assert_eq!(
        (
            claim.objective.resume_cursor.as_deref(),
            cursor.as_str(),
            bound_root.as_str()
        ),
        (Some("B"), "B", "B"),
    );
    assert_eq!(permit.binding_id.as_deref(), Some(binding.0.as_str()));
    assert_eq!(permit.resource_generation, Some(binding.1));
    assert_eq!(closed, 0);
    assert_eq!(after.len(), 2);
    assert_eq!(after[0], before[0]);
    assert_eq!(after[1].0, "B");
    assert!(after[1].2.is_none() && after[1].3, "B must stay live");
    db.close().await;
}

#[tokio::test]
async fn dot045d_first_turn_without_a_cursor_restarts_on_its_own_binding() {
    let (db, original) = chat("sqlite::memory:", false).await;
    assert!(original.resume_cursor.is_none());
    let store = ObjectiveStore::new(db.clone());
    store
        .reconcile_stale_active_objectives("restart")
        .await
        .unwrap();
    assert_eq!(store.reconcile_stale_chat_turns().await.unwrap(), 0);
    let mut claims = store
        .claim_due_remediations("worker", 2, 60_000)
        .await
        .unwrap();
    assert_eq!(claims.len(), 1);
    let claim = claims.pop().unwrap();
    assert_eq!(claim.objective.id, original.id);
    assert_eq!(claim.objective.resume_cursor.as_deref(), Some("A"));
    assert!(sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM objective_bindings WHERE objective_id=? AND id=?
           AND resource_generation=? AND domain='chat' AND resource_kind='chat_root_turn'
           AND resource_id='A')",
    )
    .bind(original.id)
    .bind(claim.binding_id)
    .bind(claim.resource_generation)
    .fetch_one(&db)
    .await
    .unwrap());
}

#[tokio::test]
async fn dot045d_invalid_continuation_never_grants_a_claim_to_the_closed_root() {
    for damage in [
        "UPDATE objectives SET resume_cursor='missing'",
        "UPDATE objectives SET resume_cursor=NULL",
        "UPDATE objectives SET resume_cursor='A'",
        "UPDATE chat_turn_state SET status='cancelled' WHERE root_turn_id='B'",
        "UPDATE chat_turn_state SET completed_at=2,terminal_reason='cancelled' WHERE root_turn_id='B'",
        "UPDATE chat_turn_state SET terminal_reason='tool_result_unknown' WHERE root_turn_id='B'",
        "UPDATE chat_turn_state SET objective_id=NULL WHERE root_turn_id='B'",
        "UPDATE objective_bindings SET identity_digest='invalid' WHERE resource_id='B'",
        "DELETE FROM objective_bindings WHERE resource_id='B'",
    ] {
        let (db, current) = chat("sqlite::memory:", true).await;
        assert_eq!(sqlx::query(damage).execute(&db).await.unwrap().rows_affected(), 1);
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at)
                     VALUES ('unrelated','s','assistant','another turn',3)")
            .execute(&db).await.unwrap();
        let store = ObjectiveStore::new(db.clone());
        store.reconcile_stale_active_objectives("restart").await.unwrap();
        store.reconcile_stale_chat_turns().await.unwrap();
        assert!(store.claim_due_remediations("worker", 2, 60_000).await.unwrap().is_empty(),
            "invalid cursor issued a recovery claim: {damage}");
        let stopped = store.get(&current.id).await.unwrap().unwrap();
        assert_eq!(stopped.status, ObjectiveStatus::Failed, "{damage}");
        assert_eq!(stopped.failure_code.as_deref(), Some(super::CHAT_IDENTITY_UNRECONCILABLE));
        assert!(sqlx::query_scalar::<_,bool>(
            "SELECT status='completed' AND terminal_reason='superseded_by_user_reprompt'
             FROM chat_turn_state WHERE root_turn_id='A'",
        ).fetch_one(&db).await.unwrap());
        assert!(sqlx::query_scalar::<_,bool>(
            "SELECT completion_state IS NULL FROM messages WHERE id='unrelated'",
        ).fetch_one(&db).await.unwrap());
    }
}

#[tokio::test]
async fn dot045d_restart_preserves_non_chat_resource_cursors() {
    let db = crate::storage::db::connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO objectives(id,kind,domain,task_id,delivery_run_id,resume_cursor,
             status,decision_type,requested_acceptance,created_at,updated_at)
         VALUES ('t','local_mutation','task','task-id',NULL,'other','active','continue','validated_change',1,1),
                ('d','delivery','delivery',NULL,'delivery-id','other','active','continue','delivery_receipt',2,2)",
    ).execute(&db).await.unwrap();
    let store = ObjectiveStore::new(db);
    assert_eq!(
        store
            .reconcile_stale_active_objectives("restart")
            .await
            .unwrap(),
        2
    );
    for (id, expected) in [("t", "task-id"), ("d", "delivery-id")] {
        let objective = store.get(id).await.unwrap().unwrap();
        assert_eq!(objective.status, ObjectiveStatus::WaitingSystem);
        assert_eq!(objective.resume_cursor.as_deref(), Some(expected));
    }
}

#[tokio::test]
async fn dot045d_thin_restart_never_closes_the_live_turn_from_a_legacy_cursor() {
    use crate::agent::thin_state::{self, ThinState};
    for (case, cursor) in [
        ("valid", Some("B")),
        ("orphan", Some("missing")),
        ("absent", None),
        ("retired", None),
    ] {
        let (db, current) = chat_mode("sqlite::memory:", true, "thin").await;
        let running = ThinState::running();
        thin_state::save(&db, "s", &running).await.unwrap();
        if case != "valid" {
            sqlx::query("UPDATE objectives SET resume_cursor=?, status=? WHERE id=?")
                .bind(cursor)
                .bind(if case == "retired" {
                    "legacy_orphan"
                } else {
                    "active"
                })
                .bind(&current.id)
                .execute(&db)
                .await
                .unwrap();
        }
        let store = ObjectiveStore::new(db.clone());
        let before = store.get(&current.id).await.unwrap().unwrap();
        store
            .reconcile_stale_active_objectives("restart")
            .await
            .unwrap();
        let after = store.get(&current.id).await.unwrap().unwrap();
        assert_eq!(after.status, before.status, "{case}");
        assert_eq!(after.revision, before.revision, "{case}");
        assert_eq!(after.resume_cursor, before.resume_cursor, "{case}");
        assert!(after.failure_code.is_none() && after.remediation_id.is_none());
        assert_eq!(
            store.reconcile_stale_chat_turns().await.unwrap(),
            0,
            "{case}"
        );
        assert!(
            sqlx::query_scalar::<_, bool>(
                "SELECT status='active' AND completed_at IS NULL AND terminal_reason IS NULL
             FROM chat_turn_state WHERE root_turn_id='B'",
            )
            .fetch_one(&db)
            .await
            .unwrap(),
            "{case}"
        );
        assert_eq!(thin_state::load(&db, "s").await.unwrap(), Some(running));
    }
}

#[tokio::test]
async fn dot045d_chat_domain_with_task_or_delivery_uses_its_existing_restart_path() {
    for (task, delivery) in [(Some("task-id"), None), (None, Some("delivery-id"))] {
        let (db, current) = chat("sqlite::memory:", false).await;
        sqlx::query(
            "UPDATE objectives SET task_id=?, delivery_run_id=?, resume_cursor='other' WHERE id=?",
        )
        .bind(task)
        .bind(delivery)
        .bind(&current.id)
        .execute(&db)
        .await
        .unwrap();
        let store = ObjectiveStore::new(db);
        store
            .reconcile_stale_active_objectives("restart")
            .await
            .unwrap();
        let claim = store
            .claim_due_remediations("worker", 1, 60_000)
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(claim.objective.id, current.id);
        assert_eq!(claim.domain, super::RecoveryDomain::Chat);
        assert_eq!(claim.objective.task_id.as_deref(), task);
        assert_eq!(claim.objective.delivery_run_id.as_deref(), delivery);
        assert_eq!(claim.objective.resume_cursor.as_deref(), Some("A"));
    }
}

// Delivery and Live are acceptance goals before they have a delivery run.
// Use the real admission transaction: it keeps the stronger goal even when
// the follow-up revokes the session's delivery grant.
async fn restart_before_delivery_run(kind: ObjectiveKind, revoke: bool) {
    use crate::commands::chat::admit_headless_chat_turn;

    let db = crate::storage::db::connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode)
         VALUES ('s','synthetic','/synthetic','test',1,1,'legacy')",
    )
    .execute(&db)
    .await
    .unwrap();
    crate::agent::set_session_delivery_authorized(&db, "s", true).await;
    let store = ObjectiveStore::new(db.clone());
    let first = if kind == ObjectiveKind::Live {
        "修复测试失败，本任务要求真机验收"
    } else {
        "修复测试失败"
    };
    let follow_up = if revoke {
        "取消交付，先别发布。"
    } else {
        "继续修复。"
    };
    let mut turns = Vec::new();
    for content in [first, follow_up] {
        let turn = admit_headless_chat_turn(&db, "s", content).await.unwrap();
        assert_eq!(turn.objective.kind, kind);
        assert_eq!(turn.objective.domain, super::RecoveryDomain::Chat);
        assert!(turn.objective.delivery_run_id.is_none() && turn.objective.task_id.is_none());
        // Simulate only the vanished executor, keeping the original bindings.
        sqlx::query("UPDATE chat_run_controls SET created_process_instance='2147483647:fixture' WHERE root_turn_id=?")
            .bind(&turn.root_turn_id).execute(&db).await.unwrap();
        assert_eq!(
            store
                .reconcile_stale_chat_run_controls("restart")
                .await
                .unwrap(),
            1
        );
        turns.push(turn);
    }
    let (a, b) = (&turns[0], &turns[1]);
    assert_eq!(a.objective.id, b.objective.id);
    assert_eq!(b.objective.resume_cursor.as_ref(), Some(&b.root_turn_id));
    let grant = || {
        sqlx::query_as::<_, (bool, i64)>(
            "SELECT delivery_authorized,delivery_auth_epoch FROM sessions WHERE id='s'",
        )
        .fetch_one(&db)
    };
    let before = grant().await.unwrap();
    assert_eq!(before.0, !revoke);
    assert_eq!(
        store
            .reconcile_stale_active_objectives("restart")
            .await
            .unwrap(),
        1
    );
    let closed = store.reconcile_stale_chat_turns().await.unwrap();
    let mut claims = store
        .claim_due_remediations("worker", 2, 60_000)
        .await
        .unwrap();
    assert_eq!(claims.len(), 1);
    let claim = claims.pop().unwrap();
    assert_eq!(claim.domain, super::RecoveryDomain::Chat);
    assert_eq!(claim.objective.id, b.objective.id);
    assert_eq!(claim.objective.root_turn_id.as_ref(), Some(&a.root_turn_id));
    assert_eq!(grant().await.unwrap(), before);
    let (cursor, binding, live) = sqlx::query_as::<_, (String, String, bool)>(
        "SELECT r.resume_cursor,b.resource_id,t.completed_at IS NULL AND t.terminal_reason IS NULL
         FROM objective_remediations r JOIN objective_bindings b ON r.binding_id=b.id
         JOIN chat_turn_state t ON t.objective_id=r.objective_id AND t.root_turn_id=?
         WHERE r.id=? AND b.id=? AND b.resource_generation=? AND b.resource_kind='chat_root_turn'",
    )
    .bind(&b.root_turn_id)
    .bind(claim.remediation_id)
    .bind(claim.binding_id)
    .bind(claim.resource_generation)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(
        (
            closed,
            live,
            cursor == b.root_turn_id,
            binding == b.root_turn_id,
            claim.objective.resume_cursor.as_ref() == Some(&b.root_turn_id)
        ),
        (0, true, true, true, true),
        "{kind:?} revoked={revoke}: cursor_on_A={} binding_on_A={}",
        cursor == a.root_turn_id,
        binding == a.root_turn_id,
    );
}

#[tokio::test]
async fn dot045d_pre_run_delivery_keeps_the_chat_turn() {
    restart_before_delivery_run(ObjectiveKind::Delivery, false).await;
}

#[tokio::test]
async fn dot045d_pre_run_live_keeps_the_chat_turn() {
    restart_before_delivery_run(ObjectiveKind::Live, false).await;
}

#[tokio::test]
async fn dot045d_pre_run_revocation_stays_on_the_new_chat_turn() {
    restart_before_delivery_run(ObjectiveKind::Delivery, true).await;
}
