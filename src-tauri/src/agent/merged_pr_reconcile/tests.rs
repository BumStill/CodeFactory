use super::*;

#[tokio::test]
async fn m335_ended_delivery_terminal_evidence_only() {
    for case in ["merged", "closed", "leased", "running", "unknown"] {
        let db = crate::storage::db::connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::raw_sql("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at) VALUES('s','test','/repo','test',1,1); INSERT INTO objectives(id,kind,session_id,status,decision_type,domain,requested_acceptance,created_at,updated_at) VALUES('o','delivery','s','active','continue','delivery','merged',1,1); INSERT INTO thin_session_state(session_id,state,updated_at) VALUES('s','ended',1); INSERT INTO execution_workspaces(id,objective_id,repo_identity,repo_root,git_common_dir,worktree_path,branch_name,base_ref,base_sha,state,created_at,updated_at) VALUES('w','o','repo','/repo','git','work','topic','main','abc','active',1,1)").execute(&db).await.unwrap();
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
            "closed" => Some((12, false)),
            _ => Some((12, true)),
        };
        settle(&db, &c, evidence).await.unwrap();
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
