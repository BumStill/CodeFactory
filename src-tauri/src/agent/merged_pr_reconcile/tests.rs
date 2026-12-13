use super::*;

fn pr(merged: bool) -> Option<Evidence> {
    Some(Evidence {
        number: 12,
        merged,
        head: "abc123".into(),
    })
}

async fn fixture(url: &str) -> SqlitePool {
    let db = crate::storage::db::connect(url).await.unwrap();
    sqlx::raw_sql("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at) VALUES('s','test','/repo','test',1,1); INSERT INTO objectives(id,kind,session_id,status,decision_type,domain,requested_acceptance,created_at,updated_at) VALUES('o','delivery','s','active','continue','delivery','merged',1,1); INSERT INTO thin_session_state(session_id,state,updated_at) VALUES('s','ended',1); INSERT INTO execution_workspaces(id,objective_id,repo_identity,repo_root,git_common_dir,worktree_path,branch_name,base_ref,base_sha,state,created_at,updated_at) VALUES('w','o','repo','/repo','git','work','topic','main','abc','active',1,1)").execute(&db).await.unwrap();
    db
}

#[tokio::test]
async fn m335_merge_is_not_release_or_live_even_after_restart() {
    for target in [
        "release",
        "live_verification",
        "through_release",
        "delivery_receipt",
        "unknown",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}", dir.path().join("ended.db").display());
        let db = fixture(&url).await;
        sqlx::query("UPDATE objectives SET requested_acceptance=?,status='waiting_system',decision_type='waiting',head_sha='abc123',next_observation_at=12345")
            .bind(target).execute(&db).await.unwrap();
        let c = candidates(&db, "").await.unwrap().pop().unwrap();
        settle(&db, &c, pr(true)).await.unwrap();
        settle(&db, &c, pr(true)).await.unwrap();
        db.close().await;
        let db = crate::storage::db::connect(&url).await.unwrap();
        assert!(candidates(&db, "").await.unwrap().is_empty());
        settle(&db, &c, pr(true)).await.unwrap();
        let row: (String, String, Option<String>, Option<i64>, Option<i64>, String) = sqlx::query_as(
            "SELECT status,decision_type,reached_acceptance,completed_at,next_observation_at,state FROM objectives,execution_workspaces"
        ).fetch_one(&db).await.unwrap();
        assert_eq!(
            row,
            (
                "waiting_system".into(),
                "waiting".into(),
                None,
                None,
                Some(12345),
                "active".into()
            ),
            "{target}"
        );
        let events: (i64, i64) = sqlx::query_as(
            "SELECT count(*),count(*) FILTER(WHERE event_type='pr_merged' AND json_extract(detail_json,'$.pr_number')=12 AND json_extract(detail_json,'$.head_sha')='abc123') FROM objective_events"
        ).fetch_one(&db).await.unwrap();
        assert_eq!(events, (1, 1), "{target}");
        db.close().await;
    }
}

#[tokio::test]
async fn m335_recheck_target_and_head_before_accepting_legacy_ref() {
    let db = fixture("sqlite::memory:").await;
    sqlx::raw_sql("DELETE FROM execution_workspaces; INSERT INTO thin_delivery_refs VALUES('s','topic',12,'through_merge'); UPDATE objectives SET head_sha='abc123'").execute(&db).await.unwrap();
    let stale = candidates(&db, "").await.unwrap().pop().unwrap();
    sqlx::query("UPDATE thin_delivery_refs SET ceiling='ThroughRelease'")
        .execute(&db)
        .await
        .unwrap();
    settle(&db, &stale, pr(true)).await.unwrap();
    let current = candidates(&db, "").await.unwrap().pop().unwrap();
    let mut wrong = pr(true).unwrap();
    wrong.head = "different".into();
    settle(&db, &current, Some(wrong)).await.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM objective_events")
            .fetch_one(&db)
            .await
            .unwrap(),
        0
    );
    settle(&db, &current, pr(true)).await.unwrap();
    assert!(candidates(&db, "").await.unwrap().is_empty());
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT status FROM objectives")
            .fetch_one(&db)
            .await
            .unwrap(),
        "active"
    );
    sqlx::query("UPDATE objectives SET head_sha='new'")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(candidates(&db, "").await.unwrap().len(), 1);
}

#[tokio::test]
async fn m335_merged_once_across_restart_and_terminal_history_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}", dir.path().join("merged.db").display());
    let db = fixture(&url).await;
    sqlx::query("UPDATE objectives SET head_sha='abc123'")
        .execute(&db)
        .await
        .unwrap();
    let c = candidates(&db, "").await.unwrap().pop().unwrap();
    settle(&db, &c, pr(true)).await.unwrap();
    db.close().await;
    let db = crate::storage::db::connect(&url).await.unwrap();
    assert!(candidates(&db, "").await.unwrap().is_empty());
    settle(&db, &c, pr(true)).await.unwrap();
    let row: (String,i64,String,i64) = sqlx::query_as("SELECT status,revision,state,(SELECT count(*) FROM objective_events WHERE event_type='acceptance_confirmed') FROM objectives,execution_workspaces").fetch_one(&db).await.unwrap();
    assert_eq!(row, ("completed".into(), 2, "cleanup_pending".into(), 1));
    db.close().await;
}

#[tokio::test]
async fn m335_ended_delivery_terminal_evidence_only() {
    for case in ["merged", "closed", "leased", "running", "unknown"] {
        let db = fixture("sqlite::memory:").await;
        let c = candidates(&db, "").await.unwrap().pop().unwrap();
        // These races occur after candidate selection but before committing remote evidence.
        if case == "leased" {
            sqlx::query(
                "UPDATE objectives SET lease_owner='worker',lease_expires_at=9999999999999",
            )
            .execute(&db)
            .await
            .unwrap();
        }
        if case == "running" {
            sqlx::query("UPDATE thin_session_state SET state='running'")
                .execute(&db)
                .await
                .unwrap();
        }
        let evidence = match case {
            "unknown" => None,
            "closed" => pr(false),
            _ => pr(true),
        };
        settle(&db, &c, evidence.clone()).await.unwrap();
        settle(&db, &c, evidence).await.unwrap();
        let row:(String,Option<String>,String,i64,i64)=sqlx::query_as("SELECT status,reached_acceptance,state,(SELECT count(*) FROM objective_events WHERE event_type='status_transition'),(SELECT count(*) FROM objective_events WHERE event_type='acceptance_confirmed' AND json_extract(detail_json,'$.source')='merged_pr_reconcile' AND json_extract(detail_json,'$.pr_number')=12) FROM objectives,execution_workspaces").fetch_one(&db).await.unwrap();
        match case {
            "merged" => assert_eq!(
                row,
                (
                    "completed".into(),
                    Some("merged".into()),
                    "cleanup_pending".into(),
                    1,
                    1
                )
            ),
            "closed" => assert_eq!(row, ("failed".into(), None, "cleanup_pending".into(), 1, 0)),
            _ => assert_eq!(row, ("active".into(), None, "active".into(), 0, 0)),
        }
    }
}
