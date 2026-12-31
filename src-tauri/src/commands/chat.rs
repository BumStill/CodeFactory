// SPDX-License-Identifier: Apache-2.0
use chrono::Utc;
use sha2::{Digest, Sha256};
use sqlx::Row;
use tauri::{AppHandle, Emitter, Manager, State};
use uuid::Uuid;

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use crate::agent::failover::{RouteCandidate, RouteCandidatePlan};
use crate::agent::AgentLoop;
use crate::config::settings::Settings;
use crate::errors::AppError;
use crate::mcp::McpManager;
use crate::openrouter::types::StreamEvent;
use crate::session_title::{
    apply_local_title_fallback, is_low_information, spawn_title_generation,
    TITLE_SOURCE_PLACEHOLDER,
};
use crate::AppState;

#[tauri::command]
pub async fn get_session_execution_workspace(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<Option<crate::agent::execution_workspace::ExecutionWorkspaceView>, AppError> {
    let db = state.db.read().await.clone();
    crate::agent::execution_workspace::latest_for_session(&db, &session_id)
        .await
        .map_err(|error| AppError::Other(error.to_string()))
}

fn emit_execution_workspace(
    app: &AppHandle,
    session_id: &str,
    workspace: &crate::agent::execution_workspace::ExecutionWorkspace,
) {
    app.emit(
        &format!("execution_workspace:{session_id}"),
        workspace.view(),
    )
    .ok();
}

#[path = "chat_attachment_staging.rs"]
pub(crate) mod attachment_staging;

async fn stage_chat_documents(
    mut history: Vec<crate::storage::Message>,
    source_cwd: &str,
    execution_cwd: &std::path::Path,
    capability: crate::agent::TurnCapability,
    handoff: attachment_staging::Handoff<'_>,
) -> Result<Vec<crate::storage::Message>, AppError> {
    // First admission never copies in review mode. A later read-only
    // correction still needs the verified, read-only rendering of prior
    // documents. Entry::Resume cannot stage a missing copy.
    if capability.is_read_only()
        && handoff.entry == turn_directory::Entry::FirstAdmission {
        return Ok(history);
    }
    let source = PathBuf::from(source_cwd);
    if source == execution_cwd || !history.iter().any(|message| {
        message.role == "user" && attachment_staging::has_document_records(&message.content)
    }) {
        return Ok(history);
    }
    let root = history.iter().position(|m| m.id == handoff.turn.root && m.role == "user")
        .ok_or_else(|| AppError::Other(attachment_staging::UNVERIFIED.into()))?;
    for (i, message) in history.iter_mut().enumerate() {
        if message.role == "user" && attachment_staging::has_document_records(&message.content) {
            message.content = handoff.stage(message, &source, execution_cwd, i < root).await
                .map_err(|_| AppError::Other(attachment_staging::UNVERIFIED.into()))?;
        }
    }
    Ok(history)
}

#[cfg(test)]
pub(crate) async fn check_legacy_resume_fixture(
    db: &sqlx::SqlitePool, objective: &str, src: &std::path::Path, work: &std::path::Path,
) -> Result<String, AppError> {
    use crate::agent::TurnCapability::{Deliver, Implement};
    let mut history = crate::storage::load_agent_history(db, "s").await?;
    let turn = turn_directory::Turn { session: "s", root: "turn", objective };
    let limit = restore_legacy_document_limits(db, "s", "turn", &mut history, Deliver).await?;
    assert_eq!(limit, Implement);
    let history = stage_chat_documents(history, src.to_str().unwrap(), work, limit,
        attachment_staging::Handoff { db, turn, run: "next", entry: turn_directory::Entry::Resume, outputs: None }
    ).await?;
    Ok(history.last().unwrap().content.clone())
}

const REVIEW_UNVERIFIED: &str = "复查目标不可验证，未改用主目录。";

#[tokio::test]
async fn dot010r_unisolated_review_does_not_create_an_attachment_copy() {
    use crate::agent::TurnCapability::ReviewOnly;
    use turn_directory::Entry;
    let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
    let src = tempfile::tempdir().unwrap();
    let path = src.path().join(".codefactory/attachments/a file.txt");
    let line = format!("- [a](<file://{0}>) (0.1 KB) — 本地路径: {0}", path.display());
    assert!(attachment_staging::has_document_records(&line));
    sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at)
                 VALUES ('s','fixture',?,'fixture',1,1)").bind(src.path().to_str().unwrap()).execute(&db).await.unwrap();
    sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('turn','s','user',?,2)")
        .bind(&line).execute(&db).await.unwrap();
    let turn = turn_directory::Turn { session: "s", root: "turn", objective: "review" };
    for entry in [Entry::FirstAdmission, Entry::Resume] {
        let history = crate::storage::load_agent_history(&db, "s").await.unwrap();
        let result = stage_chat_documents(history, src.path().to_str().unwrap(), src.path(), ReviewOnly,
            attachment_staging::Handoff { db: &db, turn, run: "r", entry, outputs: None }).await.unwrap();
        assert_eq!(result.last().unwrap().content, line);
    }
    assert_eq!(std::fs::read_dir(src.path()).unwrap().count(), 0);
}

#[cfg(test)]
pub(crate) async fn check_mixed_resume_fixture(
    db: &sqlx::SqlitePool, objective: &str, src: &std::path::Path, work: &std::path::Path,
    thin: bool, review: bool,
) -> Result<String, AppError> {
    use crate::agent::TurnCapability::{Deliver, Implement, ReviewOnly};
    let mut history = crate::storage::load_agent_history(db, "s").await?;
    let turn = turn_directory::Turn { session: "s", root: "turn", objective };
    let limit = if thin {
        let mut conn = db.acquire().await?;
        assert!(restart_still_current(&mut conn, "s", "turn").await?);
        drop(conn);
        let contract = thin_resume_contract(db, "s", "turn", "Make a local change", &mut history, Deliver)
            .await?.expect("interrupted thin turn");
        assert!(contract.grants.explicit_read_only);
        contract.capability
    } else {
        restore_legacy_document_limits(db, "s", "turn", &mut history, Implement).await?
    };
    assert_eq!(limit, if review { ReviewOnly } else { Implement });
    let effective = if review {
        turn.resolve_chat_execution_cwd(|| panic!("must not allocate"), db, src.to_str().unwrap(),
            limit, false, turn_directory::Entry::Resume).await?
    } else { work.to_owned() };
    assert_eq!(effective, work);
    let outputs = crate::agent::thin_restart::restart_file_proofs(db, "s", "turn", "next", &effective)
        .await?.expect("valid restart");
    let history = stage_chat_documents(history, src.to_str().unwrap(), &effective, limit,
        attachment_staging::Handoff { db, turn, run: "next", entry: turn_directory::Entry::Resume,
            outputs: thin.then_some(&outputs) }
    ).await?;
    let root = history.iter().rev().find(|m| m.role == "user" && m.completion_state.is_none()).unwrap();
    assert_eq!(root.id, "turn", "plain steer became the root");
    Ok(history[history.len()-2].content.clone())
}

#[cfg(test)]
pub(crate) async fn check_legacy_stop_fixture(db: &sqlx::SqlitePool, id: &str) -> bool {
    let objective = crate::agent::objective::ObjectiveStore::new(db.clone()).get(id).await.unwrap().unwrap();
    let error = ChatFailure { text: attachment_staging::UNVERIFIED.into(), dispatch: false };
    assert!(!error.committed_legacy_steer_stop(db, "other", &objective).await.unwrap());
    error.committed_legacy_steer_stop(db, "turn", &objective).await.unwrap()
}

pub(crate) mod archive_resume_smoke;

#[cfg(not(test))]
pub(crate) mod restart_smoke;

// CF-DOT-048-D. A path is not proof that the same project survived a restart.
// Store opaque fingerprints with the original user turn. A new turn may reuse
// the path, but a continuation must never replace an existing binding.
pub(crate) mod turn_directory {
    use super::{AppError, AppHandle, Digest, PathBuf, Sha256, Utc};
    use crate::agent::TurnCapability;
    use sqlx::SqlitePool;
    use std::path::Path;

    #[derive(Clone, Copy)]
    pub(super) struct Turn<'a> {
        pub session: &'a str,
        pub root: &'a str,
        pub objective: &'a str,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum Entry {
        FirstAdmission,
        Resume,
    }

    #[derive(serde::Serialize, serde::Deserialize, PartialEq)]
    pub(super) struct Binding {
        pub(super) objective: String,
        pub(super) source: String,
        pub(super) execution: String,
    }

    pub(super) const CONFLICT: &str = "无法确认原工作目录，已停止本轮执行";

    fn conflict() -> AppError {
        AppError::Other(CONFLICT.into())
    }

    pub(crate) fn identity(path: &Path) -> Result<String, AppError> {
        identity_at(path, &path.canonicalize().map_err(|_| conflict())?)
    }

    // The fingerprint of a private, verified restore after its same-volume move.
    pub(crate) fn identity_at(path: &Path, destination: &Path) -> Result<String, AppError> {
        use cap_fs_ext::MetadataExt;
        let dir = cap_std::fs::Dir::open_ambient_dir(path, cap_std::ambient_authority())
            .map_err(|_| conflict())?;
        // Use handle metadata on both platforms. Neither mtime nor directory
        // contents are stable as tools write their outputs.
        let meta = dir.dir_metadata().map_err(|_| conflict())?;
        let mut hash = Sha256::new();
        hash.update(meta.dev().to_le_bytes());
        hash.update(meta.ino().to_le_bytes());
        if let Some(birth) = meta
            .created()
            .ok()
            .and_then(|t| t.into_std().duration_since(std::time::UNIX_EPOCH).ok())
        {
            hash.update(birth.as_nanos().to_le_bytes());
        }
        hash.update(destination.as_os_str().as_encoded_bytes());
        Ok(format!("{:x}", hash.finalize()))
    }

    pub(super) async fn load(db: &SqlitePool, session: &str, root: &str) -> Result<Option<Binding>, AppError> {
        let row = sqlx::query_as::<_, (String, String, String)>(
            "SELECT session_id,kind,content FROM gate_events WHERE id=?",
        )
        .bind(format!("turn-directory:{root}"))
        .fetch_optional(db)
        .await?;
        let Some((owner, kind, data)) = row else {
            return Ok(None);
        };
        if owner != session || kind != "turn_directory" {
            return Err(conflict());
        }
        serde_json::from_str(&data)
            .map(Some)
            .map_err(|_| conflict())
    }

    impl Turn<'_> {
        // A failed directory check during tool dispatch cannot be repaired
        // by retrying the model. Settle both projections under the same lock.
        pub(super) async fn stop_dispatch(self, db: &SqlitePool) -> Result<(), AppError> {
            self.stop_conflict(db, None, CONFLICT).await
        }

        pub(super) async fn stop_conflict(
            self, db: &SqlitePool, wake: Option<&crate::ChatRunControl>, reason: &str,
        ) -> Result<(), AppError> {
            crate::agent::thin_state::ensure(db).await?;
            if wake.is_some() {
                crate::agent::usage_windows::model_wait::ensure(db).await?;
            }
            let mut tx = crate::storage::db::begin_write(db).await?;
            let live: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM chat_turn_state t
                   JOIN chat_run_controls r ON r.session_id=t.session_id AND r.root_turn_id=t.root_turn_id
                   WHERE t.session_id=? AND t.root_turn_id=? AND t.objective_id=? AND t.objective_id=r.objective_id
                     AND r.status='active' AND r.cancel_requested_at IS NULL
                     AND (?4 IS NULL OR (r.run_instance_id=?4 AND r.settled_at IS NULL AND t.terminal_reason IS NULL
                       AND EXISTS (SELECT 1 FROM objectives o WHERE o.id=r.objective_id AND o.session_id=r.session_id
                                   AND o.revision=r.objective_revision AND o.status IN ('active','waiting_system'))))
                     AND t.completed_at IS NULL AND t.terminal_revision IS NULL AND t.visible_final_message_id IS NULL
                     AND NOT EXISTS (SELECT 1 FROM chat_turn_state n WHERE n.session_id=t.session_id AND n.rowid>t.rowid)
                     AND NOT EXISTS (SELECT 1 FROM chat_session_cancel_intents c WHERE c.session_id=t.session_id AND c.status='requested'))",
            ).bind(self.session).bind(self.root).bind(self.objective)
                .bind(wake.map(|c| c.run_instance_id.as_str())).fetch_one(&mut *tx).await?;
            if live {
                if let Some(control) = wake {
                    // Waits are session-scoped. Only retire a due wake owned
                    // by this exact run and latest waiting turn, in the stop transaction.
                    let retired = sqlx::query(
                        "DELETE FROM model_availability_waits WHERE session_id=?1
                           AND (resume_at_ms IS NULL OR resume_at_ms<=?2)
                           AND EXISTS (SELECT 1 FROM chat_turn_state t JOIN thin_session_state s USING(session_id)
                             WHERE t.session_id=?1 AND t.root_turn_id=?3 AND t.recent_activity_kind='thin_waiting_wake'
                               AND s.state='waiting_wake' AND s.wake_source='model-availability')"
                    ).bind(self.session).bind(Utc::now().timestamp_millis()).bind(self.root)
                        .execute(&mut *tx).await?.rows_affected();
                    // The live run above can be resuming a closed approval
                    // channel. Its turn still says waiting even though it owns
                    // a running session. Never consume an older model wait or
                    // overwrite a renewed wake. An interrupted first setup may
                    // have neither a session projection nor a model wait yet.
                    if retired == 0 && !sqlx::query_scalar::<_, bool>(
                        "SELECT EXISTS(SELECT 1 FROM thin_session_state
                           WHERE session_id=?1 AND state='running' AND wake_source IS NULL)
                         OR (NOT EXISTS(SELECT 1 FROM thin_session_state WHERE session_id=?1)
                             AND NOT EXISTS(SELECT 1 FROM model_availability_waits WHERE session_id=?1))"
                    ).bind(self.session).fetch_one(&mut *tx).await? {
                        return Ok(());
                    }
                    if !super::owns_restart(self.session, control) {
                        return Ok(());
                    }
                }
                crate::agent::thin_state::stop_interrupted_restart(
                    db, tx, self.session, self.root, reason,
                ).await?;
            }
            Ok(())
        }

        // An existing turn alone is never authority to reopen an archive.
        // Only the admitted retry passes the live run and its mutation permit.
        pub(super) async fn prepare_claimed_workspace(
            self, db: &SqlitePool, source: &Path, capability: TurnCapability,
            run: &crate::ChatRunControl, permit: &codefactory_agent_loop::tool::MutationPermit,
            container: impl FnOnce() -> anyhow::Result<PathBuf>,
        ) -> Result<Option<PathBuf>, AppError> {
            if !matches!(capability, TurnCapability::Implement | TurnCapability::Deliver) { return Ok(None); }
            if permit.objective_id != self.objective { return Err(conflict()); }
            let recovery = crate::agent::execution_workspace::reopen::Resume {
                session: self.session, root: self.root, source, run, permit,
            };
            recovery.if_closed(db, container).await.map_err(|error| {
                tracing::warn!(%error, "managed checkout could not be recovered");
                conflict()
            })
        }

        pub(super) async fn resolve_chat_execution_cwd<'a>(
            self,
            app: impl FnOnce() -> &'a AppHandle,
            db: &SqlitePool,
            path: &str,
            capability: TurnCapability,
            router_session: bool,
            entry: Entry,
        ) -> Result<PathBuf, AppError> {
            // A router session may own a development objective. Resume the
            // admitted kind even if the router now has different pending work.
            let router_chat = router_session && sqlx::query_scalar::<_, bool>(
                "SELECT kind='informational' FROM objectives WHERE id=? AND session_id=?",
            )
            .bind(self.objective)
            .bind(self.session)
            .fetch_one(db)
            .await?;
            let source = identity(Path::new(path))?;
            let previous = load(db, self.session, self.root).await?;
            if let Some(old) = &previous {
                if old.source != source || old.objective != self.objective {
                    return Err(conflict());
                }
                // attach_existing may restore a branch or rebuild the checkout.
                // Check the recorded target before allowing either operation.
                let managed: Option<String> = sqlx::query_scalar(
                    "SELECT worktree_path FROM execution_workspaces WHERE objective_id=? AND session_id=?",
                ).bind(self.objective).bind(self.session).fetch_optional(db).await?;
                if let Some(work) = managed {
                    if router_chat || identity(Path::new(&work))? != old.execution {
                        return Err(conflict());
                    }
                } else if old.execution != source
                    || (!router_chat
                        && !capability.is_read_only()
                        && crate::agent::execution_workspace::is_git_repository(Path::new(path)))
                {
                    return Err(conflict());
                }
            } else {
                // An earlier process may have stopped before its first tool.
                // Only initial admission can bind an unverified path. A legacy
                // read-only review may still use its independently checked tree.
                if entry == Entry::Resume && (router_chat || !capability.is_read_only()) {
                    return Err(conflict());
                }
                let fresh: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM messages root
                       WHERE root.id=? AND root.session_id=? AND root.role='user'
                         AND NOT EXISTS(SELECT 1 FROM messages m JOIN tool_calls k ON k.message_id=m.id
                           WHERE m.session_id=root.session_id AND m.rowid>root.rowid))",
                ).bind(self.root).bind(self.session).fetch_one(db).await?;
                if !fresh {
                    return Err(conflict());
                }
            }
            let cwd = if router_chat {
                PathBuf::from(path)
            } else {
                super::resolve_chat_execution_cwd(
                    app,
                    db,
                    self.objective,
                    self.session,
                    path,
                    capability,
                )
                .await?
            };
            if identity(Path::new(path))? != source {
                return Err(conflict());
            }
            let current = Binding {
                objective: self.objective.to_owned(),
                source,
                execution: identity(&cwd)?,
            };
            if previous.is_none() {
                // review_current_workspace returns the source itself if no
                // workspace was registered. That fallback cannot prove identity.
                if entry == Entry::Resume && current.execution == current.source {
                    return Err(conflict());
                }
                sqlx::query(
                    "INSERT INTO gate_events(id,session_id,kind,content,created_at)
                     VALUES (?,?,'turn_directory',?,?) ON CONFLICT(id) DO NOTHING",
                )
                .bind(format!("turn-directory:{}", self.root))
                .bind(self.session)
                .bind(serde_json::to_string(&current)?)
                .bind(Utc::now().timestamp_millis())
                .execute(db)
                .await?;
            }
            if load(db, self.session, self.root).await?.as_ref() != Some(&current) {
                return Err(conflict());
            }
            Ok(cwd)
        }
    }

    pub(crate) async fn check_tool(
        db: &SqlitePool,
        session: &str,
        root: &str,
        cwd: &Path,
    ) -> Result<(), AppError> {
        if let Some(binding) = load(db, session, root).await? {
            if identity(cwd)? != binding.execution {
                return Err(conflict());
            }
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::fs;

        async fn fixture(db: &sqlx::SqlitePool, path: &Path) {
            sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at) VALUES ('s','test',?,'test',1,1)")
                .bind(path.to_str().unwrap()).execute(db).await.unwrap();
            sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('r','s','user','export',1)")
                .execute(db).await.unwrap();
        }

        #[tokio::test]
        async fn dot048d_reopen_never_writes_into_a_same_name_replacement() {
            let tmp = tempfile::tempdir().unwrap();
            let source = tmp.path().join("project");
            let moved = tmp.path().join("original");
            fs::create_dir(&source).unwrap();
            let url = format!("sqlite:{}", tmp.path().join("state.db").display());
            let db = crate::storage::db::connect(&url).await.unwrap();
            fixture(&db, &source).await;
            let turn = Turn {
                session: "s",
                root: "r",
                objective: "obj",
            };
            let path = source.to_str().unwrap();
            let run = |db, entry| {
                turn.resolve_chat_execution_cwd(
                    || panic!("must reject a replacement before allocating a workspace"),
                    db,
                    path,
                    crate::agent::TurnCapability::Implement,
                    false,
                    entry,
                )
            };
            assert_eq!(run(&db, Entry::FirstAdmission).await.unwrap(), source);
            fs::write(source.join("work.txt"), "unfinished").unwrap();
            db.close().await;
            let db = crate::storage::db::connect(&url).await.unwrap();
            assert!(run(&db, Entry::Resume).await.is_ok());
            fs::rename(&source, &moved).unwrap();
            assert!(run(&db, Entry::Resume).await.is_err());
            fs::create_dir(&source).unwrap();
            fs::write(source.join("work.txt"), "unfinished").unwrap();
            assert!(run(&db, Entry::Resume).await.is_err());
            assert!(check_tool(&db, "s", "r", &source).await.is_err());
            sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('new','s','user','fresh',3)").execute(&db).await.unwrap();
            let fresh = Turn {
                root: "new",
                ..turn
            };
            fresh
                .resolve_chat_execution_cwd(
                    || panic!(),
                    &db,
                    path,
                    crate::agent::TurnCapability::Implement,
                    false,
                    Entry::FirstAdmission,
                )
                .await
                .unwrap();
            assert!(check_tool(&db, "s", "new", &source).await.is_ok());
            fs::rename(&source, tmp.path().join("other")).unwrap();
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(tmp.path().join("other"), &source).unwrap();
                assert!(run(&db, Entry::Resume).await.is_err());
                fs::remove_file(&source).unwrap();
            }
            fs::rename(&moved, &source).unwrap();
            assert!(run(&db, Entry::Resume).await.is_ok());
            assert!(check_tool(&db, "s", "r", &source).await.is_ok());
            assert!(check_tool(&db, "s", "new", &source).await.is_err());
            assert!(check_tool(&db, "another", "r", &source).await.is_err());
            let wrong = Turn {
                objective: "other",
                ..turn
            };
            assert!(wrong
                .resolve_chat_execution_cwd(
                    || panic!(),
                    &db,
                    path,
                    crate::agent::TurnCapability::Implement,
                    false,
                    Entry::Resume,
                )
                .await
                .is_err());
        }

        fn git(cwd: &Path, args: &[&str]) -> String {
            use crate::util::no_window::NoWindow;
            let output = std::process::Command::new("git")
                .no_window()
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .current_dir(cwd)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{:?}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        }

        include!("tests/archive_resume.rs");

        include!("tests/stopped_round.rs");

        #[tokio::test]
        async fn dot045d_keep_workspace_until_recovery_settles() {
            for mode in [
                "transport",
                "thin",
                "current",
                "replaced",
                "cancelled",
                "superseded",
            ] {
                Box::pin(archive_resume_case(mode)).await;
            }
        }

        #[tokio::test]
        async fn dot045d_parked_ci_wait_survives_without_a_retry_row() {
            Box::pin(archive_resume_case("ci")).await;
            Box::pin(archive_resume_case("ci-next")).await;
        }

        #[tokio::test]
        async fn dot045d_rejected_closeout_never_deletes_a_live_directory() {
            Box::pin(archive_resume_case("reject-close")).await;
        }

        async fn archive_resume_case(mode: &str) {
            use crate::agent::execution_workspace::{
                allocate_or_attach, run_cleanup_pass, ExecutionWorkspaceRequest,
            };
            use crate::agent::objective::{
                DecisionRouter, ObjectiveKind, ObjectiveStore, RecoveryDomain, RouteSignal,
            };
            use crate::agent::{failover::ModelUnavailable, thin_state};
            let tmp = tempfile::tempdir().unwrap();
            let repo = tmp.path().join("src");
            fs::create_dir(&repo).unwrap();
            git(&repo, &["init", "-b", "main"]);
            git(&repo, &["commit", "--allow-empty", "-m", "test"]);
            let url = format!(
                "sqlite://{}?mode=rwc",
                tmp.path().join("synthetic.db").display()
            );
            let db = crate::storage::db::connect(&url).await.unwrap();
            fixture(&db, &repo).await;

            sqlx::query("UPDATE sessions SET delivery_mode=? WHERE id='s'")
                .bind(if mode == "thin" { "thin" } else { "legacy" })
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
            let ci = matches!(mode, "ci" | "ci-next");
            let transport = mode == "transport";
            let mut probe = None;
            let code = if transport {
                use crate::agent::objective::PROVIDER_TRANSPORT_UNREACHABLE;
                let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = socket.local_addr().unwrap();
                drop(socket);
                probe = Some(addr);
                store
                    .record_failure_detail(
                        &original.id,
                        RecoveryDomain::Chat,
                        PROVIDER_TRANSPORT_UNREACHABLE,
                        "sha256:transport",
                        &format!(
                            "error sending request for url (http://{addr}/v1/chat/completions)"
                        ),
                    )
                    .await
                    .unwrap();
                PROVIDER_TRANSPORT_UNREACHABLE
            } else {
                "provider_timeout"
            };
            let now = Utc::now().timestamp_millis();
            if mode == "thin" {
                let reason = ModelUnavailable {
                    resume_at_ms: Some(now + 600_000),
                    notice: "m329:fixture".into(),
                }
                .encode();
                let wait = thin_state::settle_error(&db, "s", "r", &reason)
                    .await
                    .unwrap();
                assert_eq!(wait.state, thin_state::SessionState::WaitingWake);
            } else {
                let waiting = DecisionRouter::route(
                    &original,
                    RouteSignal::TechnicalFailure {
                        domain: RecoveryDomain::Chat,
                        failure_code: code.into(),
                        failure_signature: "sha256:transport".into(),
                        next_observation_at: now - 1,
                        resume_cursor: Some("r".into()),
                    },
                )
                .unwrap();
                let waiting = if ci {
                    use crate::agent::objective::{park_delivered_ci_wait, DELIVERED_CI_FAILED};
                    park_delivered_ci_wait(waiting, "CI failed".into(), DELIVERED_CI_FAILED, now)
                } else {
                    waiting
                };
                store
                    .apply_decision(original.revision, waiting)
                    .await
                    .unwrap();
            }
            sqlx::query(
                "UPDATE execution_workspaces SET updated_at=?,lease_expires_at=? WHERE id=?",
            )
            .bind(now - 25 * 3_600_000)
            .bind(now - 24 * 3_600_000)
            .bind(&ws.id)
            .execute(&db)
            .await
            .unwrap();

            let managed = tmp.path().join("managed");
            let cleanup = || run_cleanup_pass(&db, &managed, "archive-test");
            if ci {
                let parked: bool = sqlx::query_scalar(
                    "SELECT status='waiting_system' AND decision_type='waiting'
                     AND failure_code='delivered_ci_failed' AND remediation_id IS NULL
                     AND next_observation_at IS NOT NULL AND requires_user_action=0
                     FROM objectives WHERE id=?",
                )
                .bind(&original.id)
                .fetch_one(&db)
                .await
                .unwrap();
                assert!(parked);
                use crate::agent::delivery_run::{
                    create_delivery_run, plan_startup_recovery, NewDeliveryRun, ProcessIdentity,
                };
                let repo = crate::agent::delivery::resolve_repo(work, None).unwrap();
                let identity = crate::agent::delivery::capture_delivery_identity(&repo).unwrap();
                let delivery_turn = if mode == "ci-next" {
                    // A follow-up turn can deliver on the original objective.
                    sqlx::query(
                        "INSERT INTO chat_turn_state(root_turn_id,session_id,objective_id,phase,status,started_at,updated_at)
                         VALUES ('follow-up','s',?,'working','working',2,2)",
                    )
                    .bind(&original.id)
                    .execute(&db)
                    .await
                    .unwrap();
                    "follow-up"
                } else {
                    "r"
                };
                let run = NewDeliveryRun {
                    id: "ci-repair".into(),
                    objective_id: original.id.clone(),
                    run_kind: "deliver_changes".into(),
                    session_id: Some("s".into()),
                    root_turn_id: Some(delivery_turn.into()),
                    task_segment_id: None,
                    task_id: None,
                    workspace_path: work.to_string_lossy().into_owned(),
                    worktree_identity: identity.worktree_identity,
                    repo_identity: identity.repo_identity,
                    base_branch: "main".into(),
                    head_branch: ws.branch_name.clone(),
                    change_set_digest: identity.change_set_digest,
                    expected_head_sha: identity.head_sha,
                    canonical_pr_number: Some(713),
                    canonical_pr_url: Some("https://github.com/example/demo/pull/713".into()),
                    canonical_head_sha: Some(head.trim().into()),
                    requested_ceiling: "through_merge".into(),
                    reached_ceiling: "pr_open".into(),
                    stage: "ci".into(),
                    status: "waiting".into(),
                    wait_class: Some("ci".into()),
                    next_action: Some("observe".into()),
                    next_action_authorized: true,
                    autonomous_completion: true,
                };
                create_delivery_run(
                    &db,
                    &run,
                    &ProcessIdentity::new("previous", "1", "a"),
                    now - 25 * 3_600_000,
                    30_000,
                )
                .await
                .unwrap();
                let outcome = cleanup().await.unwrap();
                let plan = plan_startup_recovery(
                    &db,
                    &ProcessIdentity::new("successor", "1", "b"),
                    now,
                    30_000,
                )
                .await
                .unwrap();
                assert_eq!(plan.claimed.len(), 1);
                assert_eq!(plan.claimed[0].worktree_identity, ws.worktree_identity);
                assert_eq!(plan.claimed[0].run_id, run.id);
                assert_eq!(outcome.closed, 0, "parked CI repair");
                assert_eq!(git(work, &["rev-parse", "HEAD"]), head);
                assert_eq!(fs::read(work.join("draft.txt")).unwrap(), b"unsaved");
                assert_eq!(cleanup().await.unwrap().scanned, 0);
                // A stale objective alone must not pin a revoked delivery.
                sqlx::query("UPDATE delivery_runs SET next_action_authorized=0 WHERE id=?")
                    .bind(&run.id)
                    .execute(&db)
                    .await
                    .unwrap();
                assert_eq!(cleanup().await.unwrap().closed, 1);
                assert!(!work.exists());
                return;
            }
            if mode == "reject-close" {
                // Refuse the final state transition even though the scan admitted it.
                sqlx::query("UPDATE objectives SET remediation_id=NULL WHERE id=?")
                    .bind(&original.id)
                    .execute(&db)
                    .await
                    .unwrap();
                sqlx::query(
                    "CREATE TRIGGER deny_close BEFORE UPDATE OF state ON execution_workspaces
                     WHEN NEW.state='closed' BEGIN SELECT RAISE(IGNORE); END",
                )
                .execute(&db)
                .await
                .unwrap();
                let outcome = cleanup().await.unwrap();
                assert_eq!((outcome.closed, outcome.preserved), (0, 1));
                assert!(work.is_dir(), "a rejected closeout must keep the checkout");
                assert_eq!(git(work, &["rev-parse", "HEAD"]), head);
                assert_eq!(fs::read(work.join("draft.txt")).unwrap(), b"unsaved");
                sqlx::query("DROP TRIGGER deny_close")
                    .execute(&db)
                    .await
                    .unwrap();

                // SQLite may accept the update and reject the commit later.
                sqlx::query("CREATE TABLE deferred_check(id TEXT REFERENCES objectives(id) DEFERRABLE INITIALLY DEFERRED)")
                    .execute(&db).await.unwrap();
                sqlx::query(
                    "CREATE TRIGGER reject_commit AFTER UPDATE OF state ON execution_workspaces
                     WHEN NEW.state='closed' BEGIN INSERT INTO deferred_check VALUES('absent'); END",
                )
                .execute(&db)
                .await
                .unwrap();
                assert_eq!(cleanup().await.unwrap().closed, 0);
                assert!(
                    work.is_dir(),
                    "failed commit must leave the directory intact"
                );
                sqlx::query("DROP TRIGGER reject_commit")
                    .execute(&db)
                    .await
                    .unwrap();
                // Crash after a durable close, before physical removal. The
                // next sweep must recheck the same checkout and finish once.
                sqlx::query(
                    "UPDATE execution_workspaces SET state='closed',closed_at=?,
                     failure_code='archive_remove_pending' WHERE id=?",
                )
                .bind(now)
                .bind(&ws.id)
                .execute(&db)
                .await
                .unwrap();
                sqlx::query(
                    "UPDATE execution_workspaces SET worktree_identity='replaced' WHERE id=?",
                )
                .bind(&ws.id)
                .execute(&db)
                .await
                .unwrap();
                assert_eq!(cleanup().await.unwrap().closed, 0);
                assert!(work.is_dir());
                sqlx::query("UPDATE execution_workspaces SET worktree_identity=? WHERE id=?")
                    .bind(&ws.worktree_identity)
                    .bind(&ws.id)
                    .execute(&db)
                    .await
                    .unwrap();
                assert_eq!(cleanup().await.unwrap().closed, 1);
                assert!(!work.exists());
                assert_eq!(cleanup().await.unwrap().scanned, 0);
                return;
            }
            if mode == "superseded" {
                // An old retry is not sufficient once the objective no longer points to it.
                sqlx::query("UPDATE objectives SET remediation_id=NULL WHERE id=?")
                    .bind(&original.id)
                    .execute(&db)
                    .await
                    .unwrap();
                assert_eq!(cleanup().await.unwrap().closed, 1);
                assert!(!work.exists());
                return;
            }
            if mode == "cancelled" {
                store
                    .cancel_chat_exact("s", "r", &original.id)
                    .await
                    .unwrap();
                assert_eq!(cleanup().await.unwrap().closed, 0);
                assert!(work.exists());
                sqlx::query("UPDATE execution_workspaces SET updated_at=? WHERE id=?")
                    .bind(now - 25 * 3_600_000)
                    .bind(&ws.id)
                    .execute(&db)
                    .await
                    .unwrap();
                let outcome = cleanup().await.unwrap();
                assert_eq!(outcome.closed, 1);
                assert!(!work.exists());
                assert!(
                    !git(&repo, &["branch", "--list", &ws.branch_name]).contains(&ws.branch_name)
                );
                return;
            }
            if transport {
                let count: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM objective_remediations WHERE objective_id=?",
                )
                .bind(&original.id)
                .fetch_one(&db)
                .await
                .unwrap();
                assert_eq!(count, 0, "a probe wait has no claimable remediation");
            }
            let outcome = cleanup().await.unwrap();
            assert_eq!((outcome.scanned, outcome.closed), (0, 0), "{mode}");
            assert!(work.exists());
            if mode == "thin" {
                return;
            }
            if let Some(addr) = probe {
                let listener = std::net::TcpListener::bind(addr).unwrap();
                sqlx::query("UPDATE objectives SET next_observation_at=? WHERE id=?")
                    .bind(now - 1)
                    .bind(&original.id)
                    .execute(&db)
                    .await
                    .unwrap();
                assert_eq!(store.reobserve_transport_probe_waits(now).await.unwrap(), 1);
                drop(listener);
                assert_eq!(cleanup().await.unwrap().scanned, 0);
            }
            // A wake in the future must survive until it can actually be claimed.
            for status in ["queued", "waiting"] {
                let updated = sqlx::query(
                    "UPDATE objective_remediations SET status=?, next_observation_at=? WHERE objective_id=?",
                )
                .bind(status)
                .bind(now + 3_600_000)
                .bind(&original.id)
                .execute(&db)
                .await
                .unwrap();
                assert_eq!(updated.rows_affected(), 1);
                assert_eq!(cleanup().await.unwrap().scanned, 0);
            }
            sqlx::query(
                "UPDATE objective_remediations SET next_observation_at=? WHERE objective_id=?",
            )
            .bind(now - 1)
            .bind(&original.id)
            .execute(&db)
            .await
            .unwrap();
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

            let outcome = run_cleanup_pass(&db, &managed, "after-claim")
                .await
                .unwrap();
            assert_eq!((outcome.scanned, outcome.closed), (0, 0));
            // Directory retention is distinct from permission to resume.
            if mode == "replaced" {
                assert!(!store.claim_is_current(&permit).await.unwrap());
                assert!(work.exists());
                return;
            }
            assert!(store.claim_is_current(&permit).await.unwrap());
            let resumed = crate::agent::execution_workspace::attach_existing(
                &db,
                &original.id,
                &crate::agent::objective::current_process_instance(),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(&resumed.worktree_path, work);
            assert_eq!(resumed.id, ws.id);
            assert_eq!(git(work, &["rev-parse", "HEAD"]), head);
            assert_eq!(
                fs::read_to_string(work.join("draft.txt")).unwrap(),
                "unsaved"
            );
            check_tool(&db, "s", "r", work).await.unwrap();
            assert!(check_tool(&db, "s", "r", &repo).await.is_err());
            assert!(!repo.join("draft.txt").exists());
        }

        #[tokio::test]
        async fn dot048d_reject_replaced_git_checkout_before_auto_repair() {
            use crate::agent::execution_workspace::{
                allocate_or_attach, ExecutionWorkspaceRequest,
            };
            let tmp = tempfile::tempdir().unwrap();
            let repo = tmp.path().join("src");
            fs::create_dir(&repo).unwrap();
            git(&repo, &["init", "-b", "main"]);
            git(&repo, &["commit", "--allow-empty", "-m", "test"]);
            let db = crate::storage::db::connect("sqlite::memory:")
                .await
                .unwrap();
            fixture(&db, &repo).await;
            sqlx::query("INSERT INTO objectives(id,kind,session_id,root_turn_id,status,decision_type,domain,requested_acceptance,created_at,updated_at)
                VALUES ('obj','local_mutation','s','r','active','continue','chat','validated_change',1,1)").execute(&db).await.unwrap();
            let turn = Turn {
                session: "s",
                root: "r",
                objective: "obj",
            };
            let ws = allocate_or_attach(
                &db,
                ExecutionWorkspaceRequest {
                    objective_id: "obj".into(),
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
                objective: "obj".into(),
                source: identity(&repo).unwrap(),
                execution: identity(work).unwrap(),
            };
            sqlx::query("INSERT INTO gate_events(id,session_id,kind,content,created_at) VALUES ('turn-directory:r','s','turn_directory',?,1)")
                .bind(serde_json::to_string(&binding).unwrap()).execute(&db).await.unwrap();
            // A non-conversational objective can still belong to the local
            // router. Recovery must keep its managed checkout, even when the
            // process died before writing a turn binding.
            for kind in ["project_pm", "project_pm_archived"] {
                sqlx::query("UPDATE sessions SET kind=? WHERE id='s'")
                    .bind(kind).execute(&db).await.unwrap();
                for bound in [true, false] {
                    if !bound {
                        sqlx::query("DELETE FROM gate_events WHERE id='turn-directory:r'")
                            .execute(&db).await.unwrap();
                    }
                    let resumed = turn.resolve_chat_execution_cwd(
                        || panic!("review must not allocate a new checkout"),
                        &db, repo.to_str().unwrap(), TurnCapability::ReviewOnly, true,
                        Entry::Resume,
                    ).await;
                    assert_eq!(resumed.as_ref().ok(), Some(work), "{kind} bound={bound}: {resumed:?}");
                }
            }
            sqlx::query("UPDATE sessions SET kind='chat' WHERE id='s'").execute(&db).await.unwrap();
            git(work, &["checkout", "-b", "other"]);
            let original = tmp.path().join("moved");
            fs::rename(work, &original).unwrap();
            fs::create_dir(work).unwrap();
            fs::copy(original.join(".git"), work.join(".git")).unwrap();
            let resume = || {
                turn.resolve_chat_execution_cwd(
                    || panic!("unexpected reattachment"),
                    &db,
                    repo.to_str().unwrap(),
                    TurnCapability::Implement,
                    false,
                    Entry::Resume,
                )
            };
            assert!(resume().await.is_err());
            assert_eq!(git(work, &["branch", "--show-current"]), "other");
            fs::rename(work, tmp.path().join("alternate")).unwrap();
            assert!(resume().await.is_err());
            assert!(!work.exists());
        }

        #[tokio::test]
        async fn dot048d_router_observation_can_resume_without_development_checkout() {
            let tmp = tempfile::tempdir().unwrap();
            let db = crate::storage::db::connect("sqlite::memory:")
                .await
                .unwrap();
            fixture(&db, tmp.path()).await;
            sqlx::raw_sql("UPDATE sessions SET kind='project_pm' WHERE id='s';
                INSERT INTO objectives(id,kind,session_id,root_turn_id,status,decision_type,domain,requested_acceptance,created_at,updated_at)
                VALUES ('obj','informational','s','r','active','continue','chat','informational_answer',1,1)").execute(&db).await.unwrap();
            let turn = Turn {
                session: "s",
                root: "r",
                objective: "obj",
            };
            let run = |entry| {
                turn.resolve_chat_execution_cwd(
                    || panic!("unexpected allocation"),
                    &db,
                    tmp.path().to_str().unwrap(),
                    TurnCapability::Implement,
                    true,
                    entry,
                )
            };
            run(Entry::FirstAdmission).await.unwrap();
            sqlx::raw_sql("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('a','s','assistant','',2);
                INSERT INTO tool_calls(id,message_id,tool_name,arguments,status,result,created_at) VALUES ('k','a','pm_observe','{}','done','ok',2)").execute(&db).await.unwrap();
            assert_eq!(run(Entry::Resume).await.unwrap(), tmp.path());
            assert_eq!(
                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM execution_workspaces")
                    .fetch_one(&db)
                    .await
                    .unwrap(),
                0
            );
        }

        #[tokio::test]
        async fn dot048d_upgrade_before_first_tool_cannot_adopt_a_replacement() {
            let tmp = tempfile::tempdir().unwrap();
            let project = tmp.path().join("project");
            fs::create_dir(&project).unwrap();
            let url = format!("sqlite:{}", tmp.path().join("state.db").display());
            let db = crate::storage::db::connect(&url).await.unwrap();
            let path = project.to_str().unwrap();
            crate::commands::session::materialize_session_and_first_message(
                &db, "s", "project", path, "chatgpt", "fixture", "fixed", "r", "写入 result.txt", 1,
            ).await.unwrap();
            let control = crate::ChatRunControl::pending();
            let admitted = super::super::admit_persisted_chat_turn(
                &db, &control, "s", Some("r"), "写入 result.txt",
            ).await.unwrap();
            let turn = Turn { session: "s", root: "r", objective: &admitted.objective.id };
            assert_eq!(admitted.directory_entry, Entry::FirstAdmission);
            // Legacy interruption before the first tool: the turn survived,
            // but the directory identity was never recorded.
            db.close().await;
            fs::rename(&project, tmp.path().join("original")).unwrap();
            fs::create_dir(&project).unwrap();
            let db = crate::storage::db::connect(&url).await.unwrap();
            let cwd: String = sqlx::query_scalar("SELECT cwd FROM sessions WHERE id='s'")
                .fetch_one(&db).await.unwrap();
            let resumed = turn.resolve_chat_execution_cwd(
                || panic!(), &db, &cwd, TurnCapability::Implement, false,
                Entry::Resume,
            ).await;
            if let Ok(dir) = &resumed {
                fs::write(dir.join("result.txt"), "wrong project").unwrap();
            }
            assert!(!project.join("result.txt").exists(), "resumed in the replacement project");
            assert!(matches!(resumed, Err(AppError::Other(ref reason)) if reason == CONFLICT));
            let review = turn.resolve_chat_execution_cwd(
                || panic!(), &db, &cwd, TurnCapability::ReviewOnly, false, Entry::Resume,
            ).await;
            assert!(matches!(review, Err(AppError::Other(ref reason)) if reason == CONFLICT));
            assert!(load(&db, "s", "r").await.unwrap().is_none());
        }

        #[tokio::test]
        async fn dot048d_upgrade_cannot_adopt_a_directory_after_prior_tool_use() {
            let source = tempfile::tempdir().unwrap();
            let db = crate::storage::db::connect("sqlite::memory:")
                .await
                .unwrap();
            fixture(&db, source.path()).await;
            sqlx::raw_sql("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('a','s','assistant','',2);
                INSERT INTO tool_calls(id,message_id,tool_name,arguments,status,result,created_at) VALUES ('k','a','read_file','{}','done','ok',2);
                INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('new','s','user','fresh',3)")
                .execute(&db).await.unwrap();
            let turn = Turn {
                session: "s",
                root: "r",
                objective: "obj",
            };
            let path = source.path().to_str().unwrap();
            assert!(turn
                .resolve_chat_execution_cwd(
                    || panic!(),
                    &db,
                    path,
                    crate::agent::TurnCapability::Implement,
                    false,
                    Entry::FirstAdmission,
                )
                .await
                .is_err());
            let fresh = Turn {
                root: "new",
                ..turn
            };
            assert!(fresh
                .resolve_chat_execution_cwd(
                    || panic!(),
                    &db,
                    path,
                    crate::agent::TurnCapability::Implement,
                    false,
                    Entry::FirstAdmission,
                )
                .await
                .is_ok());
            sqlx::query("UPDATE gate_events SET content='broken' WHERE kind='turn_directory'")
                .execute(&db)
                .await
                .unwrap();
            assert!(check_tool(&db, "s", "new", source.path()).await.is_err());
            assert!(fresh
                .resolve_chat_execution_cwd(
                    || panic!(),
                    &db,
                    path,
                    crate::agent::TurnCapability::Implement,
                    false,
                    Entry::Resume,
                )
                .await
                .is_err());
        }
    }
}

async fn resolve_chat_execution_cwd<'a>(
    app: impl FnOnce() -> &'a AppHandle,
    db: &sqlx::SqlitePool,
    objective_id: &str,
    session_id: &str,
    source_cwd: &str,
    capability: crate::agent::TurnCapability,
) -> Result<PathBuf, AppError> {
    let source = PathBuf::from(source_cwd);
    if capability.is_read_only() {
        return crate::agent::execution_workspace::review_current_workspace(
            db, objective_id, session_id, &source,
        )
        .await
        .map_err(|_| AppError::Other(REVIEW_UNVERIFIED.into()));
    }
    let process_instance = crate::agent::objective::current_process_instance();
    if let Some(workspace) =
        crate::agent::execution_workspace::attach_existing(db, objective_id, &process_instance)
            .await
            .map_err(|error| {
                AppError::Other(format!(
            "MANAGED_WORKSPACE_IDENTITY_CONFLICT: existing workspace cannot be reattached: {error}"
        ))
            })?
    {
        emit_execution_workspace(app(), session_id, &workspace);
        return Ok(workspace.worktree_path);
    }
    if !crate::agent::execution_workspace::is_git_repository(&source) {
        let archived: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM execution_workspaces WHERE session_id=? AND state='closed')").bind(session_id).fetch_one(db).await?;
        if archived { return Err(AppError::Other("MANAGED_WORKSPACE_UNAVAILABLE: 归档后无法验证 Git 项目，未回退到主目录".into())); }
        return Ok(source);
    }
    let app = app();
    let workspace_container = app
        .path()
        .app_data_dir()
        .map_err(|error| AppError::Other(format!("resolve app data directory: {error}")))?
        .join("execution-workspaces");
    let workspace = crate::agent::execution_workspace::allocate_or_attach(
        db,
        crate::agent::execution_workspace::ExecutionWorkspaceRequest {
            objective_id: objective_id.into(),
            session_id: Some(session_id.into()),
            source_cwd: source,
            workspace_container,
            process_instance,
        },
    )
    .await
    .map_err(|error| {
        AppError::Other(format!(
            "MANAGED_WORKSPACE_UNAVAILABLE: system-owned workspace preparation failed: {error}"
        ))
    })?;
    emit_execution_workspace(app, session_id, &workspace);
    Ok(workspace.worktree_path)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ChatRunIdentity {
    root_turn_id: String,
    objective_id: String,
    objective_revision: i64,
}

fn is_chatgpt_auth_expired(endpoint_name: &str, message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("auth_expired")
        || (endpoint_name == crate::codex_auth::CHATGPT_ENDPOINT_KEY
            && (lower.contains("http 401")
                || lower.contains("401 unauthorized")
                || lower.contains("invalid_grant")
                || lower.contains("refresh_token")))
}

fn endpoint_requires_api_key(api_style: &crate::config::settings::ApiStyle) -> bool {
    !matches!(api_style, crate::config::settings::ApiStyle::Chatgpt)
}

#[derive(Debug)]
struct RouteCandidateResolution {
    candidates: Vec<RouteCandidate>,
    excluded: Vec<String>,
}

fn settings_for_session_route(
    settings: &Settings,
    endpoint_id: Option<&str>,
    model_id: &str,
    policy: &str,
) -> Result<Settings, AppError> {
    let mut turn = settings.clone();

    // M286 R6: explicit endpoint hint in the requested model — "endpoint/model" —
    // takes precedence over inference. Only treat it as an endpoint hint when it
    // has exactly one slash and the left part matches a configured endpoint name.
    // Otherwise (including OpenRouter owner/model like "deepseek/deepseek-v4-pro")
    // fall back to the legacy inference path.
    let (hinted_endpoint, hinted_model) = if endpoint_id.is_none() {
        if let Some((left, right)) = model_id.split_once('/') {
            if !right.contains('/') && settings.endpoints.contains_key(left) {
                (Some(left), Some(right))
            } else {
                (None, None)
            }
        } else {
            (None, None)
        }
    } else {
        (None, None)
    };

    let endpoint = if let Some(endpoint) =
        endpoint_id.filter(|endpoint| settings.endpoints.contains_key(*endpoint))
    {
        endpoint
    } else if let (Some(ep), Some(model)) = (hinted_endpoint, hinted_model) {
        // If the endpoint hint is present but the endpoint does not offer the
        // requested model, fail explicitly instead of silently falling through.
        let offers = settings
            .endpoints
            .get(ep)
            .map(|endpoint| {
                endpoint.active_model.as_deref() == Some(model)
                    || endpoint.custom_models.iter().any(|m| m.id == model)
            })
            .unwrap_or(false);
        if !offers {
            return Err(AppError::Other(format!(
                "ENDPOINT_MODEL_UNAVAILABLE: 端点 '{ep}' 不提供模型 '{model}'，请在该端点选择可用模型"
            )));
        }
        // Lock the endpoint for this turn; callers may still choose policy.
        ep
    } else {
        let matching = settings
            .endpoints
            .iter()
            .filter(|(_, endpoint)| {
                endpoint.active_model.as_deref() == Some(model_id)
                    || endpoint
                        .custom_models
                        .iter()
                        .any(|model| model.id == model_id)
            })
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>();
        match matching.as_slice() {
            [only] => *only,
            many if many.contains(&settings.default_endpoint.as_str()) => {
                settings.default_endpoint.as_str()
            }
            _ => {
                return Err(AppError::Other(format!(
                    "MODEL_ROUTE_UNRESOLVED: 无法确定模型 '{model_id}' 属于哪个端点，请在本会话模型菜单中重新选择"
                )))
            }
        }
    };
    turn.default_endpoint = endpoint.to_string();
    if policy == "fixed" || policy.is_empty() {
        turn.endpoints.retain(|candidate, _| candidate == endpoint);
    }

    // When the endpoint hint was used, normalize the requested model for this
    // endpoint so subsequent planning uses the endpoint-safe id.
    if let (Some(ep), Some(model)) = (hinted_endpoint, hinted_model) {
        if turn
            .resolve_model_for_endpoint(ep, model)
            .is_none()
        {
            // Defensive: the earlier check should have errored; keep legacy behavior.
            return Err(AppError::Other(format!(
                "ENDPOINT_MODEL_UNAVAILABLE: 端点 '{ep}' 不提供模型 '{model}'"
            )));
        }
    }
    Ok(turn)
}

/// Resolve a stable per-turn route snapshot without probing or mutating the
/// user's preferred endpoint. The preferred endpoint is always considered
/// first; configured alternatives follow in deterministic name order.
///
/// Credential values are carried only into the in-memory route plan. Exclusion
/// diagnostics intentionally mention the endpoint and remediation class, never
/// the secret value or keychain error text.
fn resolve_route_candidates(
    settings: &Settings,
    requested_model: &str,
) -> RouteCandidateResolution {
    let mut endpoint_names: Vec<String> = settings.endpoints.keys().cloned().collect();
    endpoint_names.sort();
    if let Some(primary_index) = endpoint_names
        .iter()
        .position(|name| name == &settings.default_endpoint)
    {
        let primary = endpoint_names.remove(primary_index);
        endpoint_names.insert(0, primary);
    }

    let mut candidates = Vec::new();
    let mut excluded = Vec::new();
    for endpoint_name in endpoint_names {
        let Some(endpoint) = settings.endpoints.get(&endpoint_name) else {
            continue;
        };
        let Some(model_id) = settings.resolve_model_for_endpoint(&endpoint_name, requested_model)
        else {
            excluded.push(format!("{endpoint_name}：没有可用模型"));
            continue;
        };

        let credential_ref = if endpoint_requires_api_key(&endpoint.api_style) {
            // M152/R2：只有用户真的保存过凭据（key_ref 已落盘）才算有凭据。
            // 这里过去会合成 `codefactory.endpoint.{name}`，让没配 key 的端点
            // 看起来可用，留余量切过去之后才在传输层变成 AUTH_MISSING。
            endpoint.key_ref.clone()
        } else {
            None
        };
        if endpoint_requires_api_key(&endpoint.api_style) && credential_ref.is_none() {
            // M155/R1：没有凭据的端点根本不进路由计划——既不可能是首选，
            // 也不可能被"留余量"或失败切换选中。过去它们留在候选里，续跑
            // 一旦切过去就只会在传输层变成 AUTH_MISSING（现场会话 db4a6…），
            // 而回合已经被准入，于是永远停在运行中。
            excluded.push(format!("{endpoint_name}：尚未配置凭据"));
            continue;
        }

        candidates.push(RouteCandidate {
            supports_vision: crate::agent::context::model_supports_vision(
                settings,
                &endpoint_name,
                &model_id,
            ),
            endpoint_name,
            model_id,
            base_url: endpoint.base_url.clone(),
            credential_ref,
            legacy_inline_api_key: None,
            api_style: endpoint.api_style.clone(),
        });
    }

    RouteCandidateResolution {
        candidates,
        excluded,
    }
}

/// M155 R1：**唯一**的回合路由入口。
///
/// 正常回合、thin restart 续跑、系统唤醒续跑和用户「继续」都必须从这里拿路由。
/// 过去这些入口各自先调 `settings_for_session_route` 再调 `resolve_route_plan`：
/// 看起来等价，但任何一处漏掉其中一步、或换了参数口径（固定策略、图片能力、
/// 会话端点），就会选出另一套端点——M155 现场里续跑因此绕开了「留余量的软偏好」
/// 和「没有凭据的端点不参与切换」这两条判定，落到无凭据的端点上变成 AUTH_MISSING，
/// 回合永远停在运行中。现在只有一个函数，入口无法再分叉。
pub(crate) struct TurnRoute {
    /// 本回合冻结的路由视图。`default_endpoint` 仍是用户的偏好，不会被写回设置。
    pub settings: Settings,
    pub plan: RouteCandidatePlan,
    pub excluded: Vec<String>,
}

pub(crate) async fn resolve_turn_route(
    settings: &Settings,
    endpoint_id: Option<&str>,
    model_id: &str,
    model_policy: &str,
    requires_vision: bool,
) -> Result<TurnRoute, AppError> {
    resolve_turn_route_with_history(settings, endpoint_id, model_id, model_policy, requires_vision, &[]).await
}

async fn resolve_turn_route_with_history(
    settings: &Settings,
    endpoint_id: Option<&str>,
    model_id: &str,
    model_policy: &str,
    requires_vision: bool,
    history: &[crate::storage::Message],
) -> Result<TurnRoute, AppError> {
    let turn_settings = settings_for_session_route(settings, endpoint_id, model_id, model_policy)?;
    let manual = history.iter().rev().find(|message| message.id.starts_with("manual-model-switch:"));
    let sticky = history.iter().rev().find_map(|message| {
        if message.role != "assistant" || manual.is_some_and(|switch| message.created_at <= switch.created_at) { return None; }
        Some((message.endpoint_id.as_deref()?, message.model_id.as_deref()?))
    }).or_else(|| manual.and_then(|_| endpoint_id.map(|endpoint| (endpoint, model_id))));
    let (plan, excluded) = resolve_route_plan_with_sticky(&turn_settings, model_id, model_policy, requires_vision, sticky).await?;
    Ok(TurnRoute {
        settings: turn_settings,
        plan,
        excluded,
    })
}

pub(crate) async fn resolve_route_plan(
    settings: &Settings,
    requested_model: &str,
    policy: &str,
    requires_vision: bool,
) -> Result<(RouteCandidatePlan, Vec<String>), AppError> {
    resolve_route_plan_with_sticky(settings, requested_model, policy, requires_vision, None).await
}

async fn resolve_route_plan_with_sticky(
    settings: &Settings,
    requested_model: &str,
    policy: &str,
    requires_vision: bool,
    sticky: Option<(&str, &str)>,
) -> Result<(RouteCandidatePlan, Vec<String>), AppError> {
    // Refresh subscription readings before quota-sensitive route selection.
    #[cfg(not(test))]
    crate::agent::quota_live::refresh_if_needed(settings, false).await;
    // Planning is deliberately credential-blind. Touching every configured
    // Keychain item here caused unrelated DeepSeek authorization prompts even
    // when a ChatGPT route was selected. The transport resolves only the route
    // it is about to invoke.
    let mut resolution = resolve_route_candidates(settings, requested_model);
    if policy != "fixed" {
        if policy == "auto" {
            let ordered = settings.ordered_endpoint_names();
            resolution.candidates.sort_by_key(|route| ordered.iter().position(|name| name == &route.endpoint_name));
        }
        if let Some((endpoint, model)) = sticky {
            if let Some(index) = resolution.candidates.iter().position(|route| route.endpoint_name == endpoint) {
                let mut route = resolution.candidates.remove(index);
                // History stores the model that actually ran, which can differ
                // from the endpoint's current active catalogue selection.
                route.model_id = model.into();
                route.supports_vision = crate::agent::context::model_supports_vision(settings, endpoint, model);
                resolution.candidates.insert(0, route);
            }
        }
    }
    if requires_vision && policy != "fixed" {
        resolution
            .candidates
            .retain(|candidate| candidate.supports_vision);
        if resolution.candidates.is_empty() {
            return Err(AppError::Other(
                "IMAGE_INPUT_UNSUPPORTED: 当前没有可用的图片模型；图片已保留。请选择支持图片的模型，系统将自动续接当前目标"
                    .into(),
            ));
        }
    }
    let mut routes = resolution.candidates.into_iter();
    let Some(primary) = routes.next() else {
        return Err(AppError::Other(crate::agent::failover::ModelUnavailable {
            resume_at_ms: None,
            notice: "m329:没有可用模型端点；可在模型设置中配置端点或登录，保存后自动继续".into(),
        }.encode()));
    };
    let mut plan = if policy == "auto" {
        RouteCandidatePlan::new_automatic(primary)
    } else {
        RouteCandidatePlan::new(primary)
    };
    if policy != "fixed" && !policy.is_empty() {
        plan.keep_current_when_available();
    }
    for fallback in routes {
        plan.push_fallback(fallback);
    }

    // Only an exhausted provider window can hand a subscription turn to a
    // fallback. Fixed sessions keep their route and wait at request admission.
    if policy != "fixed" {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let ledger = crate::agent::quota_cap::shared_quota_ledger();
        let candidates = plan.candidates().to_vec();
        for (index, candidate) in candidates.iter().enumerate() {
            if !settings.endpoint_is_subscription(&candidate.endpoint_name) {
                continue;
            }
            let Some(breach) = ledger.subscription_exhaustion(
                &candidate.endpoint_name, &candidate.base_url, now_ms,
            )
            else {
                continue;
            };
            let alternative = candidates[index + 1..].iter().find(|later| {
                // M152/R1：交接前先确认备选真的可用——有凭据、不在时段外、
                // 没到额度上限。否则留下的只是一次注定失败（AUTH_MISSING）的切换。
                if !later.has_usable_credential() {
                    return false;
                }
                if crate::agent::usage_windows::effective_rule(
                    settings,
                    &later.endpoint_name,
                    &later.model_id,
                )
                .is_some_and(|rule| !rule.evaluate(now_ms).available)
                {
                    return false;
                }
                if !settings.endpoint_is_subscription(&later.endpoint_name) {
                    return true;
                }
                ledger.subscription_exhaustion(&later.endpoint_name, &later.base_url, now_ms).is_none()
            });
            let Some(alternative) = alternative else {
                // M164：无可用备选时交给 POST 前准入，持久等待而不是继续使用 GPT。
                break;
            };
            let notice = breach.handover_notice(
                &crate::agent::failover::endpoint_label(&alternative.endpoint_name),
                now_ms,
            );
            plan.skip_for_quota(&candidate.endpoint_name, notice);
            break;
        }
    }

    Ok((plan, resolution.excluded))
}

#[tauri::command]
pub async fn list_pending_approvals(
    state: State<'_, AppState>,
) -> Result<Vec<super::pending_approvals::PendingApproval>, AppError> {
    let pool = state.db.read().await.clone();
    super::pending_approvals::list_pending(&pool)
        .await
        .map_err(|error| AppError::Other(error.to_string()))
}

#[tauri::command]
pub async fn respond_to_permission(
    app: AppHandle,
    intent_id: String,
    allow: bool,
    // M265: the sentence the user attached to this decision. It rides on the
    // same channel as `allow`, so the model reads one decision with its reason.
    note: Option<String>,
    state: State<'_, AppState>,
) -> Result<(), AppError> {
    // Same limit as the dispatch boundary: one shared rule, two entrances.
    let note = crate::agent::permission_intent::normalize_permission_note(note)
        .map_err(AppError::Other)?;
    let pool = state.db.read().await.clone();
    let store = crate::agent::permission_intent::PermissionIntentStore::new(pool.clone());
    let intent = store
        .get(&intent_id)
        .await
        .map_err(|error| AppError::Other(error.to_string()))?
        .ok_or_else(|| AppError::Other("unknown durable permission intent".into()))?;

    let sender = state.pending_permissions.lock().await.remove(&intent_id);
    if let Some(sender) = sender {
        store
            .record_user_response(
                &intent.prompt_key(),
                if allow {
                    crate::agent::permission_intent::PermissionPromptResponse::Allow
                } else {
                    crate::agent::permission_intent::PermissionPromptResponse::Deny
                },
                Utc::now().timestamp_millis(),
            )
            .await
            .map_err(|error| AppError::Other(error.to_string()))?;
        // The durable decision is authoritative. If the process-local waiter
        // disappeared after removal from the registry, immediately adopt the
        // exact response into the same Objective instead of inviting a retry
        // or waiting for another application restart.
        if sender
            .send(crate::PermissionDecision {
                allow,
                note: note.clone(),
            })
            .is_err()
        {
            let settlement = store
                .reconcile_orphaned_response(&intent_id, Utc::now().timestamp_millis())
                .await
                .map_err(|error| AppError::Other(error.to_string()))?;
            let objective = crate::agent::objective::ObjectiveStore::new(pool.clone())
                .get(&settlement.objective_id)
                .await
                .map_err(|error| AppError::Other(error.to_string()))?
                .ok_or_else(|| AppError::Other("permission Objective disappeared".into()))?;
            if let Some(root_turn_id) = objective.root_turn_id.as_deref() {
                project_chat_objective(
                    &pool,
                    &app,
                    &format!("stream:{}", intent.session_id),
                    root_turn_id,
                    &objective,
                )
                .await?;
            }
        }
        return Ok(());
    }

    // No process-local receiver means this is a supervisor-projected prompt.
    // Settle the exact durable wait and schedule (or terminally deny) the same
    // Objective in one transaction; never manufacture a new user turn.
    let settlement = store
        .settle_projected_response(
            &intent_id,
            if allow {
                crate::agent::permission_intent::PermissionPromptResponse::Allow
            } else {
                crate::agent::permission_intent::PermissionPromptResponse::Deny
            },
            Utc::now().timestamp_millis(),
        )
        .await
        .map_err(|error| AppError::Other(error.to_string()))?;
    let objective = crate::agent::objective::ObjectiveStore::new(pool.clone())
        .get(&settlement.objective_id)
        .await
        .map_err(|error| AppError::Other(error.to_string()))?
        .ok_or_else(|| AppError::Other("permission Objective disappeared".into()))?;
    if objective.revision != settlement.objective_revision {
        return Err(AppError::Other(
            "permission Objective advanced before response projection".into(),
        ));
    }
    if let Some(root_turn_id) = objective.root_turn_id.as_deref() {
        project_chat_objective(
            &pool,
            &app,
            &format!("stream:{}", intent.session_id),
            root_turn_id,
            &objective,
        )
        .await?;
    }
    Ok(())
}

/// Reconcile one claimed Permission remediation. Interrupted channels only
/// reproject the original prompt and typed Objective wait; an already-allowed
/// exact receipt resumes the original Objective/root through the normal chat
/// runner, whose permission gateway reserves that receipt before the action.
pub(crate) async fn reconcile_permission_objective(
    app: AppHandle,
    pool: sqlx::SqlitePool,
    objective: crate::agent::objective::ObjectiveSnapshot,
    mutation_permit: codefactory_agent_loop::tool::MutationPermit,
) -> Result<(), AppError> {
    let now = Utc::now().timestamp_millis();
    let store = crate::agent::permission_intent::PermissionIntentStore::new(pool.clone());
    let binding_id = mutation_permit
        .binding_id
        .as_deref()
        .ok_or_else(|| AppError::Other("Permission remediation has no exact binding".into()))?;
    let resource_generation = mutation_permit.resource_generation.ok_or_else(|| {
        AppError::Other("Permission remediation has no binding generation".into())
    })?;
    let resource_kind: String = sqlx::query_scalar(
        "SELECT resource_kind FROM objective_bindings
         WHERE id=? AND objective_id=? AND resource_generation=?",
    )
    .bind(binding_id)
    .bind(&objective.id)
    .bind(resource_generation)
    .fetch_optional(&pool)
    .await?
    .ok_or_else(|| AppError::Other("Permission remediation binding is stale".into()))?;
    match store
        .observe_claimed_recovery(
            &mutation_permit,
            &crate::agent::objective::current_process_instance(),
            now + 60_000,
            now,
        )
        .await
        .map_err(|error| AppError::Other(error.to_string()))?
    {
        crate::agent::permission_intent::PermissionClaimAction::ProjectPrompt(observation) => {
            app.emit(
                &format!("stream:{}", observation.snapshot.session_id),
                crate::agent::permission_gateway::DesktopPermissionGateway::projected_prompt_event(
                    &observation,
                ),
            )
            .map_err(|error| AppError::Other(error.to_string()))?;
            let waiting = crate::agent::objective::ObjectiveStore::new(pool.clone())
                .get(&objective.id)
                .await
                .map_err(|error| AppError::Other(error.to_string()))?
                .ok_or_else(|| AppError::Other("permission Objective disappeared".into()))?;
            match resource_kind.as_str() {
                "chat_root_turn" => {
                    let root_turn_id = waiting
                        .root_turn_id
                        .as_deref()
                        .or(waiting.resume_cursor.as_deref())
                        .ok_or_else(|| {
                            AppError::Other("permission Objective has no chat cursor".into())
                        })?;
                    project_chat_objective(
                        &pool,
                        &app,
                        &format!("stream:{}", observation.snapshot.session_id),
                        root_turn_id,
                        &waiting,
                    )
                    .await
                }
                "task_run" if waiting.task_id.is_some() => Ok(()),
                _ => Err(AppError::Other(format!(
                    "Permission remediation cannot project binding kind {resource_kind}"
                ))),
            }
        }
        crate::agent::permission_intent::PermissionClaimAction::ResumeAuthorizedAction => {
            match resource_kind.as_str() {
                "chat_root_turn" => resume_chat_objective(app, objective, mutation_permit).await,
                "task_run" => {
                    crate::commands::tasks::resume_task_objective(app, objective, mutation_permit)
                        .await
                }
                _ => Err(AppError::Other(format!(
                    "Permission remediation cannot execute binding kind {resource_kind}"
                ))),
            }
        }
    }
}

/// Request cancellation of the in-flight chat turn for `session_id`. Flips the
/// per-session cooperative flag that the agent loop polls between rounds, so the
/// turn stops cleanly — it does NOT interrupt an in-flight tool call. No-ops if
/// nothing is running for that session. Scoped to chat only: this never touches
/// the task scheduler (that has its own `cancel_implementation`).
/// Readiness of the delivery channel for the onboarding wizard: a logged-in
/// gh CLI (preferred, zero app-side config) or a configured REST token.
#[derive(serde::Serialize)]
pub struct DeliveryChannelStatus {
    pub gh_cli: bool,
    pub rest_token: bool,
}

#[tauri::command]
pub async fn delivery_channel_status(
    state: State<'_, AppState>,
) -> Result<DeliveryChannelStatus, AppError> {
    let settings = state.settings.read().await;
    let rest_token = settings
        .git_remotes
        .iter()
        .any(|r| matches!(r.provider, crate::config::settings::GitProvider::Github));
    drop(settings);
    let gh_cli = crate::agent::delivery::gh_cli_available();
    Ok(DeliveryChannelStatus { gh_cli, rest_token })
}

/// M145-R3: one stop notice per stopped turn.
///
/// `cancel_chat` is called for every stop, including a second stop of the same
/// turn; the user reported two consecutive "已停止…" lines for one stop. A notice
/// is the assistant's answer to the *current* user message, so it is inserted
/// only when the turn has no stop notice yet. Returns the inserted row count.
pub(crate) async fn insert_stop_notice_once(
    pool: &sqlx::SqlitePool,
    session_id: &str,
    content: &str,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "INSERT INTO messages (id, session_id, role, content, created_at)
         SELECT ?, ?, 'assistant', ?, ?
         WHERE NOT EXISTS (
           SELECT 1 FROM messages earlier
           WHERE earlier.session_id=? AND earlier.role='assistant'
             AND earlier.content LIKE '已停止%'
             AND earlier.created_at >= COALESCE(
               (SELECT MAX(user_message.created_at) FROM messages user_message
                WHERE user_message.session_id=? AND user_message.role='user'), 0))",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(session_id)
    .bind(content)
    .bind(Utc::now().timestamp_millis())
    .bind(session_id)
    .bind(session_id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

#[tauri::command]
pub async fn cancel_chat(
    app: AppHandle,
    session_id: String,
    state: State<'_, AppState>,
) -> Result<(), AppError> {
    let control = state.chat_cancels.lock().await.get(&session_id).cloned();
    if control.as_ref().is_some_and(|control| !control.durable) {
        control
            .expect("ephemeral control checked above")
            .cancel
            .store(true, Ordering::SeqCst);
        tracing::info!("cancel_chat: requested ephemeral stop for session {session_id}");
        return Ok(());
    }
    let pool = state.db.read().await.clone();
    let store = crate::agent::objective::ObjectiveStore::new(pool.clone());
    // Fence the complete session first. A process-local run may finish while
    // the stop is being handled, but it cannot persist another non-cancel
    // decision after this durable row exists.
    store
        .request_chat_session_cancel(&session_id)
        .await
        .map_err(|error| AppError::Other(error.to_string()))?;
    // CF-BG R3：会话被用户停止时回收它的全部后台任务（杀进程树、终态化、不再唤醒）。
    let reclaimed = crate::agent::background_tasks::reclaim_session(&pool, &session_id).await;
    if reclaimed > 0 {
        tracing::info!(reclaimed, "background tasks reclaimed for stopped session");
    }
    if let Some(control) = control.as_ref() {
        if control.durable {
            request_chat_run_cancel(&pool, &control.run_instance_id, &session_id).await?;
        }
        control.cancel.store(true, Ordering::SeqCst);
    }
    // CF-STOP-R1/R2：把"停止"落成**交付自己也能读到**的事实（会话级栅栏），
    // 并顺手关掉这个 PR 还没发生的自动合并：仓库合并队列授权标签 + GitHub
    // auto-merge。已经发生的事不回滚；关不掉的会在报告里如实写出来。
    match crate::agent::stop_fence::stop_session_delivery(
        &pool,
        &session_id,
        "user_stop",
        None,
    )
    .await
    {
        Ok(report) => {
            crate::agent::stop_fence::persist_stop_notice(&pool, &session_id, &report.notice).await?;
            tracing::info!(session_id, pr_number = ?report.pr_number,
                complete = report.is_complete(), notes = ?report.notes,
                "cancel_chat: 停止栅栏及 PR 撤回结果已写入会话");
        }
        Err(error) => tracing::warn!(
            session_id,
            %error,
            "cancel_chat: 停止栅栏写入失败；交付可能仍认为自己可以继续"
        ),
    }
    let stopped = settle_chat_stop_with_retry(&app, &pool, &session_id).await?;
    if let Some(control) = control.as_ref() {
        clear_chat_running_if_current(&state.chat_cancels, &session_id, control).await;
    }
    crate::agent::turn_view::changed(&session_id);
    tracing::info!("cancel_chat: durably stopped {stopped} objective(s) for session {session_id}");
    Ok(())
}

/// Every Objective a session still owns, newest turn first. Terminal states are
/// excluded; every non-terminal one — `active`, any `waiting_*` — is something
/// the user's stop must reach. Kept free of `AppHandle` so it stays directly
/// testable: constructing handle-owning values inside the unit-test binary is
/// what previously broke the Windows loader.
#[cfg(test)]
async fn live_chat_objectives(
    pool: &sqlx::SqlitePool,
    session_id: &str,
) -> Result<Vec<(String, String)>, AppError> {
    // The terminal vocabulary comes from ObjectiveStatus::is_terminal, so a
    // stop request can never be asked to reach a `failed` Objective that has
    // already finished.
    let sql = format!(
        "SELECT turn.objective_id, turn.root_turn_id
         FROM chat_turn_state turn
         JOIN objectives objective ON objective.id=turn.objective_id
         WHERE turn.session_id=?
           AND turn.objective_id IS NOT NULL
           AND objective.status NOT IN ({})
         ORDER BY objective.updated_at DESC",
        crate::agent::objective::ObjectiveStatus::TERMINAL_SQL
    );
    Ok(sqlx::query_as::<_, (String, String)>(&sql)
        .bind(session_id)
        .fetch_all(pool)
        .await?)
}

/// Stop every Objective a session still owns when no run in this process holds
/// it. System-owned recovery and post-restart adoption live only in the
/// database, so the in-memory cancel map cannot reach them, yet those are the
/// states a user cannot otherwise escape.
///
/// Every live Objective is cancelled, not just the newest: the 2026-08-13
/// session grew a second Objective behind the one that had been stopped, so
/// cancelling one at a time left the turn unfinished and the user's queued
/// message stuck behind it. An explicit user stop is also the only authority
/// that may abandon an Objective whose external side effect stayed uncertain —
/// `explicit_cancel` provenance is exactly what the durable store requires.
/// M145-R2: settling a stop writes through the same SQLite writer as everything
/// else, so on Windows it can lose the `database is locked` race. A failed
/// settlement must not park the intent at `requested` forever: retry with a
/// short bounded backoff, and when every attempt fails say so instead of
/// pretending the stop reached the database. (M145-R1 additionally lets the
/// user's next message finish the same intent.)
async fn settle_chat_stop_with_retry(
    app: &AppHandle,
    pool: &sqlx::SqlitePool,
    session_id: &str,
) -> Result<usize, AppError> {
    const BACKOFF_MS: [u64; 3] = [0, 150, 400];
    let mut last_error = None;
    for (attempt, delay_ms) in BACKOFF_MS.iter().enumerate() {
        if *delay_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(*delay_ms)).await;
        }
        match cancel_system_owned_chat(app, pool, session_id).await {
            Ok(stopped) => return Ok(stopped),
            Err(error) => {
                tracing::warn!(session_id, attempt = attempt + 1, %error,
                    "M145: 停止结算失败，按退避重试");
                last_error = Some(error.to_string());
            }
        }
    }
    tracing::warn!(
        session_id,
        error = ?last_error,
        "M145: 停止结算重试耗尽；意图保持 requested，用户的下一条消息会完成结算"
    );
    Err(AppError::Other("Could not finish stopping the session".into()))
}

async fn cancel_system_owned_chat(
    app: &AppHandle,
    pool: &sqlx::SqlitePool,
    session_id: &str,
) -> Result<usize, AppError> {
    let store = crate::agent::objective::ObjectiveStore::new(pool.clone());
    let cancelled = store
        .consume_chat_session_cancel(session_id)
        .await
        .map_err(|error| AppError::Other(error.to_string()))?;
    // Projection is deliberately after durable settlement. A UI event failure
    // must never leave later Objectives alive; hydration/query is the fallback.
    for (objective_id, root_turn_id, snapshot) in &cancelled {
        let Some(root_turn_id) = root_turn_id.as_deref() else {
            continue;
        };
        if let Err(error) = project_chat_objective(
            pool,
            app,
            &format!("stream:{session_id}"),
            root_turn_id,
            snapshot,
        )
        .await
        {
            tracing::warn!(
                %objective_id,
                %error,
                "cancel_chat: durable stop settled but turn projection failed"
            );
        }
    }
    Ok(cancelled.len())
}

async fn cancel_chat_objective_exact(
    pool: &sqlx::SqlitePool,
    session_id: &str,
    root_turn_id: &str,
    objective_id: &str,
) -> Result<crate::agent::objective::ObjectiveSnapshot, AppError> {
    crate::agent::objective::ObjectiveStore::new(pool.clone())
        .cancel_chat_exact(session_id, root_turn_id, objective_id)
        .await
        .map_err(|error| AppError::Other(error.to_string()))
}

async fn request_chat_run_cancel(
    pool: &sqlx::SqlitePool,
    run_instance_id: &str,
    session_id: &str,
) -> Result<Option<ChatRunIdentity>, AppError> {
    // This function is the explicit stop entry, not internal fencing. Persist
    // its intent before the control row so setup/registration races retain it.
    crate::agent::objective::ObjectiveStore::new(pool.clone())
        .request_chat_session_cancel(session_id).await
        .map_err(|error| AppError::Other(error.to_string()))?;
    let now = Utc::now().timestamp_millis();
    let mut tx = crate::storage::db::begin_write(pool).await?;
    sqlx::query(
        "INSERT INTO chat_run_controls
         (run_instance_id, session_id, status, created_process_instance,
          cancel_requested_at, created_at, updated_at)
         VALUES (?, ?, 'cancel_requested', ?, ?, ?, ?)
         ON CONFLICT(run_instance_id) DO UPDATE SET
           status=CASE
             WHEN chat_run_controls.status='active' THEN 'cancel_requested'
             ELSE chat_run_controls.status
           END,
           cancel_requested_at=COALESCE(chat_run_controls.cancel_requested_at,
                                        excluded.cancel_requested_at),
           updated_at=excluded.updated_at
         WHERE chat_run_controls.session_id=excluded.session_id
           AND chat_run_controls.status IN ('active','cancel_requested')",
    )
    .bind(run_instance_id)
    .bind(session_id)
    .bind(crate::agent::objective::current_process_instance())
    .bind(now)
    .bind(now)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    let row = sqlx::query(
        "SELECT control.root_turn_id,
                COALESCE(control.objective_id, turn.objective_id) AS objective_id,
                COALESCE(control.objective_revision, objective.revision) AS objective_revision
         FROM chat_run_controls control
         LEFT JOIN chat_turn_state turn
           ON turn.root_turn_id=control.root_turn_id
          AND turn.session_id=control.session_id
         LEFT JOIN objectives objective
           ON objective.id=COALESCE(control.objective_id, turn.objective_id)
         WHERE control.run_instance_id=? AND control.session_id=?
           AND control.status='cancel_requested'",
    )
    .bind(run_instance_id)
    .bind(session_id)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let root_turn_id = row.try_get::<Option<String>, _>("root_turn_id")?;
    let objective_id = row.try_get::<Option<String>, _>("objective_id")?;
    let objective_revision = row.try_get::<Option<i64>, _>("objective_revision")?;
    match (root_turn_id, objective_id, objective_revision) {
        (Some(root_turn_id), Some(objective_id), Some(objective_revision)) => {
            Ok(Some(ChatRunIdentity {
                root_turn_id,
                objective_id,
                objective_revision,
            }))
        }
        (None, None, None) | (Some(_), None, None) => Ok(None),
        _ => Err(AppError::Other(
            "chat run control has an incomplete Objective/root/revision identity".into(),
        )),
    }
}

/// M99 / R2: persist an *internal* stop of one run.
///
/// Only the run-control row changes. `chat_session_cancel_intents` is the sole
/// durable statement that the user stopped a session (`has_durable_stop_request`
/// and startup recovery both treat it that way), so an internal actor writes
/// only `cancel_requested_at` here and keeps the Objective's attribution system
/// -owned.
async fn persist_internal_chat_run_stop(
    pool: &sqlx::SqlitePool,
    run_instance_id: &str,
    session_id: &str,
) -> Result<(), AppError> {
    let now = Utc::now().timestamp_millis();
    sqlx::query(
        "UPDATE chat_run_controls
         SET status=CASE
               WHEN status='cancel_requested' THEN 'active'
               ELSE status
             END,
             cancel_requested_at=COALESCE(cancel_requested_at, ?),
             updated_at=?
         WHERE run_instance_id=? AND session_id=?
           AND status IN ('active','cancel_requested')",
    )
    .bind(now)
    .bind(now)
    .bind(run_instance_id)
    .bind(session_id)
    .execute(pool)
    .await?;
    Ok(())
}

async fn register_chat_run_control(
    pool: &sqlx::SqlitePool,
    control: &crate::ChatRunControl,
    session_id: &str,
) -> Result<(), AppError> {
    let now = Utc::now().timestamp_millis();
    let cancelled = control.cancel.load(Ordering::SeqCst);
    sqlx::query(
        "INSERT INTO chat_run_controls
         (run_instance_id, session_id, status, created_process_instance,
          cancel_requested_at, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(run_instance_id) DO NOTHING",
    )
    .bind(&control.run_instance_id)
    .bind(session_id)
    .bind(if cancelled {
        "cancel_requested"
    } else {
        "active"
    })
    .bind(crate::agent::objective::current_process_instance())
    .bind(cancelled.then_some(now))
    .bind(now)
    .bind(now)
    .execute(pool)
    .await?;
    let persisted_session: String =
        sqlx::query_scalar("SELECT session_id FROM chat_run_controls WHERE run_instance_id=?")
            .bind(&control.run_instance_id)
            .fetch_one(pool)
            .await?;
    if persisted_session != session_id {
        return Err(AppError::Other(
            "chat run instance was already bound to another session".into(),
        ));
    }
    Ok(())
}

async fn bind_chat_run_root(
    pool: &sqlx::SqlitePool,
    run_instance_id: &str,
    session_id: &str,
    root_turn_id: &str,
) -> Result<(), AppError> {
    let updated = sqlx::query(
        "UPDATE chat_run_controls
         SET root_turn_id=?, updated_at=?
         WHERE run_instance_id=? AND session_id=?
           AND status IN ('active','cancel_requested')
           AND (root_turn_id IS NULL OR root_turn_id=?)",
    )
    .bind(root_turn_id)
    .bind(Utc::now().timestamp_millis())
    .bind(run_instance_id)
    .bind(session_id)
    .bind(root_turn_id)
    .execute(pool)
    .await?;
    if updated.rows_affected() != 1 {
        return Err(AppError::Other(
            "chat run root identity changed during setup".into(),
        ));
    }
    Ok(())
}

async fn bind_chat_run_objective(
    pool: &sqlx::SqlitePool,
    run_instance_id: &str,
    session_id: &str,
    root_turn_id: &str,
    objective_id: &str,
    objective_revision: i64,
) -> Result<Option<crate::agent::objective::ObjectiveSnapshot>, AppError> {
    let updated = sqlx::query(
        "UPDATE chat_run_controls
         SET objective_id=?, objective_revision=?, updated_at=?
         WHERE run_instance_id=? AND session_id=? AND root_turn_id=?
           AND status IN ('active','cancel_requested')
           AND (objective_id IS NULL OR objective_id=?)
           AND EXISTS (
             SELECT 1 FROM chat_turn_state turn
             WHERE turn.root_turn_id=? AND turn.session_id=?
               AND turn.objective_id=?
           )",
    )
    .bind(objective_id)
    .bind(objective_revision)
    .bind(Utc::now().timestamp_millis())
    .bind(run_instance_id)
    .bind(session_id)
    .bind(root_turn_id)
    .bind(objective_id)
    .bind(root_turn_id)
    .bind(session_id)
    .bind(objective_id)
    .execute(pool)
    .await?;
    if updated.rows_affected() != 1 {
        return Err(AppError::Other(
            "chat run Objective identity changed during setup".into(),
        ));
    }
    consume_requested_chat_cancel(pool, run_instance_id).await
}

async fn consume_requested_chat_cancel(
    pool: &sqlx::SqlitePool,
    run_instance_id: &str,
) -> Result<Option<crate::agent::objective::ObjectiveSnapshot>, AppError> {
    let identity = sqlx::query_as::<_, (String, String, String, i64)>(
        "SELECT control.session_id, control.root_turn_id,
                COALESCE(control.objective_id, turn.objective_id),
                COALESCE(control.objective_revision, objective.revision)
         FROM chat_run_controls control
         LEFT JOIN chat_turn_state turn
          ON turn.root_turn_id=control.root_turn_id
          AND turn.session_id=control.session_id
         JOIN objectives objective
           ON objective.id=COALESCE(control.objective_id, turn.objective_id)
         WHERE control.run_instance_id=? AND control.status='cancel_requested'
           AND control.root_turn_id IS NOT NULL
           AND COALESCE(control.objective_id, turn.objective_id) IS NOT NULL
           AND EXISTS (SELECT 1 FROM chat_session_cancel_intents intent
               WHERE intent.session_id=control.session_id
                 AND (intent.status='requested'
                      OR COALESCE(intent.settled_at, intent.requested_at)>=objective.created_at))",
    )
    .bind(run_instance_id)
    .fetch_optional(pool)
    .await?;
    let Some((session_id, root_turn_id, objective_id, objective_revision)) = identity else {
        return Ok(None);
    };
    let bound = sqlx::query(
        "UPDATE chat_run_controls SET objective_id=?, objective_revision=?, updated_at=?
         WHERE run_instance_id=? AND session_id=? AND root_turn_id=?
           AND status='cancel_requested'
           AND (objective_id IS NULL OR objective_id=?)",
    )
    .bind(&objective_id)
    .bind(objective_revision)
    .bind(Utc::now().timestamp_millis())
    .bind(run_instance_id)
    .bind(&session_id)
    .bind(&root_turn_id)
    .bind(&objective_id)
    .execute(pool)
    .await?;
    if bound.rows_affected() != 1 {
        return Err(AppError::Other(
            "chat cancellation identity changed before settlement".into(),
        ));
    }
    let settled =
        cancel_chat_objective_exact(pool, &session_id, &root_turn_id, &objective_id).await?;
    let control_status = match settled.status {
        crate::agent::objective::ObjectiveStatus::Cancelled => "cancelled",
        crate::agent::objective::ObjectiveStatus::Completed => "completed",
        _ => {
            return Err(AppError::Other(
                "chat cancellation did not reach a terminal Objective state".into(),
            ));
        }
    };
    let now = Utc::now().timestamp_millis();
    let updated = sqlx::query(
        "UPDATE chat_run_controls
         SET status=?, settled_at=?, updated_at=?
         WHERE run_instance_id=? AND session_id=? AND root_turn_id=?
           AND objective_id=? AND status='cancel_requested'",
    )
    .bind(control_status)
    .bind(now)
    .bind(now)
    .bind(run_instance_id)
    .bind(&session_id)
    .bind(&root_turn_id)
    .bind(&objective_id)
    .execute(pool)
    .await?;
    if updated.rows_affected() != 1 {
        return Err(AppError::Other(
            "chat cancellation intent changed during settlement".into(),
        ));
    }
    Ok(Some(settled))
}

#[cfg(test)]
#[tokio::test]
async fn normal_exit_closes_contended_outcome() {
    use crate::agent::persistence::{close_failed_writes, contended_outcome, with_write_owner, UNKNOWN_WRITE};
    for case in ["normal", "cancel", "race", "old", "sibling"] {
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("exit.db").display());
    let db = crate::storage::db::connect(&url).await.unwrap();
    sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('s','test','/synthetic','fixture',1,1,'thin')").execute(&db).await.unwrap();
    let runs: crate::ChatCancelMap = Default::default();
    let reserved = std::sync::atomic::AtomicBool::new(false);
    let c = Arc::new(crate::ChatRunControl::pending());
    admit_chat_run(&runs, &reserved, "s", c.clone()).await.unwrap();
    register_chat_run_control(&db, &c, "s").await.unwrap();
    admit_persisted_chat_turn_with_origin(&db, &c, "s", Some("r"), "test", crate::agent::objective::TurnOrigin::User).await.unwrap();
    if case == "old" {
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('prior','s','assistant','',1)").execute(&db).await.unwrap();
        crate::trajectory::record_tool_call_started(&db,"s","prior","one","fixture",&serde_json::json!({})).await.unwrap();
    }
    with_write_owner(Some(&c.cancel), contended_outcome(&db, &url)).await;
    if case == "sibling" {
        crate::trajectory::record_tool_call_started(&db,"s","m","other","fixture",&serde_json::json!({})).await.unwrap();
    }
    if case == "cancel" { request_chat_run_cancel(&db,&c.run_instance_id,"s").await.unwrap(); }
    settle_chat_run_control(&db, &c.run_instance_id).await.unwrap();
    close_failed_writes("s", &c).await;
    let before: (String,Option<String>,Option<String>) = sqlx::query_as("SELECT status,result,error FROM tool_calls WHERE id='s:one'").fetch_one(&db).await.unwrap();
    if case == "cancel" {
        assert_eq!(before.0,"error");
        assert!(before.1.is_none() && before.2.is_some());
    } else {
        assert_eq!(before, ("pending".into(),None,None));
    }
    assert_eq!(c.failed_writes.lock().unwrap().len(), usize::from(case != "old"));
    if case == "race" {
        crate::trajectory::record_terminal_tool_outcome(&db,"s","one","done",Some("saved"),None,1).await.unwrap();
    }
    clear_chat_running_if_current(&runs, "s", &c).await;
    settle_chat_run_control(&db, &c.run_instance_id).await.unwrap();
    close_failed_writes("s", &c).await;
    drop(c);
    assert_eq!(crate::session_executor_alive("s"), Some(false));
    let status:String = sqlx::query_scalar("SELECT status FROM chat_run_controls WHERE session_id='s'").fetch_one(&db).await.unwrap();
    assert_eq!(status, if case=="cancel" {"cancelled"} else {"completed"});
    let row: (String, Option<String>, Option<String>) = sqlx::query_as("SELECT status,result,error FROM tool_calls WHERE id='s:one'").fetch_one(&db).await.unwrap();
    match case {
        "cancel" => assert_eq!(row, before),
        "old" => assert_eq!(row, ("pending".into(),None,None)),
        "race" => assert_eq!(row, ("done".into(),Some("saved".into()),None)),
        _ => assert_eq!(row, ("error".into(), None, Some(UNKNOWN_WRITE.into()))),
    }
    if case=="sibling" {
        assert!(sqlx::query_scalar::<_,bool>("SELECT status='pending' FROM tool_calls WHERE id='s:other'").fetch_one(&db).await.unwrap());
    }
    if case=="normal" || case=="cancel" {
        db.close().await;
        let reopened=crate::storage::db::connect(&url).await.unwrap();
        assert_eq!(crate::agent::thin_restart::reconcile_interrupted_tool_calls_on_startup(&reopened).await.unwrap(),0);
        assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM messages WHERE role='tool'").fetch_one(&reopened).await.unwrap(),0);
    }
    }
}

async fn settle_chat_run_control(
    pool: &sqlx::SqlitePool,
    run_instance_id: &str,
) -> Result<Option<crate::agent::objective::ObjectiveSnapshot>, AppError> {
    if let Some(cancelled) = consume_requested_chat_cancel(pool, run_instance_id).await? {
        return Ok(Some(cancelled));
    }
    let now = Utc::now().timestamp_millis();
    sqlx::query(
        "UPDATE chat_run_controls
         SET status=CASE
               WHEN status='cancel_requested' THEN 'cancelled'
               ELSE 'completed'
             END,
             settled_at=?, updated_at=?
         WHERE run_instance_id=? AND status IN ('active','cancel_requested')",
    )
    .bind(now)
    .bind(now)
    .bind(run_instance_id)
    .execute(pool)
    .await?;
    settle_finished_turn_provider_episodes(pool, run_instance_id, now).await?;
    Ok(None)
}

/// A run instance spans every model round of one turn, so its settlement is the
/// exact point where the turn's provider episodes stop being needed. Leaving
/// them live outlived their owner and permanently fenced the binding against
/// any later admission, which is how the 2026-08-13 session spun in system
/// recovery forever. Episodes whose evidence is still uncertain stay open for
/// the supervisor to observe.
async fn settle_finished_turn_provider_episodes(
    pool: &sqlx::SqlitePool,
    run_instance_id: &str,
    now: i64,
) -> Result<(), AppError> {
    let Some((session_id, root_turn_id)) = sqlx::query_as::<_, (String, String)>(
        "SELECT session_id, root_turn_id FROM chat_run_controls WHERE run_instance_id=?",
    )
    .bind(run_instance_id)
    .fetch_optional(pool)
    .await?
    else {
        return Ok(());
    };
    if crate::agent::thin::is_thin(pool, &session_id).await {
        return Ok(());
    }
    crate::agent::provider_recovery::ProviderRecoveryStore::new(pool.clone())
        .settle_finished_turn_episodes(&session_id, &root_turn_id, now)
        .await
        .map_err(|error| AppError::Other(error.to_string()))?;
    Ok(())
}

/// Session-scoped acceptance close.
///
/// The session rail only knows the session, but a session accumulates several
/// objectives (this one, plus older failures). Picking "the newest objective"
/// selected an already failed record while the delivered objective kept waiting
/// for acceptance forever. Resolution therefore works on the exact definition of
/// "merged, waiting for acceptance": a unique candidate is used, several
/// candidates fail closed with the list, and an explicit `objective_id` wins.
async fn close_objective_in_pool(
    pool: &sqlx::SqlitePool,
    session_id: &str,
    outcome: &str,
    objective_id: Option<&str>,
) -> anyhow::Result<crate::agent::objective::ObjectiveSnapshot> {
    close_objective_in_pool_with_live_run(pool, session_id, outcome, objective_id, false).await
}

/// M112 (2026-10-18): `live_chat_run` is the in-memory "this session still has a
/// chat control block" fact, and it must not outrank the durable record. A
/// merged task awaiting acceptance is already a finished attempt — the PR is on
/// `main` — so a lingering control block from the orchestrator's own stop must
/// not turn closing it into `task is currently running`. For anything else the
/// guard stays exactly as strict as before: no acceptance close while a run may
/// still be writing.
async fn close_objective_in_pool_with_live_run(
    pool: &sqlx::SqlitePool,
    session_id: &str,
    outcome: &str,
    objective_id: Option<&str>,
    live_chat_run: bool,
) -> anyhow::Result<crate::agent::objective::ObjectiveSnapshot> {
    anyhow::ensure!(outcome == "accepted", "outcome must be accepted");
    let mut tx = crate::storage::db::begin_write(pool).await?;
    let id = match objective_id {
        Some(requested) => {
            let found: Option<(String, Option<String>)> = sqlx::query_as(
                "SELECT status,reached_acceptance FROM objectives WHERE id=? AND session_id=?",
            )
            .bind(requested)
            .bind(session_id)
            .fetch_optional(&mut *tx)
            .await?;
            let (status, reached) = found.ok_or_else(|| {
                anyhow::anyhow!("objective {requested} does not belong to this session")
            })?;
            anyhow::ensure!(
                status == "completed"
                    || (status == "waiting_system" && reached.as_deref() == Some("merged")),
                "objective {requested} is not a merged task awaiting acceptance"
            );
            requested.to_string()
        }
        None => {
            let awaiting: Vec<String> = sqlx::query_scalar(
                "SELECT id FROM objectives WHERE session_id=? AND status='waiting_system' AND reached_acceptance='merged' ORDER BY created_at DESC, rowid DESC",
            )
            .bind(session_id)
            .fetch_all(&mut *tx)
            .await?;
            match awaiting.len() {
                1 => awaiting.into_iter().next().expect("single candidate"),
                0 => sqlx::query_scalar::<_, String>(
                    "SELECT id FROM objectives WHERE session_id=? AND status='completed' ORDER BY completed_at DESC, created_at DESC, rowid DESC LIMIT 1",
                )
                .bind(session_id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| {
                    anyhow::anyhow!("only a merged task awaiting acceptance can be closed")
                })?,
                _ => anyhow::bail!(
                    "multiple merged tasks awaiting acceptance; specify objective_id (candidates: {})",
                    serde_json::to_string(&awaiting)?
                ),
            }
        }
    };
    let (status, reached): (String, Option<String>) =
        sqlx::query_as("SELECT status,reached_acceptance FROM objectives WHERE id=?")
            .bind(&id)
            .fetch_one(&mut *tx)
            .await?;
    anyhow::ensure!(
        status == "completed" || status == "waiting_system",
        "only a merged task awaiting acceptance can be closed"
    );
    if live_chat_run {
        // M112: only a record that is already a finished attempt may be closed
        // while a control block lingers. An unfinished run keeps the strict
        // refusal, exactly as before.
        anyhow::ensure!(
            status == "completed"
                || (status == "waiting_system" && reached.as_deref() == Some("merged")),
            "task is currently running"
        );
    }
    if status != "completed" {
        let now = Utc::now().timestamp_millis();
        let event_id = uuid::Uuid::new_v4().to_string();
        let changed = crate::agent::objective::transition_objective_in_tx(
            &mut tx, &id, "chat_command", "explicit_acceptance", now,
            sqlx::query("UPDATE objectives SET status=?,decision_type='complete',revision=revision+1,requires_user_action=0,failure_code=NULL,recovery_owner=NULL,remediation_id=NULL,next_observation_at=NULL,lease_owner=NULL,lease_expires_at=NULL,attention_request_json=NULL,evidence_ref=?,completed_at=?,updated_at=? WHERE id=? AND status='waiting_system' AND reached_acceptance='merged' AND (lease_expires_at IS NULL OR lease_expires_at<=?)")
                .bind(crate::agent::objective::ObjectiveStatus::Completed.as_str())
                .bind(format!("objective_events:{event_id}")).bind(now).bind(now).bind(&id).bind(now),
        ).await?;
        anyhow::ensure!(changed == 1, "task is currently owned by a running executor");
        sqlx::query("INSERT INTO objective_events (id,objective_id,revision,event_type,status,decision_type,domain,detail_json,created_at) SELECT ?,id,revision,'acceptance_confirmed',status,decision_type,domain,?,? FROM objectives WHERE id=?")
            .bind(&event_id).bind(serde_json::json!({"outcome":outcome,"source":"explicit_acceptance"}).to_string()).bind(now).bind(&id).execute(&mut *tx).await?;
        crate::agent::execution_workspace::mark_objective_terminal_in_tx(&mut tx, &id, now).await?;
    }
    tx.commit().await?;
    crate::agent::objective::ObjectiveStore::new(pool.clone()).get(&id).await?
        .ok_or_else(|| anyhow::anyhow!("objective disappeared"))
}

#[tauri::command]
pub async fn close_objective(
    session_id: String,
    outcome: String,
    objective_id: Option<String>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<crate::agent::objective::ObjectiveSnapshot, AppError> {
    if objective_id.as_deref().is_some_and(|id| id.trim().is_empty()) {
        return Err(AppError::Other(
            "objective_id must be a non-empty string".into(),
        ));
    }
    let live_chat_run = state.chat_cancels.lock().await.contains_key(&session_id);
    let pool = state.db.read().await.clone();
    let objective = close_objective_in_pool_with_live_run(
        &pool,
        &session_id,
        &outcome,
        objective_id.as_deref(),
        live_chat_run,
    )
    .await
    .map_err(|error| AppError::Other(error.to_string()))?;
    publish_committed_objective_transition(&app, &objective).await?;
    Ok(objective)
}

#[tauri::command]
pub async fn turn_view(session_id: String, state: State<'_, AppState>) -> Result<crate::agent::turn_view::TurnView, AppError> {
    let pool = state.db.read().await.clone();
    Ok(crate::agent::turn_view::read(&pool, &session_id).await?)
}

#[tauri::command]
pub async fn is_chat_running(
    session_id: String,
    state: State<'_, AppState>,
) -> Result<bool, AppError> {
    if state.chat_cancels.lock().await.contains_key(&session_id) {
        return Ok(true);
    }
    let pool = state.db.read().await.clone();
    if crate::agent::thin::is_thin(&pool, &session_id).await {
        // Waiting objectives and persisted projections are not live ownership.
        return Ok(sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM chat_run_controls WHERE session_id=? AND created_process_instance=? AND status IN ('active','cancel_requested'))")
            .bind(&session_id).bind(crate::agent::objective::current_process_instance()).fetch_one(&pool).await?);
    }
    has_progressing_system_chat_run(&pool, &session_id).await
}

async fn has_progressing_system_chat_run(
    pool: &sqlx::SqlitePool,
    session_id: &str,
) -> Result<bool, AppError> {
    let system_owned: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM objectives objective
         WHERE objective.session_id=? AND objective.root_turn_id IS NOT NULL
           AND objective.status IN ('active','waiting_system')
           AND NOT (objective.status='waiting_system'
                    AND objective.failure_code IN ('technical_recovery_exhausted', ?))
           AND (objective.status='active'
                OR objective.next_observation_at > ?
                OR EXISTS (SELECT 1 FROM objective_remediations remediation
                           WHERE remediation.objective_id=objective.id
                             AND remediation.status='claimed'
                             AND remediation.lease_expires_at > ?))",
    )
    .bind(session_id)
    .bind(crate::agent::objective::DELIVERED_AWAITING_CI)
    .bind(Utc::now().timestamp_millis())
    .bind(Utc::now().timestamp_millis())
    .fetch_one(pool)
    .await?;
    Ok(system_owned > 0)
}

async fn clear_chat_running_if_current(
    chat_cancels: &crate::ChatCancelMap,
    session_id: &str,
    completed_control: &Arc<crate::ChatRunControl>,
) {
    let mut flags = chat_cancels.lock().await;
    if flags
        .get(session_id)
        .is_some_and(|current| Arc::ptr_eq(current, completed_control))
    {
        flags.remove(session_id);
        crate::unregister_session_executor(session_id, completed_control);
        drop(flags);
        crate::agent::persistence::close_failed_writes(session_id, completed_control).await;
    }
}

#[tokio::test]
async fn dot027h_concurrent_resume_admission() {
    let active = crate::ChatCancelMap::default();
    let reserved = std::sync::atomic::AtomicBool::new(false);
    let wake = || admit_chat_run(&active, &reserved, "dot027h-race", Arc::new(crate::ChatRunControl::pending()));
    let (timer, restart) = tokio::join!(wake(), wake());
    assert_ne!(timer.is_ok(), restart.is_ok());
    assert_eq!(active.lock().await.len(), 1);
}

async fn admit_chat_run(
    chat_cancels: &crate::ChatCancelMap,
    update_restart_reserved: &std::sync::atomic::AtomicBool,
    session_id: &str,
    control: Arc<crate::ChatRunControl>,
) -> Result<(), AppError> {
    let mut active = chat_cancels.lock().await;
    if update_restart_reserved.load(Ordering::SeqCst) {
        return Err(AppError::Other(
            "应用更新已进入安全重启阶段，请等待自动恢复工作区".into(),
        ));
    }
    if active.contains_key(session_id) {
        return Err(AppError::Other("CHAT_RUN_BUSY".into()));
    }
    crate::register_session_executor(session_id, &control);
    active.insert(session_id.to_string(), control);
    Ok(())
}

/// Synthetic executable acceptance: a real desktop transport waits on HTTP while
/// the production heartbeat derivation and startup/heartbeat selector run.
#[cfg(not(test))]
pub(crate) async fn thin_executor_liveness_smoke() -> anyhow::Result<serde_json::Value> {
    use std::io::{Read, Write};
    use std::time::Duration;
    let fixture = tempfile::tempdir()?;
    let pool = crate::storage::db::connect("sqlite::memory:").await?;
    let session = format!("synthetic-liveness-{}", Uuid::new_v4());
    sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,permission_mode,created_at,updated_at,delivery_mode) VALUES (?,'synthetic',?,'synthetic-model','trusted',1,1,'thin')")
        .bind(&session).bind(fixture.path().to_string_lossy().as_ref()).execute(&pool).await?;
    let control = Arc::new(crate::ChatRunControl::pending());
    let runs: crate::ChatCancelMap = Default::default();
    admit_chat_run(&runs, &std::sync::atomic::AtomicBool::new(false), &session, control.clone()).await
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    let admission = admit_persisted_chat_turn(&pool, &control, &session, None, "只读回答 synthetic greeting，不需要编程或交付。")
        .await.map_err(|error| anyhow::anyhow!(error.to_string()))?;
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let base = format!("http://{}", listener.local_addr()?);
    listener.set_nonblocking(true)?;
    let (arrived_tx, arrived_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let tool_command = if cfg!(windows) {
        "Start-Sleep -Seconds 3; Write-Output 'Synthetic greeting complete.'"
    } else {
        "sleep 3; printf 'Synthetic greeting complete.\\n'"
    };
    let server = std::thread::spawn(move || -> anyhow::Result<()> {
        let mut arrived_tx = Some(arrived_tx);
        for round in 0..2 {
        let deadline = std::time::Instant::now() + Duration::from_secs(45);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    anyhow::ensure!(std::time::Instant::now() < deadline, "model request never arrived");
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => return Err(error.into()),
            }
        };
        // A cold Windows runner can be slow to hand the first request over. The
        // fixture must keep reading within its own deadline instead of abandoning
        // a request that is merely slow — otherwise the client only sees an opaque
        // transport error ("channel closed"/"error sending request") and the real
        // cause is lost.
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut request = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let count = match stream.read(&mut chunk) {
                Ok(count) => count,
                Err(error) if matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                    anyhow::ensure!(std::time::Instant::now() < deadline, "model request body never completed");
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            anyhow::ensure!(count > 0, "truncated model request");
            request.extend_from_slice(&chunk[..count]);
            if let Some(end) = request.windows(4).position(|part| part == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&request[..end]);
                let length = headers.lines().find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    if key.eq_ignore_ascii_case("content-length") { value.trim().parse::<usize>().ok() } else { None }
                }).unwrap_or(0);
                if request.len() >= end + 4 + length { break; }
            }
        }
        if round == 0 {
            let _ = arrived_tx.take().expect("first request").send(());
            release_rx.recv_timeout(Duration::from_secs(30))?;
            let delta = serde_json::json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"synthetic-fetch","type":"function","function":{"name":"bash","arguments":serde_json::json!({"command":tool_command,"description":"synthetic read-only liveness wait","timeout_sec":15}).to_string()}}]},"finish_reason":null}]});
            let body = format!("data: {delta}\n\ndata: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n");
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body)?;
            continue;
        }
        let body = "data: {\"id\":\"synthetic\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Synthetic greeting complete.\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body)?;
        }
        Ok(())
    });
    let history = crate::storage::load_agent_history(&pool, &session).await?;
    let sink = Arc::new(crate::agent::events::CollectingEventSink::new());
    let mut agent = crate::agent::AgentLoop::new_headless(
        sink.clone(), pool.clone(), session.clone(),
        "synthetic-endpoint".into(), "synthetic-model".into(), base, "synthetic-key".into(),
        crate::config::settings::ApiStyle::Openai, fixture.path().to_path_buf(),
        Arc::new(tokio::sync::RwLock::new(crate::config::settings::Settings::default())),
        Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
        Arc::new(crate::mcp::McpManager::new()), None, crate::agent::AgentMode::Interactive,
    ).with_cancel(control.cancel.clone());
    let runner = tokio::spawn(async move { agent.run(history).await });
    tokio::time::timeout(Duration::from_secs(60), arrived_rx)
        .await
        .map_err(|_| anyhow::anyhow!("first model request never arrived"))?
        .map_err(|_| anyhow::anyhow!("synthetic provider thread exited before the first model request"))?;
    for _ in 0..3 {
        anyhow::ensure!(!runner.is_finished(), "model wait was not exercised");
        let state = crate::agent::thin_derive::refresh(&pool, &session).await?;
        anyhow::ensure!(state.state == crate::agent::thin_state::SessionState::Running, "heartbeat ended a live model wait");
        for grace in [0, crate::agent::thin_restart::RUNNING_WITHOUT_EXECUTOR_GRACE_MS] {
            let selected = crate::agent::thin_restart::running_without_executor(
                &pool, Utc::now().timestamp_millis() + 3_600_000, grace,
                |id| crate::session_executor_alive(id) != Some(false),
            ).await?;
            anyhow::ensure!(!selected.contains(&session), "recovery selected a live model wait");
        }
        anyhow::ensure!(!control.cancel.load(Ordering::SeqCst), "heartbeat cancelled the run");
    }
    release_tx.send(())?;
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if sink.events().iter().any(|event| matches!(event,
                crate::openrouter::types::StreamEvent::ToolCallStart { name, .. } if name == "bash")) { break; }
            anyhow::ensure!(!runner.is_finished(), "run ended before tool wait: {:?}", sink.events());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok::<_, anyhow::Error>(())
    }).await??;
    for _ in 0..3 {
        anyhow::ensure!(!runner.is_finished(), "tool wait was not exercised");
        anyhow::ensure!(crate::agent::thin_derive::refresh(&pool, &session).await?.state == crate::agent::thin_state::SessionState::Running, "heartbeat ended tool wait");
        for grace in [0, crate::agent::thin_restart::RUNNING_WITHOUT_EXECUTOR_GRACE_MS] {
            let selected = crate::agent::thin_restart::running_without_executor(&pool,
                Utc::now().timestamp_millis() + 3_600_000, grace,
                |id| crate::session_executor_alive(id) != Some(false)).await?;
            anyhow::ensure!(!selected.contains(&session), "recovery selected live tool wait");
        }
        anyhow::ensure!(!control.cancel.load(Ordering::SeqCst), "heartbeat cancelled tool wait");
    }
    let outcome = tokio::time::timeout(Duration::from_secs(45), runner).await??
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    anyhow::ensure!(outcome.final_text == "Synthetic greeting complete.", "wrong final answer: {:?}", outcome.final_text);
    server.join().map_err(|_| anyhow::anyhow!("fixture server panicked"))??;
    crate::agent::thin_state::settle_final(&pool, &session, &admission.root_turn_id, None).await?;
    clear_chat_running_if_current(&runs, &session, &control).await;
    let state = crate::agent::thin_derive::refresh(&pool, &session).await?;
    anyhow::ensure!(state.state == crate::agent::thin_state::SessionState::Ended, "answer did not settle");
    let answers: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE session_id=? AND role='assistant' AND content='Synthetic greeting complete.'")
        .bind(&session).fetch_one(&pool).await?;
    anyhow::ensure!(answers == 1, "expected exactly one persisted answer, got {answers}");
    let tool_results: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE session_id=? AND role='tool' AND content LIKE '%Synthetic greeting complete.%'")
        .bind(&session).fetch_one(&pool).await?;
    anyhow::ensure!(tool_results == 1, "real bash result was not persisted");
    Ok(serde_json::json!({"ok":true,"model_transport":"real_http_sse_synthetic_provider","heartbeat_ticks":6,"startup_and_heartbeat_scans":12,"final_state":"ended","answers":answers,"dispatch_exercised":false,"tool_wait_exercised":true,"bash_results":tool_results}))
}

fn chat_settlement_status(objective: &crate::agent::objective::ObjectiveSnapshot) -> &'static str {
    use crate::agent::objective::{ObjectiveStatus, TECHNICAL_RECOVERY_EXHAUSTED};
    if objective.status == ObjectiveStatus::Failed
        && objective.failure_code.as_deref() == Some(TECHNICAL_RECOVERY_EXHAUSTED)
    {
        return "objective_failed";
    }
    match objective.status {
        ObjectiveStatus::Completed => "completed",
        ObjectiveStatus::Cancelled => "cancelled",
        ObjectiveStatus::Failed => "objective_failed",
        ObjectiveStatus::WaitingCoreInput
        | ObjectiveStatus::WaitingAuthorization
        | ObjectiveStatus::WaitingBusinessDecision => "waiting_user",
        ObjectiveStatus::Active
        | ObjectiveStatus::WaitingSystem
        | ObjectiveStatus::LegacyOrphan => "waiting_system",
    }
}

// LegacyOrphan retires the old objective, but only a committed PR receipt
// proves that this particular turn also ended. Keep every other legacy wait.
pub(crate) async fn committed_chat_settlement_status(
    db: &sqlx::SqlitePool,
    session: &str,
    root: &str,
    objective: &crate::agent::objective::ObjectiveSnapshot,
) -> &'static str {
    if objective.status != crate::agent::objective::ObjectiveStatus::LegacyOrphan
        || objective.session_id.as_deref() != Some(session)
        || objective.root_turn_id.as_deref() != Some(root)
    {
        return chat_settlement_status(objective);
    }
    let status = sqlx::query_scalar::<_, String>(
        "SELECT t.status FROM chat_turn_state t
         JOIN objectives o ON o.id=t.objective_id AND o.session_id=t.session_id AND o.root_turn_id=t.root_turn_id
         JOIN messages m ON m.id=t.visible_final_message_id AND m.session_id=t.session_id AND m.role='assistant'
         JOIN delivery_run_events e ON e.id='settled:'||substr(m.id,length('pr-observed:')+1)
         JOIN delivery_runs r ON r.id=e.run_id AND r.session_id=t.session_id
            AND r.root_turn_id=t.root_turn_id AND r.objective_id=t.objective_id
         WHERE t.session_id=?1 AND t.root_turn_id=?2 AND t.objective_id=?3
           AND o.status='legacy_orphan' AND o.revision=?4
           AND t.objective_revision=?4 AND t.terminal_revision=?4 AND t.completed_at IS NOT NULL
           AND t.recent_activity_kind='thin_ended' AND t.visible_final_kind='assistant_final'
           AND m.id GLOB 'pr-observed:?*' AND e.event_kind='thin_pr_settled'
           AND r.run_kind='thin_pr_read_only' AND r.status=t.status AND e.status=t.status AND e.stage=r.stage",
    )
    .bind(session).bind(root).bind(&objective.id).bind(objective.revision)
    .fetch_optional(db).await;
    match status.as_ref().map(|value| value.as_deref()) {
        Ok(Some("completed")) => "completed",
        Ok(Some("failed")) => "system_incident",
        _ => chat_settlement_status(objective),
    }
}

fn emit_chat_turn_settled(
    app: &AppHandle,
    event_name: &str,
    control: &crate::ChatRunControl,
    root_turn_id: Option<&str>,
    objective_id: Option<&str>,
    status: &str,
) {
    app.emit(
        event_name,
        StreamEvent::TurnSettled {
            run_instance_id: control.run_instance_id.clone(),
            root_turn_id: root_turn_id.map(str::to_string),
            objective_id: objective_id.map(str::to_string),
            status: status.to_string(),
        },
    )
    .ok();
}

async fn committed_chat_projection_is_current(
    db: &sqlx::SqlitePool,
    root_turn_id: &str,
    objective: &crate::agent::objective::ObjectiveSnapshot,
) -> Result<bool, AppError> {
    Ok(sqlx::query_scalar::<_, i64>(
        "SELECT 1
         FROM chat_turn_state turn
         JOIN objectives current ON current.id=turn.objective_id
         WHERE turn.root_turn_id=? AND turn.objective_id=?
           AND turn.terminal_revision=?
           AND current.revision=? AND current.status=?
         LIMIT 1",
    )
    .bind(root_turn_id)
    .bind(&objective.id)
    .bind(objective.revision)
    .bind(objective.revision)
    .bind(objective.status.as_str())
    .fetch_optional(db)
    .await?
    .is_some())
}

/// Publish a terminal Objective transition that was committed by the recovery
/// supervisor outside any foreground Chat run. The durable transaction is the
/// authority; this post-commit event only brings the currently-open WebView to
/// the same state. Replaying it is safe because both projections carry the
/// committed root/objective revision.
pub(crate) async fn publish_committed_objective_transition(
    app: &AppHandle,
    objective: &crate::agent::objective::ObjectiveSnapshot,
) -> Result<(), AppError> {
    let session_id = objective
        .session_id
        .as_deref()
        .ok_or_else(|| AppError::Other("committed Chat transition has no session".into()))?;
    let root_turn_id = objective
        .resume_cursor
        .as_deref()
        .or(objective.root_turn_id.as_deref())
        .ok_or_else(|| AppError::Other("committed Chat transition has no root turn".into()))?;
    let state = app
        .try_state::<AppState>()
        .ok_or_else(|| AppError::Other("application state is unavailable".into()))?;
    let pool = state.db.read().await.clone();
    let event_name = format!("stream:{session_id}");
    project_chat_objective(&pool, app, &event_name, root_turn_id, objective).await?;
    if !committed_chat_projection_is_current(&pool, root_turn_id, objective).await? {
        tracing::debug!(
            objective_id = %objective.id,
            objective_revision = objective.revision,
            root_turn_id,
            "did not publish a stale supervisor settlement after the Objective advanced"
        );
        return Ok(());
    }
    app.emit(
        &event_name,
        StreamEvent::TurnSettled {
            run_instance_id: format!(
                "objective-supervisor:{}:{}",
                objective.id, objective.revision
            ),
            root_turn_id: Some(root_turn_id.to_string()),
            objective_id: Some(objective.id.clone()),
            status: committed_chat_settlement_status(&pool, session_id, root_turn_id, objective)
                .await.to_string(),
        },
    )
    .map_err(|error| {
        AppError::Other(format!(
            "failed to publish committed Chat settlement: {error}"
        ))
    })?;
    Ok(())
}

/// Await the actual agent future through a JoinHandle so panics and runtime
/// cancellation cannot disappear when the outer fire-and-forget task is
/// detached from the command response.
#[derive(Debug, Clone)]
struct ChatFailure {
    text: String,
    dispatch: bool,
}
impl ChatFailure {
    fn directory_conflict(&self) -> bool {
        self.dispatch && self.text == turn_directory::CONFLICT
    }

    // Only an atomically stopped turn is settled. Preparing an upload or
    // rolling back a failed claim can surface the same error without a stop.
    async fn committed_steer_stop(
        &self,
        db: &sqlx::SqlitePool,
        turn: turn_directory::Turn<'_>,
    ) -> sqlx::Result<bool> {
        if self.text != attachment_staging::UNVERIFIED {
            return Ok(false);
        }
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM chat_turn_state WHERE root_turn_id=? AND session_id=?
             AND objective_id=? AND completed_at IS NOT NULL AND terminal_reason=?)",
        )
        .bind(turn.root).bind(turn.session).bind(turn.objective).bind(&self.text)
        .fetch_one(db).await
    }

    async fn committed_legacy_steer_stop(
        &self, db: &sqlx::SqlitePool, root: &str, objective: &crate::agent::objective::ObjectiveSnapshot,
    ) -> sqlx::Result<bool> {
        if self.text != attachment_staging::UNVERIFIED
            || objective.status != crate::agent::objective::ObjectiveStatus::Failed
            || objective.failure_code.as_deref() != Some(attachment_staging::LEGACY_STEER_REJECTED)
        {
            return Ok(false);
        }
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM chat_turn_state t JOIN sessions s ON s.id=t.session_id
             WHERE s.delivery_mode='legacy' AND t.session_id=? AND t.root_turn_id=? AND t.objective_id=?
               AND t.terminal_revision=? AND t.completed_at IS NOT NULL AND t.terminal_reason=?)"
        ).bind(objective.session_id.as_deref()).bind(root).bind(&objective.id)
            .bind(objective.revision).bind(&self.text).fetch_one(db).await
    }
}
impl std::ops::Deref for ChatFailure {
    type Target = str;
    fn deref(&self) -> &str { &self.text }
}
impl std::fmt::Display for ChatFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(&self.text) }
}
impl From<AppError> for ChatFailure {
    fn from(error: AppError) -> Self {
        Self { dispatch: false, text: error.to_string() }
    }
}
impl From<crate::agent::ChatRunError> for ChatFailure {
    fn from(error: crate::agent::ChatRunError) -> Self {
        let dispatch = matches!(error, crate::agent::ChatRunError::Loop(codefactory_agent_loop::run::LoopError::Tool(_)));
        Self { dispatch, text: error.into_app_error().to_string() }
    }
}
async fn supervise_chat_task<F, T, E>(future: F) -> Result<T, ChatFailure>
where
    E: Into<ChatFailure> + Send + 'static,
    F: std::future::Future<Output = Result<T, E>> + Send + 'static,
    T: Send + 'static,
{
    match tokio::spawn(future).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(error.into()),
        Err(join_error) => Err(ChatFailure { text: format!("后台执行异常:{join_error}"), dispatch: false }),
    }
}

#[tokio::test]
async fn dot024d_dispatch_preserves_reason_without_storage_reclassification() {
    for text in [uuid::Uuid::new_v4().to_string(), crate::storage::db::LOCAL_STORE_CONTENDED.to_owned()] {
        let message = text.clone();
        let failure = supervise_chat_task(async move {
            Err::<(), _>(crate::agent::ChatRunError::Loop(codefactory_agent_loop::run::LoopError::Tool(
                codefactory_agent_loop::tool::ToolError { message },
            )))
        }).await.unwrap_err();
        let legacy: AppError = codefactory_agent_loop::run::LoopError::Tool(
            codefactory_agent_loop::tool::ToolError { message: text.clone() },
        ).into();
        assert!(matches!(legacy, AppError::Other(ref reason) if reason == &text));
        assert!(failure.dispatch);
        assert_eq!(failure.to_string(), text);
    }
}

pub(crate) fn explicitly_requests_live_acceptance(content: &str) -> bool {
    let normalized = content.to_ascii_lowercase();
    ["本任务要求真机验收", "本任务要求真机验证", "要求上线验证", "acceptance: live_verification", "ceiling: through_release", "ceiling: released"]
        .iter().any(|cue| normalized.contains(cue))
}

fn chat_requested_acceptance(kind: crate::agent::objective::ObjectiveKind, content: &str) -> &'static str {
    if kind == crate::agent::objective::ObjectiveKind::Delivery
        && content.to_ascii_lowercase().contains("ceiling: merged") {
        "merged"
    } else { requested_acceptance(kind) }
}

fn chat_objective_kind(
    capability: crate::agent::TurnCapability,
    content: &str,
) -> crate::agent::objective::ObjectiveKind {
    use crate::agent::objective::ObjectiveKind;
    match capability {
        crate::agent::TurnCapability::StrictReadOnly | crate::agent::TurnCapability::ReviewOnly => {
            ObjectiveKind::Informational
        }
        crate::agent::TurnCapability::Implement => ObjectiveKind::LocalMutation,
        crate::agent::TurnCapability::Deliver => {
            let explicit_live = explicitly_requests_live_acceptance(content);
            if explicit_live
            {
                ObjectiveKind::Live
            } else {
                ObjectiveKind::Delivery
            }
        }
    }
}

fn requested_acceptance(kind: crate::agent::objective::ObjectiveKind) -> &'static str {
    use crate::agent::objective::ObjectiveKind;
    match kind {
        ObjectiveKind::Informational => "informational_answer",
        ObjectiveKind::LocalMutation => "validated_change",
        ObjectiveKind::Delivery => "delivery_receipt",
        ObjectiveKind::Live => "live_verification",
        ObjectiveKind::LegacyOrphan => "legacy_reconciliation",
    }
}

/// How one durable Objective presents itself on the transport turn.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ChatTurnProjection {
    phase: &'static str,
    activity_kind: &'static str,
    activity_label: &'static str,
    /// `Some` once the turn has stopped moving on its own — either a terminal
    /// objective, or system-owned recovery that ran out of budget.
    terminal_reason: Option<&'static str>,
}

fn chat_turn_projection(
    objective: &crate::agent::objective::ObjectiveSnapshot,
) -> ChatTurnProjection {
    use crate::agent::objective::{ObjectiveStatus, TECHNICAL_RECOVERY_EXHAUSTED};
    // Every system-owned route was tried and none worked: the turn is over.
    // It must not keep presenting itself as still recovering, and it must not
    // ask the user for anything — the answer is a plain-language failure
    // summary written into the conversation.
    let recovery_exhausted = objective.status == ObjectiveStatus::Failed
        && objective.failure_code.as_deref() == Some(TECHNICAL_RECOVERY_EXHAUSTED);
    let (phase, activity_kind, activity_label) = match objective.status {
        ObjectiveStatus::Completed => ("finalizing", "objective_completed", "目标证据已满足"),
        ObjectiveStatus::Cancelled => ("finalizing", "objective_cancelled", "已按用户要求停止"),
        ObjectiveStatus::Failed => (
            "finalizing",
            "objective_failed",
            "这件事没做成，已把试过的办法和保留下来的改动写给你",
        ),
        ObjectiveStatus::WaitingSystem
            if objective.failure_code.as_deref()
                == Some(crate::agent::objective::DELIVERED_AWAITING_CI) =>
        {
            (
                "finalizing",
                "delivery_awaiting_ci",
                "改动已交付，等待检查结果",
            )
        }
        ObjectiveStatus::WaitingSystem => ("recovering", "system_recovery", "系统正在恢复并续接"),
        ObjectiveStatus::WaitingCoreInput => ("waiting", "core_input_required", "需要补充核心输入"),
        ObjectiveStatus::WaitingAuthorization => {
            ("waiting", "authorization_required", "等待必要授权")
        }
        ObjectiveStatus::WaitingBusinessDecision => {
            ("waiting", "business_decision_required", "等待业务决策")
        }
        ObjectiveStatus::Active => ("working", "objective_active", "系统正在继续处理"),
        ObjectiveStatus::LegacyOrphan => (
            "recovering",
            "legacy_reconciliation",
            "系统正在核对历史工作",
        ),
    };
    ChatTurnProjection {
        phase,
        activity_kind,
        activity_label,
        terminal_reason: if recovery_exhausted {
            Some("objective_failed")
        } else if objective.status.is_terminal() {
            Some(objective.decision_type.as_str())
        } else {
            None
        },
    }
}

// The thin authority has already committed the projection. Read the
// original revision for the desktop event without rewriting a newer turn.
pub(crate) async fn persisted_pr_wait(
    db: &sqlx::SqlitePool, root: &str, objective: &str, revision: i64,
) -> sqlx::Result<Option<(i64,String,String,i64)>> {
    sqlx::query_as(
        "SELECT revision,recent_activity_label,waiting_reason,updated_at FROM chat_turn_state
         WHERE root_turn_id=? AND objective_id=? AND objective_revision=?
           AND terminal_revision IS NULL AND status='waiting'
           AND recent_activity_kind='thin_waiting_wake' AND terminal_reason='thin_pr_observation'"
    ).bind(root).bind(objective).bind(revision).fetch_optional(db).await
}

async fn project_chat_objective(
    db: &sqlx::SqlitePool,
    app: &AppHandle,
    event_name: &str,
    root_turn_id: &str,
    objective: &crate::agent::objective::ObjectiveSnapshot,
) -> Result<(), AppError> {
    if let Some(event) = persist_chat_objective_projection(db, root_turn_id, objective).await? {
        app.emit(event_name, event).ok();
    }
    Ok(())
}

pub(crate) async fn persist_chat_objective_projection(
    db: &sqlx::SqlitePool,
    root_turn_id: &str,
    objective: &crate::agent::objective::ObjectiveSnapshot,
) -> Result<Option<StreamEvent>, AppError> {
    let now = Utc::now().timestamp_millis();
    let ChatTurnProjection {
        mut phase,
        mut activity_kind,
        mut activity_label,
        terminal_reason,
    } = chat_turn_projection(objective);
    if let Some(session) = objective.session_id.as_deref() {
        if crate::agent::thin::is_thin(db, session).await {
            use crate::agent::objective::ObjectiveStatus;
            if objective.status == ObjectiveStatus::WaitingSystem {
                let parked = persisted_pr_wait(db, root_turn_id, &objective.id, objective.revision).await?;
                let (kind, wait) = if parked.is_none() && objective.root_turn_id.as_deref() == Some(root_turn_id) {
                    // The observer still needs the loop's pre-park marker to close a revoked wait.
                    ("tool_recovery_waiting", crate::tools::delivery::PrObservationChange::deferred_pr_wait(
                        db, session, root_turn_id, &objective.id, objective.revision,
                    ).await?)
                } else {
                    ("thin_waiting_wake", parked)
                };
                if let Some((revision, label, reason, updated_at)) = wait {
                    return Ok(Some(StreamEvent::TurnActivityUpdated {
                        root_turn_id: root_turn_id.into(), revision, phase: "waiting".into(),
                        status: "waiting".into(), recent_activity_kind: kind.into(),
                        recent_activity_label: label, waiting_reason: Some(reason), updated_at,
                        terminal_reason: Some("thin_pr_observation".into()),
                        objective_id: Some(objective.id.clone()), objective_status: Some(objective.status.as_str().into()),
                        recovery_owner: None, next_observation_at: None, last_progress_at: objective.last_progress_at,
                    }));
                }
            }
            let projected = match objective.status {
                ObjectiveStatus::Active => ("working", "thin_running", "运行中"),
                ObjectiveStatus::WaitingSystem => ("waiting", "thin_waiting_wake", "等唤醒"),
                ObjectiveStatus::WaitingCoreInput | ObjectiveStatus::WaitingAuthorization | ObjectiveStatus::WaitingBusinessDecision => ("waiting", "thin_waiting_user", "等用户"),
                _ => ("finalizing", "thin_ended", "已结束；原因与成果见本会话记录"),
            };
            (phase, activity_kind, activity_label) = projected;
            if let Some(attention) = objective.attention_request.as_ref() {
                activity_label = &attention.prompt;
            }
        }
    }
    let waiting_reason = objective
        .failure_code
        .as_deref()
        .or(objective.request_key.as_deref())
        .or(objective.decision_key.as_deref());
    let completed_at = terminal_reason.is_some().then_some(now);
    // A stopped thin turn keeps its Objective active for subsequent requests.
    // Check both durable records in the UPDATE so a late projection cannot
    // erase this turn's completion or emit a new running event for it.
    let revision: Option<i64> = sqlx::query_scalar(
        "UPDATE chat_turn_state SET revision=revision+1, phase=?, status=?,
           recent_activity_kind=?, recent_activity_label=?, waiting_reason=?,
           updated_at=?,
           completed_at=CASE WHEN terminal_revision IS NULL THEN ? ELSE completed_at END,
           terminal_reason=CASE WHEN terminal_revision IS NULL THEN ? ELSE terminal_reason END,
           objective_revision=?
         WHERE root_turn_id=? AND objective_id=?
           AND terminal_revision IS NULL
           AND (completed_at IS NULL OR terminal_reason IS NOT 'tool_result_unknown')
           AND NOT (
             ?='thin_running' AND completed_at IS NOT NULL AND (
               (status IS 'failed_internal' AND terminal_reason IS 'model_output_incomplete')
               OR (recent_activity_kind IS 'thin_ended' AND EXISTS (
                 SELECT 1 FROM thin_session_state stopped
                 WHERE stopped.session_id=chat_turn_state.session_id AND stopped.state='ended'
                   AND stopped.failure_signature='round_stopped' AND stopped.reason=chat_turn_state.terminal_reason
               ))
             )
           )
           AND EXISTS (
             SELECT 1 FROM objectives current
             WHERE current.id=? AND current.revision=? AND current.status=?
           )
         RETURNING revision",
    )
    .bind(phase)
    .bind(objective.status.as_str())
    .bind(activity_kind)
    .bind(activity_label)
    .bind(waiting_reason)
    .bind(now)
    .bind(completed_at)
    .bind(terminal_reason)
    .bind(objective.revision)
    .bind(root_turn_id)
    .bind(&objective.id)
    .bind(activity_kind)
    .bind(&objective.id)
    .bind(objective.revision)
    .bind(objective.status.as_str())
    .fetch_optional(db)
    .await?;
    let revision = if let Some(revision) = revision {
        revision
    } else if let Some((revision, status, kind, label, reason, updated_at, is_pr)) =
        sqlx::query_as::<_, (i64, String, Option<String>, Option<String>, Option<String>, i64, bool)>(
        "SELECT turn.revision,turn.status,turn.recent_activity_kind,turn.recent_activity_label,
                turn.terminal_reason,turn.updated_at,coalesce(turn.visible_final_message_id LIKE 'pr-observed:%',0)
         FROM chat_turn_state turn
         WHERE turn.root_turn_id=? AND turn.objective_id=?
           AND turn.terminal_revision=?
           AND EXISTS (
             SELECT 1 FROM objectives current
             WHERE current.id=? AND current.revision=? AND current.status=?
           )",
    )
    .bind(root_turn_id)
    .bind(&objective.id)
    .bind(objective.revision)
    .bind(&objective.id)
    .bind(objective.revision)
    .bind(objective.status.as_str())
    .fetch_optional(db)
    .await?
    {
        tracing::debug!(
            root_turn_id,
            objective_revision = objective.revision,
            "published an already-persisted terminal projection without rewriting it"
        );
        // The objective records legacy closeout. The turn owns the PR outcome.
        if is_pr && kind.as_deref() == Some("thin_ended") && matches!(status.as_str(), "failed" | "completed") {
            return Ok(Some(StreamEvent::TurnActivityUpdated {
                root_turn_id: root_turn_id.into(), revision, phase: "finalizing".into(), status,
                recent_activity_kind: "thin_ended".into(), recent_activity_label: label.unwrap_or_default(),
                waiting_reason: None, updated_at, terminal_reason: reason,
                objective_id: Some(objective.id.clone()), objective_status: Some(objective.status.as_str().into()),
                recovery_owner: None, next_observation_at: None, last_progress_at: objective.last_progress_at,
            }));
        }
        revision
    } else {
        tracing::debug!(
            objective_id = %objective.id,
            objective_revision = objective.revision,
            objective_status = %objective.status.as_str(),
            "ignored stale Chat projection after Objective advanced"
        );
        return Ok(None);
    };
    Ok(Some(StreamEvent::TurnActivityUpdated {
        root_turn_id: root_turn_id.to_string(),
        revision,
        phase: phase.into(),
        status: objective.status.as_str().into(),
        recent_activity_kind: activity_kind.into(),
        recent_activity_label: activity_label.into(),
        waiting_reason: waiting_reason.map(str::to_string),
        updated_at: now,
        terminal_reason: terminal_reason.map(str::to_string),
        objective_id: Some(objective.id.clone()),
        objective_status: Some(objective.status.as_str().into()),
        recovery_owner: objective.recovery_owner.clone(),
        next_observation_at: objective.next_observation_at,
        last_progress_at: objective.last_progress_at,
    }))
}

async fn settle_chat_objective_from_outcome(
    db: &sqlx::SqlitePool,
    app: &AppHandle,
    event_name: &str,
    objective_id: &str,
    expected_revision: i64,
    root_turn_id: &str,
    outcome: &codefactory_agent_loop::run::RunOutcome,
    mutation_permit: Option<&codefactory_agent_loop::tool::MutationPermit>,
) -> Result<crate::agent::objective::ObjectiveSnapshot, AppError> {
    let revised = apply_chat_objective_outcome(
        db,
        objective_id,
        expected_revision,
        root_turn_id,
        outcome,
        mutation_permit,
    )
    .await?;
    project_chat_objective(db, app, event_name, root_turn_id, &revised).await?;
    Ok(revised)
}

pub(crate) async fn apply_chat_objective_outcome(
    db: &sqlx::SqlitePool,
    objective_id: &str,
    expected_revision: i64,
    root_turn_id: &str,
    outcome: &codefactory_agent_loop::run::RunOutcome,
    mutation_permit: Option<&codefactory_agent_loop::tool::MutationPermit>,
) -> Result<crate::agent::objective::ObjectiveSnapshot, AppError> {
    let store = crate::agent::objective::ObjectiveStore::new(db.clone());
    let current = store
        .get(objective_id)
        .await
        .map_err(|error| AppError::Other(error.to_string()))?
        .ok_or_else(|| AppError::Other(format!("objective {objective_id} missing")))?;
    if current.status.is_terminal() {
        return Ok(current);
    }
    // A persisted, owner-bound PR observation is a wait, not a technical
    // interruption. Never infer this from text, a PR link or the model.
    if outcome.stop_reason == codefactory_agent_loop::run::StopReason::PlatformIncident
        && current.revision == expected_revision && mutation_permit.is_none()
        && current.root_turn_id.as_deref() == Some(root_turn_id)
    {
        if let Some(phase) = crate::tools::delivery::park_pr_observation(db, &current)
            .await.map_err(|e| AppError::Other(e.to_string()))?
        {
            if phase == crate::tools::delivery::PrObservationPhase::Waiting {
                let mut view = current;
                view.status = crate::agent::objective::ObjectiveStatus::WaitingSystem;
                return Ok(view);
            }
            // A revoked registration was already closed in the same transaction.
            return store.get(objective_id).await
                .map_err(|e| AppError::Other(e.to_string()))?
                .ok_or_else(|| AppError::Other(format!("objective {objective_id} missing")));
        }
    }
    // R1/R2/R7: a thin final answer settles the four-state authority directly.
    // No legacy decision, remediation or recovery row is written, and the
    // answer already exists once in the transcript.
    if let Some(session) = current.session_id.as_deref() {
        if crate::agent::thin::is_thin(db, session).await {
            // 阶段 2 P0/R1: the settlement decision lives in exactly one place
            // (`thin_state::settle_outcome`). A run that already produced a
            // final answer — including a bounded `Blocked` stop — ends the
            // session; only a run with no answer at all counts as a technical
            // failure, so a final answer can never leave the row `running`.
            let external = if crate::agent::thin::external_wait_hint(db, session).await.is_some() {
                Some("外部交付（PR/CI）".to_string())
            } else { None };
            let thin = crate::agent::thin_state::settle_outcome(
                db,
                session,
                root_turn_id,
                outcome.stop_reason == codefactory_agent_loop::run::StopReason::Finished,
                outcome.stop_reason == codefactory_agent_loop::run::StopReason::Blocked,
                &outcome.final_text,
                &format!("{:?}", outcome.stop_reason),
                external,
            )
            .await
            .map_err(|error| AppError::Other(error.to_string()))?;
            // A fast turn can already be settled by the time dispatch polls.
            // Only the loop's successful, persisted final answer is its receipt.
            if thin.state == crate::agent::thin_state::SessionState::Ended
                && thin.failure_signature.is_none()
                && outcome.stop_reason == codefactory_agent_loop::run::StopReason::Finished
                && current.revision == expected_revision
            {
                if let Some(answer) = outcome.final_message_id.as_deref() {
                    sqlx::query(
                        "UPDATE chat_turn_state SET visible_final_message_id=?
                         WHERE session_id=? AND root_turn_id=? AND objective_id=?
                           AND completed_at IS NOT NULL AND status='finalizing'
                           AND visible_final_message_id IS NULL
                           AND EXISTS (SELECT 1 FROM messages WHERE id=? AND session_id=?
                               AND role='assistant' AND length(trim(content))>0)
                           AND EXISTS (SELECT 1 FROM chat_run_controls c JOIN objectives o
                               ON o.id=c.objective_id AND o.revision=c.objective_revision
                               WHERE c.session_id=? AND c.root_turn_id=? AND c.objective_id=?
                               AND c.objective_revision=? AND c.status='active'
                               AND COALESCE(NULLIF(o.resume_cursor,''),o.root_turn_id)=c.root_turn_id)",
                    ).bind(answer).bind(session).bind(root_turn_id).bind(objective_id)
                        .bind(answer).bind(session).bind(session).bind(root_turn_id)
                        .bind(objective_id).bind(expected_revision).execute(db).await?;
                }
            }
            crate::agent::thin_state::close_objective(db, objective_id, &thin)
                .await.map_err(|error| AppError::Other(error.to_string()))?;
            return Ok(current);
        }
    }
    if current.revision != expected_revision {
        return Err(AppError::Other(format!(
            "stale chat runner revision: expected {expected_revision}, actual {}",
            current.revision
        )));
    }
    let terminal_reason = sqlx::query_scalar::<_, String>(
        "SELECT terminal_reason FROM chat_turn_state WHERE root_turn_id=?",
    )
    .bind(root_turn_id)
    .fetch_optional(db)
    .await?;
    // Thin accepts final answers after the external-wait guard; legacy
    // alone retains objective-kind evidence/receipt requirements.
    let thin = match current.session_id.as_deref() {
        Some(session_id) => crate::agent::thin::is_thin(db, session_id).await,
        None => false,
    };
    let thin_waiting = thin
        && outcome.stop_reason == codefactory_agent_loop::run::StopReason::Finished
        && crate::agent::background_tasks::wake_source_cover(
            db, current.session_id.as_deref().unwrap_or_default(),
        ).await.is_covered();
    let decision = if thin_waiting {
        crate::agent::objective::DecisionRouter::route(
            &current,
            crate::agent::objective::RouteSignal::TechnicalFailure {
                domain: crate::agent::objective::RecoveryDomain::Chat,
                failure_code: crate::agent::objective::COMPLETION_EVIDENCE_INCOMPLETE.into(),
                failure_signature: "thin:external-wait".into(),
                next_observation_at: chrono::Utc::now().timestamp_millis() + 5_000,
                resume_cursor: current.root_turn_id.clone(),
            },
        )
        // ObjectiveStore normalizes this to thin_waiting_for_wake before
        // persistence: no failure signature, retry budget or remediation.
    } else if thin {
        crate::agent::objective::decision_for_thin_run_outcome_with_reason(
            &current,
            outcome,
            terminal_reason.as_deref(),
        )
    } else {
        crate::agent::objective::decision_for_run_outcome_with_reason(
            &current,
            outcome,
            terminal_reason.as_deref(),
        )
    }
    .map_err(|error| AppError::Other(error.to_string()))?;
    // CF-TRUTH-R3/R4: an ownership handoff (or any other internal interruption)
    // must not be recorded as the user pressing stop. The run only counts as a
    // user cancellation when a durable stop request exists for this session; with
    // no such record the truthful decision is the recoverable system
    // interruption, which the next owner continues and which says so in the
    // conversation.
    let decision = if decision.decision_type == crate::agent::objective::DecisionType::Cancelled {
        let session_id = current.session_id.clone().unwrap_or_default();
        let stop_requested = store
            .has_durable_stop_request(&session_id, current.created_at)
            .await;
        if stop_requested {
            decision
        } else {
            crate::agent::objective::decision_for_interrupted_run(
                &current,
                outcome,
                terminal_reason.as_deref(),
            )
            .map_err(|error| AppError::Other(error.to_string()))?
        }
    } else {
        decision
    };
    match mutation_permit {
        Some(permit) => {
            store
                .apply_claimed_decision(current.revision, decision, permit)
                .await
        }
        None => store.apply_decision(current.revision, decision).await,
    }
    .map_err(|error| AppError::Other(error.to_string()))
}

/// Settle the production Objective decision path without a Tauri window.
/// Formal executable recovery smokes use this after the real AgentLoop exits;
/// the typed decision and claimed-remediation CAS are unchanged.
#[cfg(not(test))]
pub(crate) async fn settle_headless_chat_objective_from_outcome(
    db: &sqlx::SqlitePool,
    objective_id: &str,
    expected_revision: i64,
    root_turn_id: &str,
    outcome: &codefactory_agent_loop::run::RunOutcome,
    mutation_permit: Option<&codefactory_agent_loop::tool::MutationPermit>,
) -> Result<crate::agent::objective::ObjectiveSnapshot, AppError> {
    apply_chat_objective_outcome(
        db,
        objective_id,
        expected_revision,
        root_turn_id,
        outcome,
        mutation_permit,
    )
    .await
}

/// Separate the chat runner's failures that have a known meaning from the
/// generic loop error, so the recovery ladder and the failed terminal can tell
/// them apart.
fn chat_failure_code_for_error(error_text: &str) -> &'static str {
    if crate::storage::db::is_lock_contention_message(error_text) {
        // U23: parallel sessions colliding on SQLite's write lock is a local
        // storage condition, not an agent failure. Classifying it as
        // `agent_loop_error` made it enter the recovery ladder and burn
        // recovery budget (and marked the first turn failed, which is what made
        // auto-naming give up permanently). The write path already retried in
        // place, so reaching here means it genuinely kept colliding and the
        // user needs the honest reason.
        crate::storage::db::LOCAL_STORE_CONTENDED
    } else if error_text.contains("PROVIDER_DURABLE_IDENTITY_MISMATCH")
        || error_text.contains("PROVIDER_DURABLE_IDENTITY_MISSING")
    {
        // U27 / CF-WSC-R8: a durable identity failure is deterministic for the
        // current recovery claim. Replaying it cannot restore a missing binding
        // and must converge to the same honest terminal instead of consuming
        // the system recovery budget repeatedly.
        crate::agent::objective::CHAT_IDENTITY_UNRECONCILABLE
    } else if error_text.contains("PROVIDER_RECONCILIATION_UNSAFE") {
        "provider_reconciliation_unsafe"
    } else if error_text.contains(crate::agent::provider_recovery::PROVIDER_EPISODE_FENCE_MARKER) {
        // U21: the prior model request started a side effect that is still
        // unresolved. It keeps the ordinary bounded ladder — the tool side may
        // still reconcile that receipt — but ends with a reason the user can read.
        crate::agent::objective::PROVIDER_EPISODE_UNRECONCILED
    } else if matches!(
        crate::agent::failover::classify_provider_failure(error_text),
        crate::agent::failover::ProviderFailureClass::TransportUnreachable
    ) {
        // U25: nothing answered — DNS, connect, TLS, a read timeout, a reset, or
        // an anonymous 502–504. That is a property of the network path, not a
        // verdict on the task, so it gets its own code and its own wait-it-out
        // policy instead of the endpoint's flat ~10s convergence.
        crate::agent::objective::PROVIDER_TRANSPORT_UNREACHABLE
    } else if matches!(
        crate::agent::failover::classify_provider_failure(error_text),
        crate::agent::failover::ProviderFailureClass::EndpointUnavailable
    ) {
        crate::agent::objective::PROVIDER_ENDPOINT_UNAVAILABLE
    } else {
        "agent_loop_error"
    }
}

// A stopped steer ends this turn, not its still-active objective. Carry
// that distinction through run cancellation before choosing the event status.
fn chat_run_status(
    objective: &crate::agent::objective::ObjectiveSnapshot,
    steer_stopped: bool,
    committed_status: &'static str,
) -> &'static str {
    use crate::agent::objective::ObjectiveStatus;
    if steer_stopped && matches!(objective.status, ObjectiveStatus::Active | ObjectiveStatus::WaitingSystem) {
        "failed_setup"
    } else {
        committed_status
    }
}

async fn settle_chat_objective_from_error(
    db: &sqlx::SqlitePool,
    app: &AppHandle,
    event_name: &str,
    objective_id: &str,
    expected_revision: i64,
    root_turn_id: &str,
    auth_expired: bool,
    failure: &ChatFailure,
    mutation_permit: Option<&codefactory_agent_loop::tool::MutationPermit>,
) -> Result<(crate::agent::objective::ObjectiveSnapshot, bool), AppError> {
    let error_text = failure.text.as_str();
    use crate::agent::objective::{DecisionRouter, RecoveryDomain, RouteSignal};
    let store = crate::agent::objective::ObjectiveStore::new(db.clone());
    let current = store
        .get(objective_id)
        .await
        .map_err(|error| AppError::Other(error.to_string()))?
        .ok_or_else(|| AppError::Other(format!("objective {objective_id} missing")))?;
    if current.status.is_terminal() {
        // This exact transaction already projected the rejection. A generic
        // terminal projection would replace its actionable attachment reason.
        if failure.committed_legacy_steer_stop(db, root_turn_id, &current).await? {
            return Ok((current, true));
        }
        project_chat_objective(db, app, event_name, root_turn_id, &current).await?;
        return Ok((current, false));
    }
    // R5: three identical real failures end a thin task with a human reason;
    // no model is a wait for the model's own recovery, not a failure.
    if let Some(session) = current.session_id.as_deref() {
        if crate::agent::thin::is_thin(db, session).await {
            let turn = turn_directory::Turn { session, root: root_turn_id, objective: objective_id };
            if failure.committed_steer_stop(db, turn).await? {
                return Ok((current, true));
            }
            if failure.directory_conflict() {
                turn.stop_dispatch(db).await?;
                return Ok((current, false));
            }
            let thin = crate::agent::thin_state::settle_classified_error(db, session, root_turn_id, error_text, !failure.dispatch)
                .await.map_err(|error| AppError::Other(error.to_string()))?;
            crate::agent::thin_state::close_objective(db, objective_id, &thin)
                .await.map_err(|error| AppError::Other(error.to_string()))?;
            if thin.wake_source.as_deref() != Some("model-availability") {
                project_chat_objective(db, app, event_name, root_turn_id, &current).await?;
            }
            return Ok((current, false));
        }
    }
    if error_text.contains("PROVIDER_DURABLE_IDENTITY_SUPERSEDED") {
        // M79: settle only this obsolete claim, never the new turn's recovery.
        if let Some(permit) = mutation_permit {
            sqlx::query(
                "UPDATE objective_remediations SET status='superseded',
                   lease_owner=NULL, lease_expires_at=NULL, updated_at=?
                 WHERE id=? AND objective_id=? AND lease_owner=? AND claim_epoch=?
                   AND status='claimed'",
            )
            .bind(Utc::now().timestamp_millis())
            .bind(&permit.remediation_id)
            .bind(objective_id)
            .bind(&permit.owner)
            .bind(permit.claim_epoch)
            .execute(db)
            .await?;
        }
        // Project the objective's current root, not the stale runner's root.
        let live_root = current.resume_cursor.as_deref()
            .filter(|root| !root.is_empty())
            .or(current.root_turn_id.as_deref())
            .unwrap_or(root_turn_id);
        project_chat_objective(db, app, event_name, live_root, &current).await?;
        return Ok((current, false));
    }
    if current.revision != expected_revision {
        return Err(AppError::Other(format!(
            "stale chat runner revision: expected {expected_revision}, actual {}",
            current.revision
        )));
    }
    let unavailable = crate::agent::failover::ModelUnavailable::parse(error_text);
    let signal = if auth_expired {
        RouteSignal::AuthorizationRequired {
            domain: RecoveryDomain::Auth,
            request_key: format!("chatgpt-auth:{objective_id}"),
            action_signature: format!("oauth:chatgpt:resume:{objective_id}"),
            resume_cursor: Some(root_turn_id.to_string()),
        }
    } else if let Some(unavailable) = unavailable.as_ref() {
        RouteSignal::CapabilityRestored {
            domain: RecoveryDomain::Chat,
            reason: "no_model_available".into(),
            next_observation_at: unavailable.resume_at_ms.unwrap_or_default(),
            resume_cursor: Some(root_turn_id.into()),
        }
    } else {
        // Separate "this endpoint is answering unavailable" from the generic
        // loop error. The generic class earns the growing transient ladder;
        // this one cannot improve on its own, so it converges fast to a settled
        // state the user can act on instead of showing "等待中" for minutes.
        let failure_code = if failure.dispatch { "agent_loop_error" } else { chat_failure_code_for_error(error_text) };
        let failure_signature = format!("sha256:{:x}", Sha256::digest(error_text.as_bytes()));
        // The signature makes repeats countable; it does not make them
        // readable. Keep a bounded, redacted copy so the next person to meet
        // this failure_code can tell what it actually was. Best-effort: a
        // diagnostic must never be able to block the decision it describes.
        // R6 (U23): a diagnostic write must never be the thing that loses the
        // decision, but it must also never block it — so this one keeps its
        // best-effort contract while gaining the same bounded in-place retry.
        let mut detail_attempt = 0_u32;
        loop {
            match store
                .record_failure_detail(
                    objective_id,
                    RecoveryDomain::Chat,
                    failure_code,
                    &failure_signature,
                    error_text,
                )
                .await
            {
                Ok(()) => break,
                Err(error)
                    if crate::storage::db::is_contention_anyhow(&error)
                        && detail_attempt + 1 < crate::storage::db::CONTENTION_ATTEMPTS =>
                {
                    detail_attempt += 1;
                    tokio::time::sleep(crate::storage::db::contention_backoff(detail_attempt))
                        .await;
                }
                Err(error) => {
                    tracing::warn!("failed to record chat failure detail: {error}");
                    break;
                }
            }
        }
        RouteSignal::TechnicalFailure {
            domain: RecoveryDomain::Chat,
            failure_code: failure_code.into(),
            failure_signature,
            next_observation_at: Utc::now().timestamp_millis() + 5_000,
            resume_cursor: Some(root_turn_id.to_string()),
        }
    };
    let decision = if let Some(unavailable) = unavailable.as_ref().filter(|_| !auth_expired) {
        unavailable.decision(&current, root_turn_id)
    } else {
        DecisionRouter::route(&current, signal)
    }.map_err(|error| AppError::Other(error.to_string()))?;
    // R6 (U23): this write is what schedules the next recovery step. When it was
    // lost to the SQLite write lock, the Objective stayed `active` with nothing
    // scheduled and no owner — the limbo the 2026-10-08 sessions got stuck in,
    // where the failure detail existed but no `decision_applied` ever followed
    // it. Retry it in place with bounded backoff before surrendering it; if all
    // attempts are lost the supervisor's orphan sweep (R7) still owns picking
    // the Objective back up, so the turn can never become invisible.
    let revised = {
        let mut attempt = 0_u32;
        loop {
            let outcome = match mutation_permit {
                Some(permit) => {
                    store
                        .apply_claimed_decision(current.revision, decision.clone(), permit)
                        .await
                }
                None => store.apply_decision(current.revision, decision.clone()).await,
            };
            match outcome {
                Ok(revised) => break revised,
                Err(error)
                    if crate::storage::db::is_contention_anyhow(&error)
                        && attempt + 1 < crate::storage::db::CONTENTION_ATTEMPTS =>
                {
                    attempt += 1;
                    tracing::warn!(
                        objective_id = %objective_id,
                        attempt,
                        "chat settlement decision write collided with the SQLite write lock; \
                         retrying in place: {error:#}"
                    );
                    tokio::time::sleep(crate::storage::db::contention_backoff(attempt)).await;
                }
                Err(error) => {
                    tracing::warn!(
                        objective_id = %objective_id,
                        "chat settlement decision could not be written after \
                         {CONTENTION_ATTEMPTS} attempts; the Objective supervisor's orphan \
                         sweep must pick this Objective up: {error:#}",
                        CONTENTION_ATTEMPTS = crate::storage::db::CONTENTION_ATTEMPTS,
                    );
                    return Err(AppError::Other(error.to_string()));
                }
            }
        }
    };
    if let Some(unavailable) = unavailable.as_ref().filter(|_| !auth_expired) {
        if let Some(session) = revised.session_id.as_deref() {
            sqlx::query("INSERT INTO messages (id, session_id, role, content, created_at) VALUES (?, ?, 'assistant', ?, ?)")
                .bind(format!("model-availability:{}:{}", revised.id, revised.revision))
                .bind(session).bind(&unavailable.notice).bind(Utc::now().timestamp_millis())
                .execute(db).await?;
            app.emit(event_name, StreamEvent::TransportRetry {
                label: "已结束".into(),
                attempt: 0, max_attempts: 0, delay_ms: 0, reason: unavailable.notice.clone(),
            }).ok();
        }
    }
    project_chat_objective(db, app, event_name, root_turn_id, &revised).await?;
    Ok((revised, false))
}

/// M151 R10: turn a setup failure into one sentence the user can act on.
///
/// The text lands in the conversation/objective diagnostics, so it must not
/// contain paths, error chains or internal codes.
fn setup_failure_reason(error: &AppError) -> String {
    if matches!(error, AppError::Other(reason) if reason == turn_directory::CONFLICT) {
        return turn_directory::CONFLICT.to_owned();
    }
    if matches!(error, AppError::Other(reason) if reason == attachment_staging::UNVERIFIED) {
        return attachment_staging::UNVERIFIED.to_owned();
    }
    if matches!(error, AppError::Other(reason) if reason == REVIEW_UNVERIFIED) {
        return REVIEW_UNVERIFIED.to_owned();
    }
    let text = error.to_string();
    if text.contains("repository workspace allocation is owned by another live process") {
        return text;
    }
    if text.contains("branch changed with uncommitted changes") {
        return "这个会话的工作区被切到了别的分支，而且还有未提交的改动。系统没有动你的文件：\
                请提交或暂存后重试，也可以直接新建会话继续。"
            .to_string();
    }
    if text.contains("identity mismatch") {
        return "这个会话的工作区分支被改动了，系统没能自动切回去，所以这一轮没有开始。\
                历史和摘要都还在，重试即可继续。"
            .to_string();
    }
    if text.contains("path missing") {
        return "这个会话的工作区目录不见了，系统没能自动重建，所以这一轮没有开始。\
                历史和摘要都还在，重试即可继续。"
            .to_string();
    }
    "系统没能准备好这个会话的工作区，这一轮没有开始；历史和摘要都还在，重试即可继续。"
        .to_string()
}

/// A detached foreground runner cannot return a settlement error to its IPC
/// caller. Re-read the durable Objective and, only when the same revision is
/// still active, transfer the failure to system-owned recovery. A newer or
/// already-settled revision is projected as-is; the stale runner never applies
/// its result to that newer business state.
async fn recover_chat_settlement_failure(
    db: &sqlx::SqlitePool,
    app: &AppHandle,
    event_name: &str,
    objective_id: &str,
    expected_revision: i64,
    root_turn_id: &str,
    failure: &str,
) -> Result<crate::agent::objective::ObjectiveSnapshot, AppError> {
    use crate::agent::objective::{DecisionRouter, ObjectiveStatus, RecoveryDomain, RouteSignal};
    let store = crate::agent::objective::ObjectiveStore::new(db.clone());
    let current = store
        .get(objective_id)
        .await
        .map_err(|error| AppError::Other(error.to_string()))?
        .ok_or_else(|| AppError::Other(format!("objective {objective_id} missing")))?;
    if current.revision != expected_revision || current.status != ObjectiveStatus::Active {
        project_chat_objective(db, app, event_name, root_turn_id, &current).await?;
        return Ok(current);
    }
    let decision = DecisionRouter::route(
        &current,
        RouteSignal::TechnicalFailure {
            domain: RecoveryDomain::Chat,
            failure_code: "chat_settlement_failed".into(),
            failure_signature: format!("sha256:{:x}", Sha256::digest(failure.as_bytes())),
            next_observation_at: Utc::now().timestamp_millis() + 5_000,
            resume_cursor: Some(root_turn_id.to_string()),
        },
    )
    .map_err(|error| AppError::Other(error.to_string()))?;
    let revised = {
        let mut attempt = 0_u32;
        loop {
            match store.apply_decision(expected_revision, decision.clone()).await {
                Ok(revised) => break revised,
                Err(error)
                    if crate::storage::db::is_contention_anyhow(&error)
                        && attempt + 1 < crate::storage::db::CONTENTION_ATTEMPTS =>
                {
                    attempt += 1;
                    tracing::warn!(
                        objective_id = %objective_id,
                        attempt,
                        "chat settlement-failure decision write collided with the SQLite write \
                         lock; retrying in place: {error:#}"
                    );
                    tokio::time::sleep(crate::storage::db::contention_backoff(attempt)).await;
                }
                Err(error) => return Err(AppError::Other(error.to_string())),
            }
        }
    };
    project_chat_objective(db, app, event_name, root_turn_id, &revised).await?;
    Ok(revised)
}

struct ChatRunningSetupGuard {
    chat_cancels: crate::ChatCancelMap,
    session_id: String,
    control: Arc<crate::ChatRunControl>,
    durable_db: Option<sqlx::SqlitePool>,
    // Only a known attachment rejection may be retried with its original
    // diagnosis and lease. Never retain arbitrary error text across Drop.
    document_retry: Option<(&'static str, Option<codefactory_agent_loop::tool::MutationPermit>)>,
    #[cfg(not(test))]
    event_app: Option<AppHandle>,
    armed: bool,
}

struct ChatSetupConvergence {
    root_turn_id: String,
    objective: crate::agent::objective::ObjectiveSnapshot,
}

/// Converge an admitted turn whose foreground setup disappeared before the
/// AgentLoop future was handed to its supervisor. This function deliberately
/// derives identity from the durable run receipt instead of values captured by
/// the dropping future: a cancel racing setup and a restart both observe the
/// same root/Objective/revision tuple.
#[cfg(test)]
async fn converge_aborted_chat_setup(
    pool: &sqlx::SqlitePool,
    control: &crate::ChatRunControl,
    session_id: &str,
    failure_text: Option<&str>,
) -> Result<Option<ChatSetupConvergence>, AppError> {
    converge_setup_with_claim(pool, control, session_id, failure_text, None).await
}

async fn converge_setup_with_claim(
    pool: &sqlx::SqlitePool,
    control: &crate::ChatRunControl,
    session_id: &str,
    failure_text: Option<&str>,
    permit: Option<&codefactory_agent_loop::tool::MutationPermit>,
) -> Result<Option<ChatSetupConvergence>, AppError> {
    use crate::agent::objective::{DecisionRouter, ObjectiveStatus, RecoveryDomain, RouteSignal};

    if control.cancel.load(Ordering::SeqCst) {
        if crate::chat_run_stop_is_internal(&control.run_instance_id) {
            // M99 / R2: an internal settlement (incident controller,
            // convergence, delivery supervisor) raised this flag to stop late
            // output. That is a run-control fact, not the user's statement:
            // persisting a session cancel intent here made every internal stop
            // read back as `explicit_cancel`, so the Objective was cancelled
            // under user attribution with no stop request from any entry point.
            persist_internal_chat_run_stop(pool, &control.run_instance_id, session_id).await?;
        } else {
            // The process-local flag is fast, but only this exact durable
            // intent can fence startup recovery after a crash.
            request_chat_run_cancel(pool, &control.run_instance_id, session_id).await?;
        }
    }
    if let Some(cancelled) = consume_requested_chat_cancel(pool, &control.run_instance_id).await? {
        let root_turn_id = sqlx::query_scalar::<_, Option<String>>(
            "SELECT root_turn_id FROM chat_run_controls
             WHERE run_instance_id=? AND session_id=?",
        )
        .bind(&control.run_instance_id)
        .bind(session_id)
        .fetch_optional(pool)
        .await?
        .flatten()
        .ok_or_else(|| AppError::Other("cancelled chat setup lost its root identity".into()))?;
        return Ok(Some(ChatSetupConvergence {
            root_turn_id,
            objective: cancelled,
        }));
    }

    let identity = sqlx::query_as::<_, (String, Option<String>, Option<String>, Option<i64>)>(
        "SELECT control.status, control.root_turn_id,
                COALESCE(control.objective_id, turn.objective_id),
                COALESCE(control.objective_revision, objective.revision)
         FROM chat_run_controls control
         LEFT JOIN chat_turn_state turn
           ON turn.root_turn_id=control.root_turn_id
          AND turn.session_id=control.session_id
         LEFT JOIN objectives objective
           ON objective.id=COALESCE(control.objective_id, turn.objective_id)
         WHERE control.run_instance_id=? AND control.session_id=?",
    )
    .bind(&control.run_instance_id)
    .bind(session_id)
    .fetch_optional(pool)
    .await?;
    let Some((control_status, root_turn_id, objective_id, objective_revision)) = identity else {
        // Admission itself never committed, so there is no durable Objective
        // to recover and no frontend turn receipt to settle.
        return Ok(None);
    };
    let identity = match (root_turn_id, objective_id, objective_revision) {
        (Some(root_turn_id), Some(objective_id), Some(objective_revision)) => {
            Some((root_turn_id, objective_id, objective_revision))
        }
        (None, None, None) | (Some(_), None, None) => None,
        _ => {
            return Err(AppError::Other(
                "aborted chat setup has an incomplete Objective/root/revision identity".into(),
            ));
        }
    };

    let Some((root_turn_id, objective_id, objective_revision)) = identity else {
        // This is the pre-admission registration window used to make an early
        // stop durable. With no committed Objective, retiring the transport is
        // sufficient and cannot orphan business work.
        settle_chat_run_control(pool, &control.run_instance_id).await?;
        return Ok(None);
    };

    let store = crate::agent::objective::ObjectiveStore::new(pool.clone());
    let mut objective = store
        .get(&objective_id)
        .await
        .map_err(|error| AppError::Other(error.to_string()))?
        .ok_or_else(|| AppError::Other(format!("objective {objective_id} missing")))?;
    let root_matches_objective = objective.root_turn_id.as_deref() == Some(root_turn_id.as_str())
        || objective.resume_cursor.as_deref() == Some(root_turn_id.as_str());
    if objective.session_id.as_deref() != Some(session_id) || !root_matches_objective {
        return Err(AppError::Other(
            "aborted chat setup durable identity mismatch".into(),
        ));
    }

    if crate::agent::thin::is_thin(pool, session_id).await {
        // M173: a freshly admitted thin turn has no state row yet. Passing
        // its setup error to the legacy router retires it as legacy_orphan.
        // Keep the opaque Objective active and settle only the thin authority.
        // Both active and waiting_system may own a resumed turn. Validate
        // ownership and any model wait under the same lock as the stop.
        if let Some(conflict @ (turn_directory::CONFLICT | attachment_staging::UNVERIFIED)) = failure_text {
            let reason = format!("任务未能启动：{conflict}。用户消息已保留在本会话。");
            turn_directory::Turn { session: session_id, root: &root_turn_id, objective: &objective_id }
                .stop_conflict(pool, Some(control), &reason).await?;
        } else if objective.status == ObjectiveStatus::Active && objective.revision == objective_revision {
            let reason = failure_text.unwrap_or("启动阶段中断，系统自动重试/自愈，稍后自动继续");
            let retry = crate::agent::failover::ModelUnavailable::parse(reason)
                .map(|_| reason.to_string())
                .or_else(|| reason.contains("no_model_available").then(|| reason.to_string()))
                .or_else(|| crate::storage::db::is_lock_contention_message(reason).then(|| reason.to_string()))
                .or_else(|| reason.contains("repository workspace allocation is owned by another live process").then(|| reason.to_string()))
                .or_else(|| failure_text.is_none().then(|| crate::agent::failover::ModelUnavailable {
                    resume_at_ms: Some(Utc::now().timestamp_millis() + 60_000),
                    notice: reason.into(),
                }.encode()));
            let thin = if let Some(retry) = retry {
                crate::agent::thin_state::settle_error(pool, session_id, &root_turn_id, &retry).await?
            } else {
                crate::agent::thin_state::end_with_reason(pool, session_id,
                    &format!("任务未能启动：{}。用户消息已保留在本会话。", reason)).await?
            };
            crate::agent::thin_state::project_turn(pool, &root_turn_id, &thin).await?;
        }
        settle_chat_run_control(pool, &control.run_instance_id).await?;
        return Ok(Some(ChatSetupConvergence { root_turn_id, objective }));
    }

    if failure_text == Some(attachment_staging::UNVERIFIED) && objective.status.is_system_owned() {
        // A resume cannot create a missing original receipt. Do not schedule
        // technical recovery for an attachment that requires a new upload.
        let stopped = objective.revision == objective_revision
            && crate::agent::persistence::stop_legacy_document_setup(
                pool, session_id, &root_turn_id, &control.run_instance_id, &objective, permit,
            ).await.map_err(|error| AppError::Other(error.to_string()))?;
        if !stopped {
            // Retire only this stale transport. A newer turn or claim owns
            // the projection; a racing cancellation still takes precedence.
            return Ok(settle_chat_run_control(pool, &control.run_instance_id).await?
                .map(|objective| ChatSetupConvergence { root_turn_id, objective }));
        }
        objective = store.get(&objective_id).await.map_err(|error| AppError::Other(error.to_string()))?
            .ok_or_else(|| AppError::Other("settled attachment objective missing".into()))?;
    } else if objective.status == ObjectiveStatus::Active && objective.revision == objective_revision {
        // Only the exact admitted revision may be transferred. If another
        // actor already advanced the Objective, this stale setup guard merely
        // retires its own transport receipt and projects the durable winner.
        let failure_code = "chat_setup_aborted";
        let failure_signature = format!(
            "sha256:{:x}",
            Sha256::digest(
                format!("chat_setup_aborted:{}", control.run_instance_id).as_bytes()
            )
        );
        // The signature makes repeats countable; it does not make them
        // readable. Keep this abort's own text beside the decision that acted
        // on it, exactly as settle_chat_objective_from_error does. It is
        // recorded ONLY for the revision this guard owns: a newer revision has
        // its own decision and must never inherit a stale runner's reason.
        if let Some(failure_text) = failure_text {
            if let Err(error) = store
                .record_failure_detail(
                    &objective_id,
                    RecoveryDomain::Chat,
                    failure_code,
                    &failure_signature,
                    failure_text,
                )
                .await
            {
                // Best-effort: a diagnostic must never be able to block the
                // decision it describes.
                tracing::warn!("failed to record chat setup failure detail: {error}");
            }
        }
        let decision = DecisionRouter::route(
            &objective,
            RouteSignal::TechnicalFailure {
                domain: RecoveryDomain::Chat,
                failure_code: failure_code.into(),
                failure_signature,
                next_observation_at: Utc::now().timestamp_millis() + 5_000,
                resume_cursor: Some(root_turn_id.clone()),
            },
        )
        .map_err(|error| AppError::Other(error.to_string()))?;
        objective = store
            .apply_decision(objective_revision, decision)
            .await
            .map_err(|error| AppError::Other(error.to_string()))?;
    }

    if let Some(cancelled) = settle_chat_run_control(pool, &control.run_instance_id).await? {
        objective = cancelled;
    }
    if control_status == "cancel_requested" && objective.status != ObjectiveStatus::Cancelled {
        return Err(AppError::Other(
            "aborted chat setup cancellation did not converge".into(),
        ));
    }
    Ok(Some(ChatSetupConvergence {
        root_turn_id,
        objective,
    }))
}

/// Resolve the event after unregistering the executor. The old objective
/// snapshot can still say "waiting_system" even after a committed timeout.
async fn released_timeout_event(pool: &sqlx::SqlitePool, run: &str) -> Result<Option<StreamEvent>, AppError> {
    let closed = crate::agent::thin_state::finish_unowned_timeout(pool, run).await?;
    Ok(closed.map(|(root, objective)| StreamEvent::TurnSettled {
        run_instance_id: run.to_owned(),
        root_turn_id: Some(root),
        objective_id: Some(objective),
        status: "system_incident".into(),
    }))
}

#[cfg(not(test))]
async fn converge_and_project_aborted_chat_setup(
    pool: &sqlx::SqlitePool,
    chat_cancels: &crate::ChatCancelMap,
    control: &Arc<crate::ChatRunControl>,
    session_id: &str,
    event_app: Option<&AppHandle>,
    failure_text: Option<&str>,
    permit: Option<&codefactory_agent_loop::tool::MutationPermit>,
) -> Result<(), AppError> {
    let settlement = converge_setup_with_claim(pool, control, session_id, failure_text, permit).await?;
    if let (Some(app), Some(settlement)) = (event_app, settlement) {
        let event_name = format!("stream:{session_id}");
        if crate::agent::thin::is_thin(pool, session_id).await {
            if let Some(thin) = crate::agent::thin_state::load(pool, session_id).await? {
                if thin.state == crate::agent::thin_state::SessionState::Ended {
                    clear_chat_running_if_current(chat_cancels, session_id, control).await;
                    emit_chat_turn_settled(app, &event_name, control, Some(&settlement.root_turn_id), Some(&settlement.objective.id), "failed_setup");
                    crate::agent::turn_view::changed(session_id);
                    return Ok(());
                }
                let reason = thin.question.or(thin.reason).unwrap_or_else(|| "启动等待，系统自动重试/自愈".into());
                app.emit(&event_name, StreamEvent::TransportRetry {
                    label: "模型使用时段等待".into(), attempt: 0, max_attempts: 0,
                    delay_ms: 0, reason,
                }).ok();
            }
            clear_chat_running_if_current(chat_cancels, session_id, control).await;
            return Ok(());
        }
        project_chat_objective(
            pool,
            app,
            &event_name,
            &settlement.root_turn_id,
            &settlement.objective,
        )
        .await?;
        emit_chat_turn_settled(
            app,
            &event_name,
            control,
            Some(&settlement.root_turn_id),
            Some(&settlement.objective.id),
            chat_settlement_status(&settlement.objective),
        );
    }
    clear_chat_running_if_current(chat_cancels, session_id, control).await;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ChatContinuationResolution {
    AlreadyBound {
        objective_id: String,
    },
    None,
    Unique {
        objective_id: String,
        continuation_root_turn_id: String,
        previous_segment_id: String,
        driver: String,
    },
    Ambiguous,
}

#[derive(Debug, Clone)]
struct ChatContinuationSetup {
    continuation_root_turn_id: Option<String>,
    previous_segment_id: Option<String>,
    expected_objective_id: Option<String>,
    driver: Option<String>,
}

#[derive(Debug)]
struct ChatAdmissionReceipt {
    root_turn_id: String,
    directory_entry: turn_directory::Entry,
    objective: crate::agent::objective::ObjectiveSnapshot,
    contract: crate::agent::dispatch::ChatContract,
    cancel_requested: bool,
    continuation_driver: Option<String>,
    already_settled: bool,
}

/// AppHandle-free admission receipt used by formal executable system smokes.
/// It delegates to the desktop's atomic admission transaction rather than
/// maintaining a second test-only chat schema.
pub(crate) struct HeadlessChatAdmission {
    pub root_turn_id: String,
    pub objective: crate::agent::objective::ObjectiveSnapshot,
}

pub(crate) async fn admit_headless_chat_turn(
    pool: &sqlx::SqlitePool,
    session_id: &str,
    content: &str,
) -> Result<HeadlessChatAdmission, AppError> {
    let control = crate::ChatRunControl::pending();
    // Boxed: this entry runs on a spawned worker's 1 MB Windows main thread
    // where the whole admission state machine would otherwise be embedded in
    // the caller's future.
    let admission =
        Box::pin(admit_persisted_chat_turn(pool, &control, session_id, None, content)).await?;
    Ok(HeadlessChatAdmission {
        root_turn_id: admission.root_turn_id,
        objective: admission.objective,
    })
}

/// M169: the chat anchor of the session's unfinished delivery, if any.
///
/// Answers "which Objective and which of its turns owns the work this session
/// still has to finish", using durable delivery state (a canonical PR that has
/// not reached a merge) rather than the Objective's lifecycle column or the
/// message's wording.
async fn open_delivery_chat_anchor(
    conn: &mut sqlx::SqliteConnection,
    session_id: &str,
    current_root_turn_id: &str,
) -> Result<Option<(String, String, String)>, AppError> {
    let has_table: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='delivery_runs'",
    )
    .fetch_one(&mut *conn)
    .await?;
    if has_table == 0 {
        return Ok(None);
    }
    let objective_id: Option<String> = sqlx::query_scalar(
        "SELECT delivery.objective_id
         FROM delivery_runs delivery
         JOIN objectives objective ON objective.id=delivery.objective_id
         WHERE objective.session_id=?
           AND delivery.canonical_pr_number IS NOT NULL
           AND delivery.status NOT IN ('completed','failed','cancelled','rejected','merged')
           AND delivery.reached_ceiling NOT IN
               ('merged','release_triggered','deployment_succeeded','live_verified')
         ORDER BY delivery.updated_at DESC, delivery.rowid DESC
         LIMIT 1",
    )
    .bind(session_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(objective_id) = objective_id else {
        return Ok(None);
    };
    let anchor = sqlx::query_as::<_, (String, String)>(
        "SELECT turn.root_turn_id, turn.task_segment_id
         FROM chat_turn_state turn
         WHERE turn.objective_id=? AND turn.session_id=? AND turn.root_turn_id<>?
         ORDER BY turn.started_at DESC, turn.rowid DESC
         LIMIT 1",
    )
    .bind(&objective_id)
    .bind(session_id)
    .bind(current_root_turn_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(anchor.map(|(root_turn_id, segment_id)| (objective_id, root_turn_id, segment_id)))
}

async fn resolve_open_chat_objective_continuation_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    session_id: &str,
    root_turn_id: &str,
    current_ordinal: i64,
) -> Result<ChatContinuationResolution, AppError> {
    let current_binding = sqlx::query_scalar::<_, Option<String>>(
        "SELECT objective_id FROM chat_turn_state
         WHERE root_turn_id=? AND session_id=?",
    )
    .bind(root_turn_id)
    .bind(session_id)
    .fetch_optional(&mut **tx)
    .await?
    .flatten()
    .filter(|value| !value.is_empty());
    if let Some(objective_id) = current_binding {
        return Ok(ChatContinuationResolution::AlreadyBound { objective_id });
    }

    let candidates = sqlx::query_as::<_, (String, String, String, String)>(
        "SELECT objective.id, objective.status, turn.root_turn_id, segment.id
         FROM objectives objective
         JOIN chat_turn_state turn ON turn.objective_id=objective.id
         JOIN chat_task_segments segment ON segment.id=turn.task_segment_id
         WHERE turn.session_id=? AND turn.root_turn_id<>?
           AND objective.status NOT IN ('completed', 'cancelled', 'legacy_orphan')
           AND segment.ordinal<?
           AND segment.ordinal=(
             SELECT MAX(prior_segment.ordinal)
             FROM chat_turn_state prior_turn
             JOIN chat_task_segments prior_segment ON prior_segment.id=prior_turn.task_segment_id
             WHERE prior_turn.objective_id=objective.id
               AND prior_turn.session_id=?
               AND prior_turn.root_turn_id<>?
               AND prior_segment.ordinal<?
           )
         ORDER BY objective.id
         LIMIT 2",
    )
    .bind(session_id)
    .bind(root_turn_id)
    .bind(current_ordinal)
    .bind(session_id)
    .bind(root_turn_id)
    .bind(current_ordinal)
    .fetch_all(&mut **tx)
    .await?;
    if candidates.len() > 1 {
        return Ok(ChatContinuationResolution::Ambiguous);
    }
    let Some((objective_id, objective_status, continuation_root_turn_id, previous_segment_id)) =
        candidates.into_iter().next()
    else {
        // M169: the lifecycle column is not the session's task identity. When
        // this conversation still owns an unfinished delivery (a canonical PR
        // that has not reached a merge), the settled Objective is the task the
        // follow-up continues. Keeping it also keeps the one managed workspace
        // that delivery runs in.
        if let Some((objective_id, continuation_root_turn_id, previous_segment_id)) =
            open_delivery_chat_anchor(&mut **tx, session_id, root_turn_id).await?
        {
            return Ok(ChatContinuationResolution::Unique {
                objective_id,
                continuation_root_turn_id,
                previous_segment_id,
                driver: "open_delivery_continued".to_string(),
            });
        }
        return Ok(ChatContinuationResolution::None);
    };
    let delivery_status = sqlx::query_scalar::<_, String>(
        "SELECT status FROM delivery_runs
         WHERE objective_id=?
           AND status NOT IN ('completed', 'failed', 'cancelled', 'rejected')
         ORDER BY updated_at DESC, id DESC LIMIT 1",
    )
    .bind(&objective_id)
    .fetch_optional(&mut **tx)
    .await?;
    let driver = match (objective_status.as_str(), delivery_status.as_deref()) {
        ("waiting_system", Some("waiting")) => "recoverable_waiting_open",
        ("waiting_system", Some("awaiting_completion_arbitration")) => {
            "completion_arbitration_open"
        }
        ("waiting_system", _) => "system_owned_remediation_open",
        ("waiting_core_input", _) => "core_input_response",
        ("waiting_authorization", _) => "authorization_response",
        ("waiting_business_decision", _) => "business_decision_response",
        _ => "authorized_objective_still_open",
    }
    .to_string();
    Ok(ChatContinuationResolution::Unique {
        objective_id,
        continuation_root_turn_id,
        previous_segment_id,
        driver,
    })
}

/// Commit the exact user input, execution projection, opaque Objective, and
/// durable run ownership as one receipt before any route, credential,
/// checkpoint, or provider work can fail. A retry may read the same identity;
/// it never guesses the latest unfinished message or reopens a terminal turn.
/// 人发起的回合：来源固定为 [`crate::agent::objective::TurnOrigin::User`]。
async fn admit_persisted_chat_turn(
    pool: &sqlx::SqlitePool,
    control: &crate::ChatRunControl,
    session_id: &str,
    requested_root_turn_id: Option<&str>,
    content: &str,
) -> Result<ChatAdmissionReceipt, AppError> {
    admit_persisted_chat_turn_with_origin(
        pool,
        control,
        session_id,
        requested_root_turn_id,
        content,
        crate::agent::objective::TurnOrigin::User,
    )
    .await
}

async fn admit_persisted_chat_turn_with_origin(
    pool: &sqlx::SqlitePool,
    control: &crate::ChatRunControl,
    session_id: &str,
    requested_root_turn_id: Option<&str>,
    content: &str,
    origin: crate::agent::objective::TurnOrigin,
) -> Result<ChatAdmissionReceipt, AppError> {
    admit_turn_with_queue_claim(pool, control, session_id, requested_root_turn_id, content, origin, None).await
}

async fn admit_turn_with_queue_claim(
    pool: &sqlx::SqlitePool,
    control: &crate::ChatRunControl,
    session_id: &str,
    requested_root_turn_id: Option<&str>,
    content: &str,
    origin: crate::agent::objective::TurnOrigin,
    claim: Option<(&str, i64)>,
) -> Result<ChatAdmissionReceipt, AppError> {
    if content.trim().is_empty() {
        return Err(AppError::Other("chat input cannot be empty".into()));
    }
    // Repair historical split bindings before the admission transaction reads
    // continuation identity. The same entry works in headless/locked-screen runs.
    // Best effort: recovery must never fail or serialize an otherwise valid
    // admission (a concurrent writer can hold SQLite's single write lock).
    if let Err(error) = crate::agent::execution_workspace::repair_session_split(
        pool, session_id, &crate::agent::objective::current_process_instance(),
    ).await {
        tracing::warn!(%error, "split workspace recovery deferred");
    }
    let root_turn_id = requested_root_turn_id
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let now = Utc::now().timestamp_millis();
    // M145-R1: the user's new message is itself the "continue" intent. A stop
    // whose settlement failed (Windows `database is locked`) used to leave a
    // `requested` intent behind, and every later admission was refused by the
    // durable fence below — the session stayed unusable until a restart. Finish
    // any stop that predates this message (cancelling what it left live) before
    // the new turn is admitted; a stop that arrives *during* admission still
    // fences, which is why the in-transaction check stays.
    // Windows runs this admission on a 1 MB main-thread stack. The settlement
    // future reaches into the cancel path and used to be inlined into the
    // admission state machine, which then sat inside the unattended worker's
    // future as well (`0xc00000fd`, check-rust 2026-10-21). Boxing keeps the
    // child state on the heap and leaves a pointer in this frame.
    let settled_stops = Box::pin(
        crate::agent::objective::ObjectiveStore::new(pool.clone())
            .settle_stale_chat_session_cancel(session_id, now),
    )
    .await
    .map_err(|error| AppError::Other(error.to_string()))?;
    if settled_stops > 0 {
        tracing::info!(
            session_id,
            cancelled_objectives = settled_stops,
            "M145: 新消息结算了遗留的会话停止意图"
        );
    }
    crate::agent::workspace_recovery_budget::ensure(pool).await?;
    super::queued_delivery::ensure_schema(pool).await?;
    // Persist wake identity before the transaction so terminal guards never
    // mistake a system continuation for a fresh human request.
    sqlx::query("CREATE TABLE IF NOT EXISTS thin_system_wake_roots(root_turn_id TEXT PRIMARY KEY)").execute(pool).await?;
    let mut tx = crate::storage::db::begin_write(pool).await?;
    if matches!(origin, crate::agent::objective::TurnOrigin::SystemWake) {
        let pending: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM queued_dispatch_messages WHERE session_id=? AND status IN ('queued','delivering'))")
            .bind(session_id).fetch_one(&mut *tx).await?;
        if pending {
            return Err(AppError::Other("CHAT_RUN_BUSY: queued user message takes precedence".into()));
        }
        sqlx::query("INSERT OR IGNORE INTO thin_system_wake_roots(root_turn_id) VALUES (?)").bind(&root_turn_id).execute(&mut *tx).await?;
    }
    // A new user intent supersedes a previous workspace-recovery conclusion.
    if origin.is_user() {
        // A PM stop can retire a claimed dispatch before its consumer reaches admission.
        // Check the exact root under the writer lock, not the worker's terminal status:
        // ordinary completion still allows a queued follow-up.
        // A direct first send can race the drainer. Once claimed, even a
        // caller with the same root must present the exact queue attempt.
        let terminal: Option<String> = sqlx::query_scalar(
            "SELECT status FROM queued_dispatch_messages WHERE session_id=?1 AND root_turn_id=?2
             AND (status='delivered' OR (?3 AND (status='delivering' OR (status='queued' AND attempts>0)))
                  OR (status='failed' AND failure_reason='blocked'
                  AND (client_message_id GLOB 'pm-start:*' OR client_message_id GLOB 'pm-message:*')
                  AND EXISTS (SELECT 1 FROM sessions WHERE id=?1 AND kind='pm_worker')))
             LIMIT 1")
            .bind(session_id).bind(&root_turn_id).bind(claim.is_none()).fetch_optional(&mut *tx).await?;
        if let Some(status) = terminal {
            let reason = match status.as_str() {
                "delivered" => "queued user message was already delivered",
                "failed" => "stopped worker dispatch",
                _ => "queued dispatch claim expired",
            };
            return Err(AppError::Other(format!("CHAT_RUN_BUSY: {reason}")));
        }
        // Verify the specific consumer before admission. The same writer lock
        // covers the receipt below, so a released claim cannot admit a turn.
        if let Some((id, attempt)) = claim {
            let owns_claim: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM queued_dispatch_messages
                 WHERE id=? AND attempts=? AND status='delivering'
                   AND session_id=? AND root_turn_id=? AND content=?)")
                .bind(id).bind(attempt).bind(session_id).bind(&root_turn_id).bind(content)
                .fetch_one(&mut *tx).await?;
            if !owns_claim {
                return Err(AppError::Other("CHAT_RUN_BUSY: queued dispatch claim expired".into()));
            }
        }
        sqlx::query("DELETE FROM workspace_recovery_budget WHERE session_id=?")
            .bind(session_id).execute(&mut *tx).await?;
    }
    let session_exists: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE id=?")
        .bind(session_id)
        .fetch_one(&mut *tx)
        .await?;
    if session_exists != 1 {
        return Err(AppError::Other("chat session identity is missing".into()));
    }

    let existing_message = sqlx::query_as::<_, (String, String, String)>(
        "SELECT session_id, role, content FROM messages WHERE id=?",
    )
    .bind(&root_turn_id)
    .fetch_optional(&mut *tx)
    .await?;
    let fresh_user_message = existing_message.is_none();
    if let Some((bound_session, role, stored_content)) = existing_message {
        if (
            bound_session.as_str(),
            role.as_str(),
            stored_content.as_str(),
        ) != (session_id, "user", content)
        {
            return Err(AppError::Other(
                "chat root message identity/content mismatch".into(),
            ));
        }
    } else {
        sqlx::query(
            "INSERT INTO messages (id, session_id, role, content, created_at)
             VALUES (?, ?, 'user', ?, ?)",
        )
        .bind(&root_turn_id)
        .bind(session_id)
        .bind(content)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    }

    let cancelled = control.cancel.load(Ordering::SeqCst);
    sqlx::query(
        "INSERT INTO chat_run_controls
         (run_instance_id, session_id, root_turn_id, status,
          created_process_instance, cancel_requested_at, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(run_instance_id) DO UPDATE SET
           root_turn_id=excluded.root_turn_id,
           status=CASE WHEN chat_run_controls.status='cancel_requested'
                       THEN 'cancel_requested' ELSE chat_run_controls.status END,
           updated_at=excluded.updated_at
         WHERE chat_run_controls.session_id=excluded.session_id
           AND chat_run_controls.status IN ('active','cancel_requested')
           AND (chat_run_controls.root_turn_id IS NULL
                OR chat_run_controls.root_turn_id=excluded.root_turn_id)",
    )
    .bind(&control.run_instance_id)
    .bind(session_id)
    .bind(&root_turn_id)
    .bind(if cancelled {
        "cancel_requested"
    } else {
        "active"
    })
    .bind(crate::agent::objective::current_process_instance())
    .bind(cancelled.then_some(now))
    .bind(now)
    .bind(now)
    .execute(&mut *tx)
    .await?;

    let existing_segment = sqlx::query_as::<_, (String, i64)>(
        "SELECT id, ordinal FROM chat_task_segments
         WHERE session_id=? AND goal_root_turn_id=?",
    )
    .bind(session_id)
    .bind(&root_turn_id)
    .fetch_optional(&mut *tx)
    .await?;
    let (segment_id, ordinal) = if let Some(existing) = existing_segment {
        existing
    } else {
        let ordinal: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(ordinal), 0) + 1 FROM chat_task_segments WHERE session_id=?",
        )
        .bind(session_id)
        .fetch_one(&mut *tx)
        .await?;
        let segment_id = Uuid::new_v4().to_string();
        let title: String = content.chars().take(60).collect();
        sqlx::query(
            "INSERT INTO chat_task_segments
             (id, session_id, ordinal, title, status, goal_root_turn_id,
              previous_segment_id, created_at, updated_at)
             VALUES (?, ?, ?, ?, 'active', ?, NULL, ?, ?)",
        )
        .bind(&segment_id)
        .bind(session_id)
        .bind(ordinal)
        .bind(if title.trim().is_empty() {
            "新任务"
        } else {
            &title
        })
        .bind(&root_turn_id)
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        (segment_id, ordinal)
    };

    let existing_turn = sqlx::query_as::<_, (String, Option<String>, String)>(
        "SELECT session_id, objective_id, status FROM chat_turn_state WHERE root_turn_id=?",
    )
    .bind(&root_turn_id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some((bound_session, _, _)) = existing_turn.as_ref() {
        if bound_session != session_id {
            return Err(AppError::Other(
                "chat root turn is already bound to another session".into(),
            ));
        }
    } else {
        sqlx::query(
            "INSERT INTO chat_turn_state
             (root_turn_id, session_id, task_segment_id, revision, phase, status,
              started_at, updated_at, recent_activity_kind, recent_activity_label)
             VALUES (?, ?, ?, 1, 'planning', 'active', ?, ?,
                     'turn_started', '正在理解任务')",
        )
        .bind(&root_turn_id)
        .bind(session_id)
        .bind(&segment_id)
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    }

    let mut resolution =
        resolve_open_chat_objective_continuation_in_tx(&mut tx, session_id, &root_turn_id, ordinal)
            .await?;
    let archived: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM execution_workspaces WHERE session_id=? AND state='closed')")
        .bind(session_id).fetch_one(&mut *tx).await?;
    // Resolve the original router intent before considering any workspace rollover.
    let router_chat = if fresh_user_message && existing_turn.is_none() && !cancelled
        && matches!(origin, crate::agent::objective::TurnOrigin::User) {
        Box::pin(resolve_router_chat(&mut tx, session_id, &root_turn_id, control, now, &mut resolution)).await?
    } else { false };
    let mut rollover = false;
    if archived && !router_chat {
        let reject = |why: &str| AppError::Other(format!("MANAGED_WORKSPACE_ARCHIVED: {why}；未启动执行"));
        let candidate = match &resolution {
            ChatContinuationResolution::Unique { objective_id, .. } => Some(objective_id),
            ChatContinuationResolution::AlreadyBound { .. } => return Err(reject("请求已有执行绑定")),
            ChatContinuationResolution::Ambiguous => return Err(reject("历史执行身份不唯一")),
            ChatContinuationResolution::None => None,
        };
        if let Some(id) = candidate {
            let closed: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM execution_workspaces WHERE objective_id=? AND state='closed')").bind(id).fetch_one(&mut *tx).await?;
            if closed {
                if !fresh_user_message || existing_turn.is_some() || !origin.is_user() || cancelled || crate::agent::is_contextual_approval(content) {
                    return Err(reject("无法确认独立的新用户请求"));
                }
                let safe: bool = sqlx::query_scalar("SELECT EXISTS(
                    SELECT 1 FROM objectives o JOIN execution_workspaces w ON w.objective_id=o.id
                    JOIN sessions s ON s.id=o.session_id AND s.id=w.session_id
                    WHERE o.id=? AND s.id=? AND w.state='closed' AND s.cwd=w.repo_root
                    AND s.delivery_mode='thin' AND o.status='active' AND o.side_effect_started=0 AND o.delivery_run_id IS NULL
                    AND o.lease_owner IS NULL AND o.lease_expires_at IS NULL AND o.remediation_id IS NULL AND o.next_observation_at IS NULL
                    AND NOT EXISTS(SELECT 1 FROM side_effect_receipts WHERE objective_id=o.id AND status<>'reconciled')
                    AND NOT EXISTS(SELECT 1 FROM permission_intents WHERE session_id=s.id AND status='pending')
                    AND NOT EXISTS(SELECT 1 FROM tool_calls k JOIN messages m ON m.id=k.message_id WHERE m.session_id=s.id AND COALESCE(k.status,'') NOT IN ('done','denied','error','blocked'))
                    AND NOT EXISTS(SELECT 1 FROM session_liveness_leases l WHERE l.session_id=s.id AND l.deadline_at>?
                        AND NOT EXISTS(SELECT 1 FROM chat_run_controls own WHERE own.session_id=s.id AND own.run_instance_id=? AND own.root_turn_id=?
                            AND own.status='active' AND own.created_process_instance=l.process_instance AND l.owner_id=own.run_instance_id
                            AND l.root_turn_id=own.root_turn_id AND l.objective_id IS NULL))
                    AND NOT EXISTS(SELECT 1 FROM model_route_attempts WHERE session_id=s.id AND (completed_at IS NULL OR side_effect_started=1))
                    AND w.lease_owner IS NULL AND w.lease_expires_at IS NULL
                    AND NOT EXISTS(SELECT 1 FROM delivery_runs WHERE objective_id=o.id)
                    AND NOT EXISTS(SELECT 1 FROM chat_run_controls WHERE session_id=s.id AND run_instance_id<>? AND (status NOT IN ('completed','cancelled') OR settled_at IS NULL))
                    AND NOT EXISTS(SELECT 1 FROM chat_turn_state WHERE session_id=s.id AND root_turn_id<>? AND (status NOT IN ('completed','finalizing','interrupted','cancelled','failed_setup','failed_internal','superseded') OR completed_at IS NULL OR NULLIF(terminal_reason,'') IS NULL))
                    AND EXISTS(SELECT 1 FROM chat_turn_state t JOIN chat_task_segments g ON g.id=t.task_segment_id JOIN chat_run_controls c ON c.root_turn_id=t.root_turn_id AND c.session_id=t.session_id WHERE t.objective_id=o.id AND t.session_id=s.id AND g.ordinal=? AND c.objective_id=o.id AND c.objective_revision=o.revision AND c.status='completed' AND c.settled_at IS NOT NULL AND t.status IN ('completed','finalizing','failed_setup','failed_internal'))
                )").bind(id).bind(session_id).bind(now).bind(&control.run_instance_id).bind(&root_turn_id)
                    .bind(&control.run_instance_id).bind(&root_turn_id).bind(ordinal-1).fetch_one(&mut *tx).await?;
                if !safe { return Err(reject("旧执行未确认收尾、项目不匹配或存在副作用风险")); }
                for (table, query) in [
                    ("background_tasks", "SELECT EXISTS(SELECT 1 FROM background_tasks WHERE session_id=? AND (status NOT IN ('exited','failed','timed_out','cancelled','stopped') OR wake_state NOT IN ('none','delivered')))"),
                    ("thin_session_state", "SELECT EXISTS(SELECT 1 FROM thin_session_state WHERE session_id=? AND (state<>'ended' OR failure_signature='round_stopped'))"),
                    ("thin_external_observations", "SELECT EXISTS(SELECT 1 FROM thin_external_observations WHERE session_id=? AND completed_reason IS NULL)"),
                ] {
                    if sqlx::query_scalar::<_,bool>("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?)").bind(table).fetch_one(&mut *tx).await?
                        && sqlx::query_scalar::<_,bool>(query).bind(session_id).fetch_one(&mut *tx).await? {
                        return Err(reject("会话仍有后台任务或未结束的等待"));
                    }
                }
                let changed = crate::agent::objective::transition_objective_in_tx(
                    &mut tx, id, "chat_command", "archived_workspace_new_turn", now,
                    sqlx::query("UPDATE objectives SET status=?,revision=revision+1,completed_at=?,updated_at=? WHERE id=? AND status='active'")
                        .bind(crate::agent::objective::ObjectiveStatus::LegacyOrphan.as_str()).bind(now).bind(now).bind(id),
                ).await?;
                if changed != 1 { return Err(reject("旧执行归属已变化")); }
                sqlx::query("UPDATE sessions SET delivery_authorized=0,delivery_ceiling=NULL WHERE id=?").bind(session_id).execute(&mut *tx).await?;
                rollover = true;
                resolution = ChatContinuationResolution::None;
            }
        }
    }
    // The local router coordinates workers; it is not itself a development task.
    // Upgrade only on fresh human admission, never on startup, replay or wake.
    async fn resolve_router_chat(
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>, session_id: &str,
        root_turn_id: &str, control: &crate::ChatRunControl, now: i64,
        resolution: &mut ChatContinuationResolution,
    ) -> Result<bool, AppError> {
        let mut router_chat = false;
        if sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM sessions WHERE id=? AND kind='project_pm')")
            .bind(session_id).fetch_one(&mut **tx).await?
    {
        router_chat = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM project_pm_sessions p WHERE session_id=?
             AND project_identity='local-router' AND merged_into IS NULL
             AND NOT EXISTS(SELECT 1 FROM pm_work_items WHERE pm_session_id=p.session_id AND status NOT IN ('done','failed'))
             AND NOT EXISTS(SELECT 1 FROM pm_decisions WHERE pm_session_id=p.session_id AND status='pending')
             AND NOT EXISTS(SELECT 1 FROM chat_run_controls WHERE session_id=p.session_id AND run_instance_id<>? AND settled_at IS NULL)
             AND NOT EXISTS(SELECT 1 FROM delivery_runs WHERE session_id=p.session_id)
             AND NOT EXISTS(SELECT 1 FROM permission_intents WHERE session_id=p.session_id AND status IN ('pending','allowed')))")
            .bind(session_id).bind(&control.run_instance_id).fetch_one(&mut **tx).await?;
        if router_chat && sqlx::query_scalar::<_,bool>("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='background_tasks')").fetch_one(&mut **tx).await? {
            router_chat = !sqlx::query_scalar::<_,bool>("SELECT EXISTS(SELECT 1 FROM background_tasks WHERE session_id=? AND status='running')").bind(session_id).fetch_one(&mut **tx).await?;
        }
        if router_chat {
            let spaces = sqlx::query_as::<_,(String,String,String,String,bool)>(
                "SELECT objective_id,worktree_path,branch_name,base_sha,coalesce(state='active' AND head_sha=base_sha
                 AND canonical_pr_number IS NULL AND canonical_pr_url IS NULL AND failure_code IS NULL
                 AND lease_expires_at<=?,0) FROM execution_workspaces WHERE session_id=? AND state!='closed' LIMIT 2")
                .bind(now).bind(session_id).fetch_all(&mut **tx).await?;
            router_chat = match (spaces.as_slice(), &*resolution) {
                ([], _) => true,
                ([(owner,path,branch,base,true)], ChatContinuationResolution::None) =>
                    sqlx::query_scalar::<_,bool>("SELECT EXISTS(SELECT 1 FROM objectives WHERE id=? AND session_id=? AND status='legacy_orphan' AND failure_code='completion_blocker_not_recorded')").bind(owner).bind(session_id).fetch_one(&mut **tx).await?
                    && crate::agent::execution_workspace::untouched_router_workspace(std::path::Path::new(path), branch, base),
                ([(owner,path,branch,base,true)], ChatContinuationResolution::Unique { objective_id, .. }) if owner == objective_id =>
                    crate::agent::execution_workspace::untouched_router_workspace(std::path::Path::new(path), branch, base),
                _ => false,
            };
        }
        if router_chat {
            router_chat = match &*resolution {
                ChatContinuationResolution::None => true,
                ChatContinuationResolution::Unique { objective_id, .. } => {
                    // This specific legacy wait has no owner or action. Preserve its
                    // history without treating it as completed or replaying it.
                    use crate::agent::objective::{transition_objective_in_tx, settle_superseded_chat_turns_in_tx, ObjectiveStatus};
                    let eligible = sqlx::query_scalar::<_, i64>("SELECT revision FROM objectives
                        WHERE id=? AND session_id=? AND status='waiting_system' AND kind='local_mutation'
                        AND failure_code='completion_blocker_not_recorded' AND autonomous_completion=1
                        AND task_id IS NULL AND delivery_run_id IS NULL AND next_observation_at IS NULL
                        AND recovery_owner IS NULL AND remediation_id IS NULL AND requires_user_action=0
                        AND request_key IS NULL AND (lease_owner IS NULL OR lease_expires_at<=?)
                        AND output_started=1 AND side_effect_started=0
                        AND NOT EXISTS(SELECT 1 FROM side_effect_receipts WHERE objective_id=objectives.id)
                        AND EXISTS(SELECT 1 FROM sessions WHERE id=objectives.session_id AND delivery_mode='legacy')
                        AND NOT EXISTS(SELECT 1 FROM delivery_stop_fences WHERE session_id=objectives.session_id)
                        AND NOT EXISTS(SELECT 1 FROM chat_turn_state WHERE objective_id=objectives.id AND objective_revision>objectives.revision)
                        AND EXISTS(SELECT 1 FROM chat_run_controls WHERE objective_id=objectives.id AND status='completed' AND settled_at IS NOT NULL)")
                        .bind(objective_id).bind(session_id).bind(now).fetch_optional(&mut **tx).await?;
                    if let Some(revision) = eligible {
                        let changed = transition_objective_in_tx(
                            tx, objective_id, "local_router", "unowned_legacy_chat_wait", now,
                            sqlx::query("UPDATE objectives SET status=?, revision=revision+1, updated_at=?, completed_at=?
                                WHERE id=? AND session_id=? AND revision=? AND status='waiting_system'
                                AND side_effect_started=0 AND NOT EXISTS(SELECT 1 FROM side_effect_receipts WHERE objective_id=objectives.id)")
                                .bind(ObjectiveStatus::LegacyOrphan.as_str()).bind(now).bind(now)
                                .bind(objective_id).bind(session_id).bind(revision),
                        ).await?;
                        if changed != 1 {
                            return Err(AppError::Other("local router objective revision conflict".into()));
                        }
                        settle_superseded_chat_turns_in_tx(tx, objective_id, Some(root_turn_id),
                            "superseded_by_user_reprompt", now).await.map_err(|e| AppError::Other(e.to_string()))?;
                        true
                    } else { false }
                }
                _ => false,
            };
            if router_chat {
                *resolution = ChatContinuationResolution::None;
                sqlx::query("UPDATE sessions SET delivery_mode='thin' WHERE id=? AND delivery_mode='legacy'")
                    .bind(session_id).execute(&mut **tx).await?;
            }
        }
    }
        Ok(router_chat)
    }
    // M129 R3: an ambiguous identity is a system-side bookkeeping condition, not
    // a reason to refuse the human's message. It falls through to a new turn that
    // still carries the full session history, and the reconciliation vocabulary
    // never reaches the transcript.
    let legacy_continuation = if matches!(
        resolution,
        ChatContinuationResolution::None | ChatContinuationResolution::Ambiguous
    )
        && crate::agent::is_contextual_approval(content)
    {
        sqlx::query_as::<_, (String, String)>(
            "SELECT segment.id, segment.goal_root_turn_id
             FROM chat_task_segments segment
             LEFT JOIN chat_turn_state turn
               ON turn.root_turn_id=segment.goal_root_turn_id
             WHERE segment.session_id=? AND segment.ordinal<?
               AND (turn.objective_id IS NULL OR turn.objective_id='')
             ORDER BY segment.ordinal DESC LIMIT 1",
        )
        .bind(session_id)
        .bind(ordinal)
        .fetch_optional(&mut *tx)
        .await?
    } else {
        None
    };
    // M129 R1/R2: an ended prior turn with an identity-free (or fully settled)
    // history is an ordinary "approve what you just proposed" follow-up. It must
    // never be refused and must never be a dead end: the message is admitted as a
    // new turn that still sees the whole conversation.
    let setup = match resolution {
        ChatContinuationResolution::AlreadyBound { objective_id } => ChatContinuationSetup {
            continuation_root_turn_id: None,
            previous_segment_id: None,
            expected_objective_id: Some(objective_id),
            driver: None,
        },
        ChatContinuationResolution::Unique {
            objective_id,
            continuation_root_turn_id,
            previous_segment_id,
            driver,
        } => ChatContinuationSetup {
            continuation_root_turn_id: Some(continuation_root_turn_id),
            previous_segment_id: Some(previous_segment_id),
            expected_objective_id: Some(objective_id),
            driver: Some(driver),
        },
        ChatContinuationResolution::None | ChatContinuationResolution::Ambiguous => {
            ChatContinuationSetup {
                continuation_root_turn_id: legacy_continuation.as_ref().map(|(_, root)| root.clone()),
                previous_segment_id: legacy_continuation.map(|(segment, _)| segment),
                expected_objective_id: None,
                driver: None,
            }
        }
    };

    let assistant_candidates = sqlx::query_scalar::<_, String>(
        "SELECT message.content FROM messages message
         WHERE message.session_id=? AND message.role='assistant'
           AND (message.completion_state IS NULL OR message.completion_state='')
           AND NOT EXISTS (
             SELECT 1 FROM gate_events gate
             WHERE gate.message_id=message.id AND gate.kind='rejected_candidate')
         ORDER BY message.created_at DESC, message.rowid DESC",
    )
    .bind(session_id)
    .fetch_all(&mut *tx)
    .await?;
    let previous_assistant = assistant_candidates.into_iter().find(|message| {
        !crate::agent::is_contextual_approval(content)
            || crate::agent::proposal_capability(message).is_some()
    });
    // β (2026-09-28): the ONLY structured source of a hard read-only turn is the
    // caller's declaration on the delegated task. Read it from durable storage on
    // every turn: it survives restarts, and no wording — including a sentence
    // inserted mid-run — can turn such a turn writable.
    let structured_read_only =
        crate::storage::tasks::sub_session_read_only(&mut *tx, session_id).await?;
    let wording_constraint = crate::agent::constraint_audit_payload(content);
    let delivery_authorized: i64 =
        sqlx::query_scalar("SELECT delivery_authorized FROM sessions WHERE id=?")
            .bind(session_id)
            .fetch_one(&mut *tx)
            .await?;
    // M48: one shared decision, so the GUI path cannot drift from the background
    // entry. An explicit authorization sentence outranks question/hesitation
    // cues in the same message; only a revocation or an explicit read-only
    // directive lowers it.
    // Recovery prompts can quote old constraints but cannot change user-owned authority.
    let authority_text = if matches!(origin, crate::agent::objective::TurnOrigin::User) { content } else { "" };
    let (mut contract, delivery_update) = crate::agent::resolve_turn_delivery_authorization(
        if rollover { None } else { previous_assistant.as_deref() },
        authority_text,
        crate::agent::TurnIntent {
            structured_read_only,
        },
        delivery_authorized != 0,
    );
    match delivery_update {
        crate::agent::DeliveryAuthorizationUpdate::Revoked => {
            sqlx::query("UPDATE sessions SET delivery_authorized=0 WHERE id=?")
                .bind(session_id)
                .execute(&mut *tx)
                .await?;
            // M116-R2: a revoked session must not keep a stale ceiling that a
            // later, unrelated grant would inherit.
            let _ = sqlx::query("UPDATE sessions SET delivery_ceiling=NULL WHERE id=?")
                .bind(session_id)
                .execute(&mut *tx)
                .await?;
        }
        crate::agent::DeliveryAuthorizationUpdate::Granted => {
            // M47 R4: only fresh explicit authorization may lift a delivery stop.
            // An existing root replay or a concurrent stop must never unfence it.
            if fresh_user_message && !cancelled {
                sqlx::query("DELETE FROM delivery_stop_fences WHERE session_id=?")
                    .bind(session_id)
                    .execute(&mut *tx)
                    .await?;
            }
            sqlx::query("UPDATE sessions SET delivery_authorized=1 WHERE id=?")
                .bind(session_id)
                .execute(&mut *tx)
                .await?;
            // M116-R2: keep the ceiling the user actually wrote down
            // ("授权交付（ceiling: merged）") instead of only recording that some
            // delivery was authorized. Without this the first delivery falls back
            // to the global setting and can be recorded below what the dispatch
            // authorized. A message that declares no ceiling leaves the previous
            // value alone; nothing here can widen the global `off`.
            if let Some(declared) = crate::agent::declared_delivery_ceiling(content) {
                let _ = sqlx::query("UPDATE sessions SET delivery_ceiling=? WHERE id=?")
                    .bind(declared.label())
                    .bind(session_id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        crate::agent::DeliveryAuthorizationUpdate::Unchanged => {}
    }

    // A calendar instruction is independent of other workers. Never consume
    // an existing objective, a system wake, or an untrusted worker transition.
    let local_ack = if fresh_user_message && existing_turn.is_none() && !cancelled
        && origin.is_user()
        && setup.continuation_root_turn_id.is_none() && setup.expected_objective_id.is_none() {
        Box::pin(super::pm_tasks::configure(&mut tx, session_id, content, now)).await?
    } else { None };
    let objective_kind = if router_chat || local_ack.is_some() {
        crate::agent::objective::ObjectiveKind::Informational
    } else {
        chat_objective_kind(contract.capability, content)
    };
    let store = crate::agent::objective::ObjectiveStore::new(pool.clone());
    let mut objective = store
        .ensure_or_continue_chat_objective_in_tx_with_origin(
            &mut tx,
            session_id,
            &root_turn_id,
            setup.continuation_root_turn_id.as_deref(),
            objective_kind,
            chat_requested_acceptance(objective_kind, content),
            origin,
        )
        .await
        .map_err(|error| AppError::Other(error.to_string()))?;
    // β (2026-09-28): best-effort audit — the turn carried a wording-level
    // constraint, it became an instruction, and it had no capability effect.
    // It is written on the SAME transaction that just created the Objective:
    // the pool writer could not see that uncommitted row, and SQLite admits one
    // writer, so it waited out `busy_timeout` and silently dropped the event
    // (production: 0 `turn_wording_constraint` rows). Recording still must
    // never block turn admission, so failures only log (same semantics as
    // `record_failure_detail`).
    if let Some(payload) = wording_constraint.as_ref() {
        store
            .record_turn_wording_constraint_in_tx(&mut tx, &objective.id, payload)
            .await;
    }
    if setup
        .expected_objective_id
        .as_deref()
        .is_some_and(|expected| expected != objective.id)
    {
        return Err(AppError::Other(
            "opaque Objective identity changed during admission".into(),
        ));
    }
    if let Some(previous_segment_id) = setup.previous_segment_id.as_deref() {
        if previous_segment_id == segment_id {
            return Err(AppError::Other(
                "chat continuation refused a self-referential segment".into(),
            ));
        }
        sqlx::query(
            "UPDATE chat_task_segments SET previous_segment_id=?
             WHERE id=? AND session_id=? AND previous_segment_id IS NULL",
        )
        .bind(previous_segment_id)
        .bind(&segment_id)
        .bind(session_id)
        .execute(&mut *tx)
        .await?;
    }
    if let Some(driver) = setup.driver.as_deref() {
        sqlx::query(
            "UPDATE chat_turn_state SET user_reprompt_driver=?
             WHERE root_turn_id=? AND session_id=? AND objective_id=?",
        )
        .bind(driver)
        .bind(&root_turn_id)
        .bind(session_id)
        .bind(&objective.id)
        .execute(&mut *tx)
        .await?;
    }
    let bound = sqlx::query(
        "UPDATE chat_run_controls
         SET objective_id=?, objective_revision=?, updated_at=?
         WHERE run_instance_id=? AND session_id=? AND root_turn_id=?
           AND status IN ('active','cancel_requested')
           AND (objective_id IS NULL
                OR (objective_id=? AND objective_revision=?))
           AND EXISTS (
             SELECT 1 FROM chat_turn_state turn
             WHERE turn.root_turn_id=? AND turn.session_id=?
               AND turn.objective_id=?)",
    )
    .bind(&objective.id)
    .bind(objective.revision)
    .bind(now)
    .bind(&control.run_instance_id)
    .bind(session_id)
    .bind(&root_turn_id)
    .bind(&objective.id)
    .bind(objective.revision)
    .bind(&root_turn_id)
    .bind(session_id)
    .bind(&objective.id)
    .execute(&mut *tx)
    .await?;
    if bound.rows_affected() != 1 {
        return Err(AppError::Other(
            "chat run final Objective binding changed during admission".into(),
        ));
    }
    let control_status: String =
        sqlx::query_scalar("SELECT status FROM chat_run_controls WHERE run_instance_id=?")
            .bind(&control.run_instance_id)
            .fetch_one(&mut *tx)
            .await?;
    let mut already_settled = existing_turn
        .as_ref()
        .is_some_and(|(_, _, status)| matches!(status.as_str(), "completed" | "cancelled"));
    // R6: only a newly admitted user turn may reopen a stopped thin session.
    // Background recovery and late writes cannot clear the cancellation.
    let has_thin_state: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='thin_session_state'",
    ).fetch_one(&mut *tx).await?;
    if fresh_user_message
        && (origin.is_user() || matches!(origin, crate::agent::objective::TurnOrigin::SystemWake))
        && control_status != "cancel_requested"
        && has_thin_state == 1
    {
        // A successfully admitted system wake owns a real executor just like a
        // human turn. Keeping the projection at waiting_wake after admission
        // makes the durable message visible but leaves health/liveness convinced
        // that no turn started (M304b/R5).
        sqlx::query("UPDATE thin_session_state SET state='running',reason=NULL,waiting_for=NULL,wake_source=NULL,question=NULL,updated_at=? WHERE session_id=?")
            .bind(now).bind(session_id).execute(&mut *tx).await?;
    }
    if origin.is_user() {
        // A single accepted turn also settles queued copies of that exact input.
        sqlx::query("UPDATE queued_dispatch_messages SET status='delivered', delivered_at=?, updated_at=?, failure_reason=NULL WHERE session_id=? AND root_turn_id=? AND content=? AND status IN ('queued','delivering')")
            .bind(now).bind(now).bind(session_id).bind(&root_turn_id).bind(content).execute(&mut *tx).await?;
    }
    if let Some(ack) = local_ack {
        if control_status != "active" || control.cancel.load(Ordering::SeqCst) {
            return Err(AppError::Other("周报设置已取消".into()));
        }
        Box::pin(super::pm_tasks::acknowledge(&mut tx, session_id, &root_turn_id, &mut objective, &ack, now)).await?;
        already_settled = true;
    }
    tx.commit().await?;
    if already_settled {
        crate::agent::turn_view::changed(session_id);
    }
    Ok(ChatAdmissionReceipt {
        root_turn_id,
        // A draft may already have a user message. Only the transaction
        // that creates the turn can establish its first directory binding.
        directory_entry: if existing_turn.is_none() {
            turn_directory::Entry::FirstAdmission
        } else {
            turn_directory::Entry::Resume
        },
        objective,
        contract,
        cancel_requested: control_status == "cancel_requested",
        continuation_driver: setup.driver,
        already_settled,
    })
}

/// Test-facing entry point: the same continuation resolution the admission
/// transaction performs, run on its own connection so a probe can inspect the
/// resulting state without holding a turn open.
#[cfg(test)]
async fn resolve_open_chat_objective_continuation(
    pool: &sqlx::SqlitePool,
    session_id: &str,
    root_turn_id: &str,
    current_ordinal: i64,
) -> Result<ChatContinuationResolution, AppError> {
    let mut tx = pool.begin().await?;
    let resolution = resolve_open_chat_objective_continuation_in_tx(
        &mut tx,
        session_id,
        root_turn_id,
        current_ordinal,
    )
    .await?;
    tx.commit().await?;
    Ok(resolution)
}

impl ChatRunningSetupGuard {
    fn new(
        chat_cancels: crate::ChatCancelMap,
        session_id: String,
        control: Arc<crate::ChatRunControl>,
    ) -> Self {
        Self {
            chat_cancels,
            session_id,
            control,
            durable_db: None,
            document_retry: None,
            #[cfg(not(test))]
            event_app: None,
            armed: true,
        }
    }

    fn attach_durable_db(&mut self, db: sqlx::SqlitePool) {
        self.durable_db = Some(db);
    }

    #[cfg(not(test))]
    fn attach_event_app(&mut self, app: AppHandle) {
        self.event_app = Some(app);
    }

    /// Explicit early-return seam for every fallible operation after atomic
    /// admission. Drop remains the panic/cancellation fallback, but ordinary
    /// setup errors await their durable recovery receipt before the command
    /// reports success to the frontend.
    async fn settle_now(&mut self, failure_text: Option<&str>) -> Result<(), AppError> {
        self.settle_with_claim(failure_text, None).await
    }

    async fn settle_with_claim(
        &mut self, failure_text: Option<&str>,
        permit: Option<&codefactory_agent_loop::tool::MutationPermit>,
    ) -> Result<(), AppError> {
        if !self.armed {
            return Ok(());
        }
        let Some(db) = self.durable_db.as_ref() else {
            return Err(AppError::Other(
                "admitted chat setup has no durable database handle".into(),
            ));
        };
        if failure_text == Some(attachment_staging::UNVERIFIED)
            && !crate::agent::thin::is_thin(db, &self.session_id).await
        {
            self.document_retry = Some((attachment_staging::UNVERIFIED, permit.cloned()));
        }
        #[cfg(not(test))]
        converge_and_project_aborted_chat_setup(
            db,
            &self.chat_cancels,
            &self.control,
            &self.session_id,
            self.event_app.as_ref(),
            failure_text,
            permit,
        )
        .await?;
        #[cfg(test)]
        {
            converge_setup_with_claim(db, &self.control, &self.session_id, failure_text, permit).await?;
            clear_chat_running_if_current(&self.chat_cancels, &self.session_id, &self.control)
                .await;
        }
        self.armed = false;
        Ok(())
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ChatRunningSetupGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let chat_cancels = self.chat_cancels.clone();
        let session_id = self.session_id.clone();
        let control = self.control.clone();
        let durable_db = self.durable_db.clone();
        let (reason, permit) = match self.document_retry.take() {
            Some((reason, permit)) => (Some(reason), permit),
            None => (None, None),
        };
        #[cfg(not(test))]
        let event_app = self.event_app.clone();
        tokio::spawn(async move {
            if control.durable {
                if let Some(db) = durable_db {
                    let mut retry_attempt = 0_u32;
                    loop {
                        #[cfg(not(test))]
                        let convergence = converge_and_project_aborted_chat_setup(
                            &db,
                            &chat_cancels,
                            &control,
                            &session_id,
                            event_app.as_ref(),
                            reason,
                            permit.as_ref(),
                        )
                        .await;
                        #[cfg(test)]
                        let convergence = async {
                            converge_setup_with_claim(&db, &control, &session_id, reason, permit.as_ref()).await?;
                            clear_chat_running_if_current(&chat_cancels, &session_id, &control)
                                .await;
                            Ok::<(), AppError>(())
                        }
                        .await;
                        match convergence {
                            Ok(()) => break,
                            Err(error) => {
                                retry_attempt = retry_attempt.saturating_add(1);
                                tracing::error!(
                                    run_instance_id = %control.run_instance_id,
                                    retry_attempt,
                                    %error,
                                    "failed to converge admitted chat setup; retrying without user input"
                                );
                                tokio::time::sleep(std::time::Duration::from_millis(
                                    100 * i64::from(retry_attempt.min(50)) as u64,
                                ))
                                .await;
                            }
                        }
                    }
                    return;
                }
            }
            clear_chat_running_if_current(&chat_cancels, &session_id, &control).await;
        });
    }
}

pub(crate) async fn deliver_queued_head(
    app: AppHandle,
    db: &sqlx::SqlitePool,
    session_id: &str,
) -> Result<(), AppError> {
    use tauri::Manager;
    let state = app.state::<AppState>();
    let busy = state.chat_cancels.lock().await.contains_key(session_id);
    consume_queued_head(db, session_id, busy, |row| {
        use crate::agent::objective::TurnOrigin;
        let origin = if row.client_message_id.starts_with("pm-send:") {
            TurnOrigin::Orchestrator
        } else {
            TurnOrigin::User
        };
        Box::pin(send_message_with_origin(
            app.clone(), session_id.to_owned(), row.content, Some(row.root_turn_id),
            origin, Some((row.id, row.attempts)), state, app.state::<Arc<McpManager>>(),
        ))
    }).await
}

async fn consume_queued_head<F, Fut>(
    db: &sqlx::SqlitePool,
    session_id: &str,
    busy: bool,
    send: F,
) -> Result<(), AppError>
where
    F: FnOnce(super::queued_delivery::QueuedDispatchMessage) -> Fut,
    Fut: std::future::Future<Output = Result<(), AppError>>,
{
    use super::queued_delivery as queue;
    if busy {
        return Ok(());
    }
    let Some(row) = queue::claim_next_background(db, session_id).await? else { return Ok(()); };
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?)")
        .bind(session_id).fetch_one(db).await?;
    if !exists {
        queue::mark_failed(db, session_id, &row.id, "session was deleted before delivery").await?;
        return Ok(());
    }
    let result = send(row.clone()).await;
    // Admission marks the row delivered in the same transaction as the user
    // turn. Releasing a claim after that point is a no-op.
    queue::release_claim(db, &row).await?;
    result
}

#[derive(serde::Deserialize)]
pub struct RendererQueueClaim {
    id: String,
    attempts: i64,
}

#[tauri::command]
pub async fn send_message(
    app: AppHandle,
    session_id: String,
    content: String,
    root_turn_id: Option<String>,
    queue_claim: Option<RendererQueueClaim>,
    state: State<'_, AppState>,
    mcp: State<'_, Arc<McpManager>>,
) -> Result<(), AppError> {
    send_message_with_origin(
        app.clone(),
        session_id,
        content,
        root_turn_id,
        crate::agent::objective::TurnOrigin::User,
        queue_claim.map(|claim| (claim.id, claim.attempts)),
        state,
        mcp,
    )
    .await
}

async fn send_message_with_origin(
    app: AppHandle,
    session_id: String,
    content: String,
    root_turn_id: Option<String>,
    origin: crate::agent::objective::TurnOrigin,
    claim: Option<(String, i64)>,
    state: State<'_, AppState>,
    mcp: State<'_, Arc<McpManager>>,
) -> Result<(), AppError> {
    let preparation_started = std::time::Instant::now();
    // Register cancellation before any database, model, or credential work so
    // a stop click cannot race the command's setup phase.
    let run_control = Arc::new(crate::ChatRunControl::pending());
    let cancel_flag = run_control.cancel.clone();
    admit_chat_run(
        &state.chat_cancels,
        &state.update_restart_reserved,
        &session_id,
        run_control.clone(),
    )
    .await?;
    let mut running_setup_guard = ChatRunningSetupGuard::new(
        state.chat_cancels.clone(),
        session_id.clone(),
        run_control.clone(),
    );
    let db = state.db.read().await.clone();
    running_setup_guard.attach_durable_db(db.clone());
    let admission = admit_turn_with_queue_claim(
        &db,
        &run_control,
        &session_id,
        root_turn_id.as_deref(),
        &content,
        origin,
        claim.as_ref().map(|(id, attempt)| (id.as_str(), *attempt)),
    )
    .await?;
    tracing::debug!(stage = "admission", elapsed_ms = preparation_started.elapsed().as_millis() as u64, "first request preparation");
    let setup_started = std::time::Instant::now();
    let root_turn_id = admission.root_turn_id;
    let objective = admission.objective;
    let contract = admission.contract;
    // From this point every early return owns a committed user/root/Objective
    // receipt and therefore must end with one durable recovery/cancel result
    // plus one TurnSettled projection.
    #[cfg(not(test))]
    running_setup_guard.attach_event_app(app.clone());
    macro_rules! setup_or_recover {
        ($expression:expr) => {
            match $expression {
                Ok(value) => value,
                Err(error) => {
                    let setup_error: AppError = error.into();
                    tracing::warn!(
                        run_instance_id = %run_control.run_instance_id,
                        objective_id = %objective.id,
                        error = %setup_error,
                        "chat setup failed after atomic admission; transferring to system recovery"
                    );
                    // The tracing line above is not durable. Hand the same text
                    // to the recovery that outlives this process, so the abort
                    // stays explainable after a restart.
                    let setup_failure_text = setup_error.to_string();
                    if let Err(convergence_error) = running_setup_guard
                        .settle_now(Some(setup_failure_text.as_str()))
                        .await
                    {
                        // The still-armed Drop path keeps retrying the same
                        // durable identity after this command returns.
                        tracing::error!(
                            run_instance_id = %run_control.run_instance_id,
                            error = %convergence_error,
                            "chat setup recovery persistence deferred to guard retry"
                        );
                        return Err(convergence_error);
                    }
                    // M173: acknowledgement requires a runnable executor or
                    // a persisted automatic wake. A visible user wait is an
                    // explicit dispatch error, never delivered.
                    if crate::agent::thin::is_thin(&db, &session_id).await {
                        let thin = crate::agent::thin_state::load(&db, &session_id).await?;
                        if thin.is_some_and(|thin| thin.state == crate::agent::thin_state::SessionState::WaitingWake) {
                            return Ok(());
                        }
                    }
                    return Err(setup_error);
                }
            }
        };
    }
    if let Some(driver) = admission.continuation_driver.as_deref() {
        tracing::info!(
            objective_id = %objective.id,
            root_turn_id = %root_turn_id,
            continuation_driver = driver,
            "chat turn admitted as an exact Objective continuation"
        );
    }
    if admission.cancel_requested || admission.already_settled {
        let settled = if admission.cancel_requested {
            let cancelled = setup_or_recover!(
                consume_requested_chat_cancel(&db, &run_control.run_instance_id).await
            );
            setup_or_recover!(cancelled.ok_or_else(|| {
                AppError::Other("durable chat cancel disappeared after atomic admission".into())
            }))
        } else {
            setup_or_recover!(settle_chat_run_control(&db, &run_control.run_instance_id).await);
            objective.clone()
        };
        run_control.cancel.store(true, Ordering::SeqCst);
        setup_or_recover!(
            project_chat_objective(
                &db,
                &app,
                &format!("stream:{session_id}"),
                &root_turn_id,
                &settled,
            )
            .await
        );
        clear_chat_running_if_current(&state.chat_cancels, &session_id, &run_control).await;
        emit_chat_turn_settled(
            &app,
            &format!("stream:{session_id}"),
            &run_control,
            Some(&root_turn_id),
            Some(&settled.id),
            chat_settlement_status(&settled),
        );
        running_setup_guard.disarm();
        return Ok(());
    }

    let settings = state.settings.read().await.clone();

    // Fetch session for cwd + model
    let session = {
        let pool = state.db.read().await;
        sqlx::query_as::<_, crate::storage::Session>("SELECT * FROM sessions WHERE id = ?")
            .bind(&session_id)
            .fetch_one(&*pool)
            .await
    };
    let session = setup_or_recover!(session);
    // A router may delegate via its existing PM tools, but must not allocate
    // a development checkout for the coordination turn itself.
    let router_chat = objective.kind == crate::agent::objective::ObjectiveKind::Informational
        && setup_or_recover!(super::pm_runtime::is_local_router(&db, &session_id).await);
    let turn = turn_directory::Turn { session: &session_id, root: &root_turn_id, objective: &objective.id };
    let effective_cwd = setup_or_recover!(turn.resolve_chat_execution_cwd(
        || &app, &db, &session.cwd, contract.capability, router_chat,
        admission.directory_entry,
    ).await);
    // A placeholder can survive a crash between the first reply and its
    // background title request. Re-read the first real user message on every
    // later turn while the source is still placeholder so the next successful
    // turn repairs it. The title service has an in-process single-flight guard
    // and a database CAS, so recovery cannot overwrite manual titles.
    let title_user_message = if session.title_source == TITLE_SOURCE_PLACEHOLDER {
        let pool = state.db.read().await;
        let result = sqlx::query_scalar::<_, String>(
            "SELECT content FROM messages
             WHERE session_id = ? AND role = 'user'
               AND (completion_state IS NULL OR completion_state = '')
             ORDER BY created_at ASC, rowid ASC LIMIT 1",
        )
        .bind(&session_id)
        .fetch_optional(&*pool)
        .await;
        setup_or_recover!(result)
    } else {
        None
    };

    // Auto-checkpoint: capture the working-tree snapshot before the agent
    // starts so the user can revert with one click if anything goes wrong.
    // Best-effort: failures (non-git cwd, missing git binary, locked refs)
    // log and continue — we don't want to block the chat over a missing
    // safety net.
    if !router_chat && !contract.capability.is_read_only() {
        let label: String = content.chars().take(80).collect();
        match crate::agent::checkpoint::create(&effective_cwd, &label) {
            Ok(Some(sha)) => {
                let cp_id = Uuid::new_v4().to_string();
                let now = Utc::now().to_rfc3339();
                let pool = state.db.read().await;
                if let Err(e) = sqlx::query(
                    "INSERT INTO checkpoints (id, session_id, message_id, cwd, git_sha, label, created_at, reverted)
                     VALUES (?, ?, NULL, ?, ?, ?, ?, 0)",
                )
                .bind(&cp_id)
                .bind(&session_id)
                .bind(effective_cwd.to_string_lossy().into_owned())
                .bind(&sha)
                .bind(&label)
                .bind(&now)
                .execute(&*pool)
                .await
                {
                    tracing::warn!("checkpoint INSERT failed: {e}");
                } else {
                    app.emit("checkpoint-created", &session_id).ok();
                }
            }
            Ok(None) => {} // cwd not a git repo — silently skip
            Err(e) => tracing::warn!("checkpoint create failed: {e}"),
        }
    }

    tracing::debug!(stage = "workspace_checkpoint", elapsed_ms = setup_started.elapsed().as_millis() as u64, "first request preparation");
    let route_started = std::time::Instant::now();
    // Freeze all locally usable routes for this turn. This is a runtime
    // availability plan only: it never overwrites the user's preferred
    // endpoint/model in Settings.
    // Fetch history as the agent should see it — excludes gate-rejected drafts.
    // It is also the capability source for the frozen turn plan.
    let history = {
        let pool = state.db.read().await;
        setup_or_recover!(crate::storage::load_agent_history(&pool, &session_id).await)
    };
    let requires_vision = history.iter().any(|message| {
        !crate::agent::attachments::extract_openai_parts(&message.content).is_empty()
    });
    // A missing route may immediately hand this turn to model-availability
    // recovery. Bind its uploads in the admitted workspace before that wait.
    let history = setup_or_recover!(stage_chat_documents(
        history, &session.cwd, &effective_cwd, contract.capability,
        attachment_staging::Handoff {
            db: &db, turn, run: &run_control.run_instance_id, entry: admission.directory_entry,
            outputs: None,
        },
    ).await);
    let TurnRoute {
        settings: turn_settings,
        plan: route_plan,
        excluded: excluded_routes,
    } = setup_or_recover!(resolve_turn_route_with_history(
        &settings,
        session.endpoint_id.as_deref(),
        &session.model_id,
        &session.model_policy,
        requires_vision,
        &history,
    )
    .await);
    tracing::debug!(stage = "route_quota", elapsed_ms = route_started.elapsed().as_millis() as u64, "first request preparation");
    let primary_route = route_plan
        .candidates()
        .first()
        .expect("route plan always has a primary")
        .clone();
    // Persist a safe local fallback immediately after admitting the first
    // message. Model naming still waits for the turn to settle and can replace
    // this fallback through the title-source CAS.
    if let Some(message) = title_user_message.as_deref() {
        apply_local_title_fallback(
            &app,
            &db,
            &session_id,
            &primary_route,
            message,
            "awaiting_primary_turn",
        )
        .await;
    }
    let endpoint_name = primary_route.endpoint_name.clone();
    let endpoint_for_error = endpoint_name.clone();
    let resolved_model = primary_route.model_id.clone();
    let base_url = primary_route.base_url.clone();
    let api_key = String::new();
    let api_style = primary_route.api_style.clone();

    if endpoint_name == turn_settings.default_endpoint && resolved_model != session.model_id {
        tracing::warn!(
            "send_message: repaired session model '{}' to endpoint '{}' active model '{}'",
            session.model_id,
            turn_settings.default_endpoint,
            resolved_model
        );
        let pool = state.db.read().await;
        let now = Utc::now().timestamp_millis();
        setup_or_recover!(
            sqlx::query("UPDATE sessions SET model_id = ?, updated_at = ? WHERE id = ?")
                .bind(&resolved_model)
                .bind(now)
                .bind(&session_id)
                .execute(&*pool)
                .await
        );
        if let Ok(updated_session) =
            sqlx::query_as::<_, crate::storage::Session>("SELECT * FROM sessions WHERE id = ?")
                .bind(&session_id)
                .fetch_one(&*pool)
                .await
        {
            let event_name = format!("session_updated:{}", session_id);
            app.emit(&event_name, &updated_session).ok();
        }
    }

    tracing::info!(
        "send_message: endpoint={} model={} candidate_count={} excluded_count={}",
        endpoint_name,
        resolved_model,
        route_plan.candidates().len(),
        excluded_routes.len(),
    );

    // The execution contract and durable delivery grant were frozen in the
    // admission transaction. Recomputing either here would split the control
    // receipt from the provider run and could authorize a different revision.
    tracing::info!(
        "send_message: dispatch mode = {:?}, capability = {:?}",
        contract.mode,
        contract.capability
    );

    let db = state.db.read().await.clone();
    let objective_id = objective.id.clone();
    let settings_state = state.settings.clone();
    let settings_for_notify = state.settings.clone();
    let pending_permissions = state.pending_permissions.clone();
    let mcp_manager: Arc<McpManager> = Arc::clone(&mcp);

    // Spawn agent loop (non-blocking); emit Error event to frontend if it fails
    let app_clone = app.clone();
    let event_name = format!("stream:{}", session_id);
    let session_id_clone = session_id.clone();
    let root_turn_for_error = root_turn_id.clone();
    let objective_for_settlement = objective_id.clone();
    let objective_revision_for_settlement = objective.revision;
    let chat_cancels = state.chat_cancels.clone();
    let tracked_run_control = run_control.clone();
    let tracked_cancel_flag = cancel_flag.clone();
    let interjections = state.interjections.clone();
    let interjections_cleanup = state.interjections.clone();
    let completion_title_job =
        title_user_message.map(|message| (primary_route, is_low_information(&message), message));
    let fallback_title_job = completion_title_job.clone();
    let title_cancel_flag = tracked_cancel_flag.clone();
    tokio::spawn(async move {
        /// The turn's visible conclusion, used to name a session whose first
        /// user message is too thin to name on its own. Shared by the success
        /// and the failure path so a failed turn still gets a real name when it
        /// managed to write one.
        async fn latest_visible_assistant_summary(
            db: &sqlx::SqlitePool,
            session_id: &str,
        ) -> Option<String> {
            match sqlx::query_scalar::<_, String>(
                "SELECT content FROM messages
                 WHERE session_id = ? AND role = 'assistant'
                   AND (completion_state IS NULL OR completion_state = '')
                   AND TRIM(content) <> ''
                 ORDER BY created_at DESC, rowid DESC LIMIT 1",
            )
            .bind(session_id)
            .fetch_optional(db)
            .await
            {
                Ok(summary) => summary,
                Err(error) => {
                    tracing::warn!("session title assistant summary lookup failed: {error}");
                    None
                }
            }
        }
        let db_for_error = db.clone();
        let session_for_error = session_id_clone.clone();
        let loop_result = supervise_chat_task(async move {
            let mut agent = AgentLoop::new_with_mode(
                app,
                db,
                session_id_clone,
                endpoint_name,
                resolved_model,
                base_url,
                api_key,
                api_style,
                effective_cwd,
                settings_state,
                pending_permissions,
                mcp_manager,
                None,
                contract.mode,
            )
            .with_turn_capability(contract.capability)
            .with_turn_grants(contract.grants)
            .with_failover_plan(route_plan)
            .with_cancel(cancel_flag)
            .with_steer(interjections);
            agent.run_for_chat(history).await
        })
        .await;
        let mut deferred_title_job = None;
        if loop_result.is_ok() && !title_cancel_flag.load(Ordering::SeqCst) {
            if let Some((title_route, needs_summary, title_user_message)) = completion_title_job {
                let assistant_summary = if needs_summary {
                    latest_visible_assistant_summary(&db_for_error, &session_for_error).await
                } else {
                    None
                };
                if !needs_summary || assistant_summary.is_some() {
                    deferred_title_job = Some((title_route, title_user_message, assistant_summary));
                } else {
                    tracing::debug!(
                        "session title generation deferred: no_visible_assistant_summary"
                    );
                }
            }
        }
        if loop_result.is_err() && !title_cancel_flag.load(Ordering::SeqCst) {
            if let Some((title_route, _needs_summary, title_user_message)) = fallback_title_job {
                // A failed primary turn is not a reason to abandon the session's
                // name. Try once from the first user message (plus the turn's
                // visible conclusion when it wrote one) — the same input the
                // success path would use — and spend the local category
                // fallback only when that attempt cannot even start. A transient
                // failure, including the `database is locked` that resumes by
                // itself, must never burn the placeholder for good.
                let assistant_summary =
                    latest_visible_assistant_summary(&db_for_error, &session_for_error).await;
                let fallback_user_message = title_user_message.clone();
                if !spawn_title_generation(
                    app_clone.clone(),
                    db_for_error.clone(),
                    session_for_error.clone(),
                    title_route.clone(),
                    title_user_message,
                    assistant_summary,
                ) {
                    apply_local_title_fallback(
                        &app_clone,
                        &db_for_error,
                        &session_for_error,
                        &title_route,
                        &fallback_user_message,
                        "primary_turn_not_finished",
                    )
                    .await;
                }
            }
        }
        let mut steer_stopped = false;
        let mut settled_objective = match loop_result {
            Ok(outcome) => {
                match settle_chat_objective_from_outcome(
                    &db_for_error,
                    &app_clone,
                    &event_name,
                    &objective_for_settlement,
                    objective_revision_for_settlement,
                    &root_turn_for_error,
                    &outcome,
                    None,
                )
                .await
                {
                    Ok(settled) => Some(settled),
                    Err(error) => {
                        tracing::error!("failed to settle chat objective: {error}");
                        match recover_chat_settlement_failure(
                            &db_for_error,
                            &app_clone,
                            &event_name,
                            &objective_for_settlement,
                            objective_revision_for_settlement,
                            &root_turn_for_error,
                            &error.to_string(),
                        )
                        .await
                        {
                            Ok(settled) => Some(settled),
                            Err(recovery_error) => {
                                tracing::error!(
                                    "failed to recover chat settlement: {recovery_error}"
                                );
                                None
                            }
                        }
                    }
                }
            }
            Err(error_text) => {
                tracing::error!("Agent loop error: {error_text}");
                let auth_expired = is_chatgpt_auth_expired(&endpoint_for_error, &error_text);
                let settled = match settle_chat_objective_from_error(
                    &db_for_error,
                    &app_clone,
                    &event_name,
                    &objective_for_settlement,
                    objective_revision_for_settlement,
                    &root_turn_for_error,
                    auth_expired,
                    &error_text,
                    None,
                )
                .await
                {
                    Ok((settled, stopped)) => {
                        steer_stopped = stopped;
                        Some(settled)
                    }
                    Err(error) => {
                        tracing::error!("failed to persist chat objective recovery: {error}");
                        match recover_chat_settlement_failure(
                            &db_for_error,
                            &app_clone,
                            &event_name,
                            &objective_for_settlement,
                            objective_revision_for_settlement,
                            &root_turn_for_error,
                            &error.to_string(),
                        )
                        .await
                        {
                            Ok(settled) => Some(settled),
                            Err(recovery_error) => {
                                tracing::error!(
                                    "failed to recover chat settlement: {recovery_error}"
                                );
                                None
                            }
                        }
                    }
                };
                {
                    let settings = settings_for_notify.read().await;
                    crate::notify::send(
                        &settings,
                        crate::notify::NotifyEvent::TurnError,
                        error_text.chars().take(200).collect(),
                    );
                }
                if auth_expired {
                    app_clone
                        .emit(
                            &event_name,
                            StreamEvent::RuntimeError {
                                code: "AUTH_EXPIRED".into(),
                                message: "ChatGPT 授权已过期。重新验证成功后，系统会从安全检查点自动续接当前目标。".into(),
                                endpoint_id: Some(crate::codex_auth::CHATGPT_ENDPOINT_KEY.into()),
                                recoverable: true,
                            },
                        )
                        .ok();
                }
                settled
            }
        };
        match settle_chat_run_control(&db_for_error, &tracked_run_control.run_instance_id).await {
            Ok(cancelled @ Some(_)) => settled_objective = cancelled,
            Ok(None) => {}
            Err(error) => tracing::error!("failed to settle durable chat run control: {error}"),
        }
        clear_chat_running_if_current(&chat_cancels, &session_for_error, &tracked_run_control)
            .await;
        let timeout = released_timeout_event(&db_for_error, &tracked_run_control.run_instance_id)
            .await.unwrap_or_else(|error| {
                tracing::error!("failed to close released thin timeout: {error}");
                None
            });
        if let Some(event) = timeout {
            app_clone.emit(&event_name, event).ok();
        } else if let Some(settled) = settled_objective.as_ref() {
            emit_chat_turn_settled(
                &app_clone,
                &event_name,
                &tracked_run_control,
                Some(&root_turn_for_error),
                Some(&settled.id),
                chat_run_status(
                    settled,
                    steer_stopped,
                    committed_chat_settlement_status(
                        &db_for_error, &session_for_error, &root_turn_for_error, settled,
                    ).await,
                ),
            );
        }
        if let Some((title_route, title_user_message, assistant_summary)) = deferred_title_job {
            // The frontend drains an already-queued next message with a
            // zero-delay timer. Give that primary turn time to register; if it
            // does, leave the placeholder for that turn to repair when idle.
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            if chat_cancels.lock().await.contains_key(&session_for_error) {
                tracing::debug!("session title generation deferred: next_turn_running");
            } else {
                spawn_title_generation(
                    app_clone.clone(),
                    db_for_error.clone(),
                    session_for_error.clone(),
                    title_route,
                    title_user_message,
                    assistant_summary,
                );
            }
        }
        // A steer typed just as the turn ended was never drained. Drop it here
        // so a later, unrelated turn cannot pick it up at its first round
        // boundary; the frontend re-sends anything it never saw applied.
        crate::commands::interjections::drain_for_session(
            &interjections_cleanup,
            &session_for_error,
        )
        .await;
        let reclaimed = crate::tools::browser_session::close_for_session(&session_for_error).await;
        if reclaimed > 0 {
            tracing::info!(
                "send_message: reclaimed {reclaimed} browser session(s) for {session_for_error}"
            );
        }
    });
    running_setup_guard.disarm();

    Ok(())
}

/// Resume an already-authorized persisted chat objective without inserting a
/// synthetic user message or creating a second root turn. Called only by the
/// durable remediation supervisor after it owns the objective lease.
pub(crate) async fn resume_chat_objective(
    app: AppHandle,
    objective: crate::agent::objective::ObjectiveSnapshot,
    mutation_permit: codefactory_agent_loop::tool::MutationPermit,
) -> Result<(), AppError> {
    resume_chat_objective_inner(app, objective, mutation_permit, None).await
}

pub(crate) async fn resume_context_objective(
    app: AppHandle,
    objective: crate::agent::objective::ObjectiveSnapshot,
    mutation_permit: codefactory_agent_loop::tool::MutationPermit,
    authorization: crate::agent::context_recovery::ContextRecoveryAuthorization,
) -> Result<(), AppError> {
    resume_chat_objective_inner(app, objective, mutation_permit, Some(authorization)).await
}

// Older builds cleared the model wait without clearing its projection.
// Repair a captured active turn only inside the ownership transaction so a
// failed admission, a stop or a newer turn rolls back the projection too.
async fn repair_cleared_model_wait(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    session: &str,
    root: &str,
    now: i64,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE thin_session_state SET state='running', waiting_for=NULL, wake_source=NULL,
             reason=NULL, updated_at=?
         WHERE session_id=? AND state='waiting_wake' AND wake_source='model-availability'
           AND question IS NULL AND failure_signature IS NULL
           AND NOT EXISTS (SELECT 1 FROM model_availability_waits WHERE session_id=?)
           AND EXISTS (SELECT 1 FROM chat_turn_state t
               JOIN thin_restart_interruptions i USING(session_id,root_turn_id)
               WHERE t.session_id=? AND t.root_turn_id=? AND t.status='active'
                 AND t.completed_at IS NULL AND t.terminal_reason IS NULL)",
    )
    .bind(now)
    .bind(session)
    .bind(session)
    .bind(session)
    .bind(root)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

// Do not expose a one-shot claim without the run that owns it. A crash or
// failed INSERT before commit must leave the original interruption eligible.
async fn claim_and_register_restart(
    db: &sqlx::SqlitePool,
    session: &str,
    root: &str,
    (objective, revision): (&str, i64),
    control: &crate::ChatRunControl,
) -> sqlx::Result<Option<String>> {
    let Some((key, now, mut tx)) =
        crate::agent::thin_restart::begin_restart_claim(db, session, root).await?
    else {
        return Ok(None);
    };
    repair_cleared_model_wait(&mut tx, session, root, now).await?;
    if !register_restart_owner(&mut tx, session, root, (objective, revision), control, now).await? {
        tx.rollback().await?;
        return Ok(None);
    }
    sqlx::query(
        "INSERT INTO thin_restart_preparations(claim_key,run_instance_id,phase)
        VALUES (?,?,'preparing')",
    )
    .bind(&key)
    .bind(&control.run_instance_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(key))
}

async fn restore_legacy_document_limits(
    db: &sqlx::SqlitePool, session: &str, root: &str, history: &mut [crate::storage::Message],
    limit: crate::agent::TurnCapability,
) -> Result<crate::agent::TurnCapability, AppError> {
    if !turn_directory::load(db, session, root).await?.is_some_and(|b| b.source != b.execution) {
        return Ok(limit);
    }
    // A verified text correction may have made this workspace read-only
    // before its first upload. Never infer a grant from unmarked old prose.
    let has_documents = history.iter().skip_while(|m| m.id != root)
        .any(|m| m.role == "user" && attachment_staging::has_document_records(&m.content));
    if !has_documents && !sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM gate_events e
         JOIN chat_run_controls r ON r.session_id=e.session_id AND r.run_instance_id=e.content
         WHERE r.session_id=? AND r.root_turn_id=?
           AND e.kind IN ('applied_steer_review','applied_steer_local','applied_steer_delivery'))"
    ).bind(session).bind(root).fetch_one(db).await? {
        return Ok(limit);
    }
    restore_steer_limits(db, session, root, history, limit).await?
        .ok_or_else(|| AppError::Other(attachment_staging::UNVERIFIED.into()))
}

// Reconstruct only the restrictions of applied instructions. Do not infer
// authority by parsing stored prose again or by accepting a later user turn.
async fn restore_steer_limits(
    db: &sqlx::SqlitePool, session: &str, root: &str, history: &mut [crate::storage::Message],
    mut limit: crate::agent::TurnCapability,
) -> sqlx::Result<Option<crate::agent::TurnCapability>> {
    use crate::agent::TurnCapability::{Deliver, Implement, ReviewOnly};
    let Some(start) = history
        .iter()
        .position(|m| m.id == root && m.role == "user" && m.completion_state.is_none())
    else {
        return Ok(None);
    };
    // Internal notices also travel with the user role on some providers.
    // Like user_turn_root, authenticate only user-authored messages.
    for steer in history[start + 1..]
        .iter_mut()
        .filter(|m| m.role == "user" && matches!(m.completion_state.as_deref(), None | Some("applied_steer")))
    {
        let markers: Vec<String> = sqlx::query_scalar(
            "SELECT e.kind FROM gate_events e
             JOIN chat_run_controls r ON r.run_instance_id=e.content AND r.session_id=e.session_id
             JOIN chat_turn_state t ON t.session_id=r.session_id AND t.root_turn_id=r.root_turn_id
             JOIN objectives o ON o.id=t.objective_id AND o.session_id=t.session_id
             WHERE e.session_id=? AND e.message_id=? AND r.root_turn_id=? AND t.objective_id=r.objective_id
               AND r.objective_revision<=o.revision
               AND r.status='completed' AND r.settled_at IS NOT NULL AND r.cancel_requested_at IS NULL
               AND e.kind IN ('applied_steer_review','applied_steer_local','applied_steer_delivery')",
        )
        .bind(session)
        .bind(&steer.id)
        .bind(root)
        .fetch_all(db)
        .await?;
        let [kind] = &markers[..] else {
            return Ok(None);
        };
        match kind.as_str() {
            "applied_steer_review" => limit = limit.min_ceiling(ReviewOnly),
            "applied_steer_local" if limit == Deliver => limit = Implement,
            "applied_steer_local" | "applied_steer_delivery" => {}
            _ => return Ok(None),
        }
        // Only mark the reconstructed history. Keep the instruction in the
        // model context, without making it the root of a new conversation.
        steer.completion_state = Some("applied_steer".into());
    }
    Ok(Some(limit))
}

// A previous process exiting does not authorize an old turn to supersede a
// newer request. Sequence numbers, unlike wall time, survive clock rollback.
async fn restart_still_current(
    conn: &mut sqlx::SqliteConnection,
    session: &str,
    root: &str,
) -> sqlx::Result<bool> {
    // System continuations cannot cut in front of a newly queued human
    // request. Older databases may predate the optional wake marker.
    let marked: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='thin_system_wake_roots')",
    ).fetch_one(&mut *conn).await?;
    if marked
        && sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM thin_system_wake_roots WHERE root_turn_id=?)
            AND EXISTS(SELECT 1 FROM queued_dispatch_messages
                       WHERE session_id=? AND status IN ('queued','delivering'))",
        )
        .bind(root)
        .bind(session)
        .fetch_one(&mut *conn)
        .await?
    {
        return Ok(false);
    }
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM chat_turn_state t
         JOIN sessions s ON s.id=t.session_id AND s.delivery_mode='thin'
         JOIN messages u ON u.id=t.root_turn_id AND u.session_id=t.session_id AND u.role='user'
         JOIN objectives o ON o.id=t.objective_id AND o.session_id=t.session_id
         WHERE t.session_id=? AND t.root_turn_id=? AND t.terminal_revision IS NULL
           AND t.visible_final_message_id IS NULL AND (o.root_turn_id=t.root_turn_id OR o.resume_cursor=t.root_turn_id)
           AND NOT EXISTS (SELECT 1 FROM thin_session_state state
               WHERE state.session_id=t.session_id AND state.state<>'running')
           AND NOT EXISTS (SELECT 1 FROM chat_turn_state n WHERE n.session_id=t.session_id AND n.rowid>t.rowid)
           AND NOT EXISTS (SELECT 1 FROM model_availability_waits w WHERE w.session_id=t.session_id)
           AND NOT EXISTS (SELECT 1 FROM permission_intents i WHERE i.session_id=t.session_id
               AND (i.status='pending' OR (i.status='denied' AND i.objective_id=t.objective_id)))
           AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.session_id=t.session_id AND m.seq>u.seq
               AND ((m.role='user' AND m.completion_state IS NULL AND NOT EXISTS (
                     SELECT 1 FROM gate_events e
                     JOIN chat_run_controls prior ON prior.run_instance_id=e.content AND prior.session_id=e.session_id
                     WHERE e.kind IN ('applied_steer_review','applied_steer_local','applied_steer_delivery') AND e.session_id=m.session_id AND e.message_id=m.id
                       AND prior.root_turn_id=t.root_turn_id AND prior.objective_id=t.objective_id
                       AND prior.objective_revision<=o.revision
                       AND prior.status='completed' AND prior.settled_at IS NOT NULL
                       AND prior.cancel_requested_at IS NULL))
                 OR (m.role='assistant' AND trim(m.content)<>''
                 AND coalesce(m.tool_calls,'') IN ('','[]') AND coalesce(m.completion_state,'') IN ('','final')
                 AND NOT EXISTS (SELECT 1 FROM tool_calls call WHERE call.message_id=m.id)))))",
    )
    .bind(session)
    .bind(root)
    .fetch_one(conn)
    .await
}

async fn register_restart_owner(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    session: &str,
    root: &str,
    (objective, revision): (&str, i64),
    control: &crate::ChatRunControl,
    now: i64,
) -> sqlx::Result<bool> {
    if !restart_still_current(tx, session, root).await? {
        return Ok(false);
    }
    let cancelled = control.cancel.load(Ordering::SeqCst);
    let bound = sqlx::query(
        "INSERT INTO chat_run_controls
         (run_instance_id, session_id, root_turn_id, objective_id, objective_revision, status,
          created_process_instance, cancel_requested_at, created_at, updated_at)
         SELECT ?, t.session_id, t.root_turn_id, o.id, o.revision, ?, ?, ?, ?, ?
         FROM chat_turn_state t JOIN objectives o ON o.id=t.objective_id
         JOIN thin_restart_interruptions i ON i.root_turn_id=t.root_turn_id AND i.session_id=t.session_id
         WHERE t.session_id=? AND t.root_turn_id=? AND t.completed_at IS NULL AND t.terminal_reason IS NULL
           AND o.id=? AND o.revision=? AND o.status IN ('active','waiting_system')
           AND NOT EXISTS (SELECT 1 FROM chat_session_cancel_intents stop WHERE stop.session_id=t.session_id
                           AND (stop.status='requested' OR stop.requested_at>=t.started_at))
           AND NOT EXISTS (SELECT 1 FROM chat_run_controls live WHERE live.session_id=t.session_id
                           AND live.status IN ('active','cancel_requested') AND live.settled_at IS NULL)",
    )
    .bind(&control.run_instance_id)
    .bind(if cancelled { "cancel_requested" } else { "active" })
    .bind(crate::agent::objective::current_process_instance())
    .bind(cancelled.then_some(now))
    .bind(now)
    .bind(now)
    .bind(session)
    .bind(root)
    .bind(objective)
    .bind(revision)
    .execute(&mut **tx)
    .await?;
    Ok(bound.rows_affected() == 1)
}

// Transfer the unstarted work, never the right to issue a second claim.
// After dispatch or a second interruption only close an unowned root.
async fn adopt_restart_preparation(
    db: &sqlx::SqlitePool,
    session: &str,
    root: &str,
    target: (&str, i64),
    control: &crate::ChatRunControl,
) -> sqlx::Result<Option<String>> {
    let now = Utc::now().timestamp_millis();
    if crate::agent::thin_restart::filter_restart_candidates(
        db,
        now,
        vec![session.to_owned()],
        Some(root),
    )
    .await?
    .is_empty()
    {
        return Ok(None);
    }
    let mut tx = crate::storage::db::begin_write(db).await?;
    repair_cleared_model_wait(&mut tx, session, root, now).await?;
    // A supervisor may preserve uncommitted work while an interrupted run
    // is still bound to the preceding revision. Only an already exhausted
    // run can cross such revisions, and only to report the stop below.
    // One unambiguous preservation event per revision is required.
    let pending: Option<(String, i64, bool, i64, bool)> = sqlx::query_as(
        "SELECT p.claim_key,p.transfers,p.phase='uncertain',c.claimed_at,
                r.objective_revision<o.revision FROM thin_restart_preparations p
         JOIN thin_restart_claims c ON c.claim_key=p.claim_key
         JOIN chat_run_controls r ON r.run_instance_id=p.run_instance_id
              AND r.session_id=c.session_id AND r.root_turn_id=c.root_turn_id
         JOIN chat_turn_state t ON t.root_turn_id=r.root_turn_id AND t.session_id=r.session_id
         JOIN objectives o ON t.objective_id=o.id AND o.id=r.objective_id
         JOIN messages u ON u.id=c.root_turn_id AND u.session_id=c.session_id AND u.role='user'
         WHERE c.session_id=? AND c.root_turn_id=? AND p.phase IN ('interrupted','uncertain')
           AND o.status IN ('active','waiting_system') AND o.session_id=c.session_id
           AND (o.root_turn_id=t.root_turn_id OR o.resume_cursor=t.root_turn_id)
           AND t.completed_at IS NULL AND t.terminal_reason IS NULL
           AND r.objective_id=? AND o.revision=? AND r.status='completed'
           AND (r.objective_revision=o.revision OR (
               (p.phase='uncertain' OR p.transfers=1)
               AND o.status='active' AND r.objective_revision>0 AND r.objective_revision<o.revision
               AND COALESCE(NULLIF(o.resume_cursor,''),o.root_turn_id)=t.root_turn_id
               AND (SELECT COUNT(*)=o.revision-r.objective_revision
                       AND COUNT(DISTINCT e.revision)=COUNT(*)
                       AND COUNT(CASE WHEN e.event_type='continuation_preserved' AND e.status='active'
                           AND CASE WHEN json_valid(e.detail_json) THEN
                               json_extract(e.detail_json,'$.actor') IN ('liveness_supervisor','workspace_supervisor')
                               AND json_extract(e.detail_json,'$.previous_status') IN ('active','waiting_system')
                               AND json_extract(e.detail_json,'$.reason')='dirty_workspace'
                           ELSE 0 END THEN 1 END)=COUNT(*)
                    FROM objective_events e WHERE e.objective_id=o.id
                      AND e.revision>r.objective_revision AND e.revision<=o.revision)))
           AND r.settled_at IS NOT NULL AND r.cancel_requested_at IS NULL
           AND t.terminal_revision IS NULL AND t.visible_final_message_id IS NULL
           AND NOT EXISTS (SELECT 1 FROM chat_run_controls newer
              WHERE newer.session_id=c.session_id AND newer.rowid>r.rowid)
           AND NOT EXISTS (SELECT 1 FROM model_availability_waits w WHERE w.session_id=c.session_id)
           AND NOT EXISTS (SELECT 1 FROM chat_turn_state n WHERE n.session_id=c.session_id AND n.rowid>t.rowid)
           AND NOT EXISTS (SELECT 1 FROM chat_session_cancel_intents stop WHERE stop.session_id=t.session_id
              AND (stop.status='requested' OR stop.requested_at>=t.started_at))
           AND NOT EXISTS (SELECT 1 FROM chat_run_controls live WHERE live.session_id=c.session_id
              AND live.status IN ('active','cancel_requested'))
           AND NOT EXISTS (SELECT 1 FROM permission_intents i WHERE i.session_id=c.session_id
              AND (i.status='pending' OR (i.status='denied' AND i.objective_id=t.objective_id)))
           AND NOT EXISTS (SELECT 1 FROM messages a WHERE a.session_id=c.session_id AND a.role='assistant'
              AND a.seq>u.seq AND trim(a.content)<>'' AND coalesce(a.tool_calls,'') IN ('','[]')
              AND coalesce(a.completion_state,'') IN ('','final')
              AND NOT EXISTS (SELECT 1 FROM tool_calls call WHERE call.message_id=a.id))
           AND NOT EXISTS (SELECT 1 FROM thin_session_state s
              WHERE s.session_id=c.session_id AND s.state<>'running')",
    )
    .bind(session)
    .bind(root)
    .bind(target.0)
    .bind(target.1)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((key, transfers, uncertain, claimed_at, preserved_revision)) = pending else {
        return Ok(None);
    };
    if !restart_still_current(&mut tx, session, root).await? {
        return Ok(None);
    }
    if uncertain || transfers != 0 {
        // Do not overwrite a live wake source. These two tables are optional
        // on a fresh installation, so query them only if already present.
        for (name, query) in [
            ("background_tasks", "SELECT EXISTS(SELECT 1 FROM background_tasks WHERE session_id=? AND status='running')"),
            ("queued_dispatch_messages", "SELECT EXISTS(SELECT 1 FROM queued_dispatch_messages WHERE session_id=? AND status IN ('queued','delivering'))"),
        ] {
            let present: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?)")
                .bind(name).fetch_one(&mut *tx).await?;
            if present && sqlx::query_scalar::<_,bool>(query).bind(session).fetch_one(&mut *tx).await? {
                return Ok(None);
            }
        }
        let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM objectives o
            WHERE o.id=?1 AND (o.requires_user_action=1 OR o.next_observation_at IS NOT NULL
              OR o.lease_expires_at>?2
              OR EXISTS(SELECT 1 FROM session_liveness_leases WHERE session_id=o.session_id AND status='active' AND deadline_at>?2)
              OR EXISTS(SELECT 1 FROM objective_remediations WHERE objective_id=o.id AND status IN ('pending','claimed'))
              OR EXISTS(SELECT 1 FROM provider_route_episodes WHERE objective_id=o.id AND status='waiting')
              OR EXISTS(SELECT 1 FROM delivery_runs WHERE objective_id=o.id AND status NOT IN ('completed','failed','cancelled','rejected','merged'))))")
            .bind(target.0).bind(now).fetch_one(&mut *tx).await?;
        if waiting {
            return Ok(None);
        }
        let reason = if uncertain {
            "自动恢复期间再次中断，无法确认执行进度，已停止以免重复操作。已有记录保留在本会话。"
        } else {
            "自动恢复在启动前再次中断，已停止重试。已有记录保留在本会话。"
        };
        if preserved_revision {
            // Only the exhausted claim with a complete preservation chain
            // above can reach this branch. No worker owns the older revision.
            crate::agent::thin_state::retire_exhausted_restart(&mut tx, target.0, reason).await?;
        }
        crate::agent::thin_state::stop_interrupted_restart(db, tx, session, root, reason).await?;
        return Ok(None);
    }
    // Tool receipt ownership is checked against the original claim's clock.
    // A wall-clock correction must not make this handoff predate the claim.
    if !register_restart_owner(&mut tx, session, root, target, control, now.max(claimed_at)).await?
    {
        tx.rollback().await?;
        return Ok(None);
    }
    sqlx::query("UPDATE thin_restart_preparations SET run_instance_id=?, phase='preparing', transfers=1 WHERE claim_key=?")
        .bind(&control.run_instance_id).bind(&key)
        .execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(Some(key))
}

fn owns_restart(session: &str, control: &crate::ChatRunControl) -> bool {
    !control.cancel.load(Ordering::SeqCst)
        && crate::session_executor_run(session).as_deref() == Some(control.run_instance_id.as_str())
}

async fn restart_matches(
    conn: &mut sqlx::SqliteConnection,
    session: &str,
    key: &str,
    control: &crate::ChatRunControl,
    phase: &str,
) -> sqlx::Result<bool> {
    let root: Option<String> = sqlx::query_scalar("SELECT c.root_turn_id FROM thin_restart_preparations JOIN thin_restart_claims c USING (claim_key)
        WHERE claim_key=? AND run_instance_id=? AND phase=? AND transfers<=1
          AND EXISTS (SELECT 1 FROM chat_run_controls r JOIN objectives o ON o.id=r.objective_id
                      JOIN chat_turn_state t ON t.root_turn_id=r.root_turn_id AND t.session_id=r.session_id
                      WHERE r.run_instance_id=thin_restart_preparations.run_instance_id
                       AND r.root_turn_id=c.root_turn_id AND r.session_id=c.session_id
                       AND r.created_process_instance=? AND r.session_id=? AND r.status='active'
                       AND r.settled_at IS NULL AND r.cancel_requested_at IS NULL
                       AND o.revision=r.objective_revision AND o.status IN ('active','waiting_system')
                       AND t.objective_id=o.id AND t.completed_at IS NULL AND t.terminal_reason IS NULL
                       AND NOT EXISTS (SELECT 1 FROM chat_session_cancel_intents stop
                            WHERE stop.session_id=r.session_id AND (stop.status='requested' OR stop.requested_at>=t.started_at)))")
        .bind(key).bind(&control.run_instance_id).bind(phase)
        .bind(crate::agent::objective::current_process_instance())
        .bind(session).fetch_optional(&mut *conn).await?;
    let Some(root) = root else {
        return Ok(false);
    };
    Ok(restart_still_current(conn, session, &root).await? && owns_restart(session, control))
}

async fn start_restart_dispatch(
    db: &sqlx::SqlitePool,
    session: &str,
    key: &str,
    control: &crate::ChatRunControl,
) -> sqlx::Result<bool> {
    if !owns_restart(session, control) {
        return Ok(false);
    }
    let mut tx = crate::storage::db::begin_write(db).await?;
    if !restart_matches(&mut tx, session, key, control, "preparing").await? {
        tx.rollback().await?;
        return Ok(false);
    }
    let changed = sqlx::query(
        "UPDATE thin_restart_preparations SET phase='started'
        WHERE claim_key=? AND run_instance_id=? AND phase='preparing' AND transfers<=1",
    )
    .bind(key)
    .bind(&control.run_instance_id)
    .execute(&mut *tx)
    .await?;
    if changed.rows_affected() != 1 || !owns_restart(session, control) {
        tx.rollback().await?;
        return Ok(false);
    }
    // A script may have written before its result reached SQLite. Do not
    // let a model guess success or vary the command to repeat that write.
    // Restrict this decision to the captured owner of this interrupted root.
    let unknown: Option<String> = sqlx::query_scalar(
        "UPDATE chat_turn_state AS turn SET status='waiting', terminal_reason='tool_result_unknown'
         WHERE session_id=? AND completed_at IS NULL AND terminal_reason IS NULL
           AND EXISTS (
               SELECT 1 FROM thin_restart_claims c
               JOIN thin_restart_interruptions i USING(session_id,root_turn_id)
               JOIN chat_run_controls old USING(session_id,root_turn_id)
               JOIN messages m ON m.session_id=c.session_id AND m.role='assistant'
               JOIN tool_calls t ON t.message_id=m.id
               WHERE c.claim_key=? AND c.session_id=turn.session_id AND c.root_turn_id=turn.root_turn_id
                 AND old.created_process_instance=i.process_instance AND old.objective_id=turn.objective_id
                 AND old.status='completed' AND old.settled_at IS NOT NULL
                 AND t.tool_name='bash' AND t.status='error' AND t.error=?
                 AND (t.result IS NULL OR trim(t.result)='')
                 AND json_valid(t.metadata) AND json_extract(t.metadata,'$.write_owner.run')=old.run_instance_id
                 AND json_type(t.metadata,'$.write_owner.action')='text'
                 AND json_type(t.metadata,'$.execution_started_at_ms')='integer')
         RETURNING root_turn_id",
    )
    .bind(session)
    .bind(key)
    .bind(crate::agent::thin_restart::INTERRUPTED_TOOL_NOTE)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(root) = unknown {
        if !owns_restart(session, control) {
            tx.rollback().await?;
            return Ok(false);
        }
        crate::agent::thin_state::stop_unknown_tool(db, tx, session, &root).await?;
        return Ok(false);
    }
    tx.commit().await?;
    Ok(owns_restart(session, control))
}

// A rejected restart no longer owns the turn. The ordinary setup error
// handler writes a projection, which could overwrite the replacement's work.
// Retire only this transport and consume an explicit, still pending user stop.
async fn release_rejected_restart(
    db: &sqlx::SqlitePool,
    guard: &mut ChatRunningSetupGuard,
) -> Result<(), AppError> {
    guard.disarm();
    let control = &guard.control;
    let session = &guard.session_id;
    let result = async {
        let stopping: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM chat_session_cancel_intents
               WHERE session_id=? AND status='requested')",
        )
        .bind(session)
        .fetch_one(db)
        .await?;
        if stopping
            && crate::session_executor_run(session).as_deref()
                == Some(control.run_instance_id.as_str())
        {
            crate::agent::objective::ObjectiveStore::new(db.clone())
                .consume_chat_session_cancel(session)
                .await
                .map_err(|e| AppError::Other(e.to_string()))?;
        } else if crate::chat_run_stop_is_internal(&control.run_instance_id) {
            persist_internal_chat_run_stop(db, &control.run_instance_id, session).await?;
        }
        settle_chat_run_control(db, &control.run_instance_id).await?;
        Ok::<(), AppError>(())
    }
    .await;
    clear_chat_running_if_current(&guard.chat_cancels, session, control).await;
    result
}

async fn prepare_restart_dispatch(
    db: &sqlx::SqlitePool,
    guard: &mut ChatRunningSetupGuard,
    key: &str,
) -> Result<bool, AppError> {
    if !start_restart_dispatch(db, &guard.session_id, key, &guard.control).await? {
        release_rejected_restart(db, guard).await?;
        return Ok(false);
    }
    Ok(true)
}

// Route lookup and workspace setup can both outlive the executor. In
// particular, even a setup error must not settle the replacement's turn.
async fn retain_restart(
    db: &sqlx::SqlitePool,
    guard: &mut ChatRunningSetupGuard,
    key: &str,
    phase: &str,
) -> Result<bool, AppError> {
    let current = {
        let mut conn = db.acquire().await?;
        restart_matches(&mut conn, &guard.session_id, key, &guard.control, phase).await?
    };
    if !current {
        release_rejected_restart(db, guard).await?;
    }
    Ok(current)
}

async fn finish_restart_setup(
    db: &sqlx::SqlitePool,
    guard: &mut ChatRunningSetupGuard,
    key: &str,
    interrupted_at: i64,
    history: &mut Vec<crate::storage::Message>,
) -> Result<bool, AppError> {
    // The ownership check, tool settlement and acknowledgement must commit
    // together. A user stop or a newer invocation must not slip between them.
    let session = &guard.session_id;
    let mut tx = crate::storage::db::begin_write(db).await?;
    if !restart_matches(&mut tx, session, key, &guard.control, "started").await? {
        tx.rollback().await?;
        release_rejected_restart(db, guard).await?;
        return Ok(false);
    }
    // Under this write lock restart_matches has authenticated every later
    // user row as an applied steer. Keep those instructions in model history
    // without switching the loop's root, grants or tool owner to a steer.
    let users: Vec<String> = sqlx::query_scalar(
        "SELECT m.id FROM thin_restart_claims c
         JOIN messages u ON u.id=c.root_turn_id AND u.session_id=c.session_id
         JOIN messages m ON m.session_id=c.session_id AND m.seq>=u.seq AND m.role='user' AND m.completion_state IS NULL
         WHERE c.session_id=? AND c.claim_key=? ORDER BY m.seq",
    )
    .bind(session)
    .bind(key)
    .fetch_all(&mut *tx)
    .await?;
    let start = history.iter().position(|m| Some(&m.id) == users.first());
    if !start.is_some_and(|i| {
        history[i..]
            .iter()
            .filter(|m| m.role == "user" && matches!(m.completion_state.as_deref(), None | Some("applied_steer")))
            .map(|m| &m.id)
            .eq(users.iter())
    }) {
        tx.rollback().await?;
        release_rejected_restart(db, guard).await?;
        return Ok(false);
    };
    let (message, tool) = thin_resume_prompt(&mut tx, session, key, interrupted_at).await?;
    if let Some(id) = key.strip_prefix("tool:") {
        sqlx::query(
            "UPDATE tool_calls SET status='error', error=?
            WHERE id=? AND message_id IN (SELECT id FROM messages WHERE session_id=?)
              AND status IN ('pending','approved','running','waiting')
              AND (result IS NULL OR TRIM(result)='')",
        )
        .bind(crate::agent::thin_restart::INTERRUPTED_TOOL_NOTE)
        .bind(id)
        .bind(session)
        .execute(&mut *tx)
        .await?;
        crate::storage::persist_turn_notice_once_in_tx(
            &mut tx,
            session,
            &format!("resume-interrupt:{key}"),
            &interrupt_notice_text(tool.as_deref()),
        )
        .await?;
    } else if let Some(root) = key.strip_prefix("turn:") {
        // Startup already settled the interrupted tool. Keep its single
        // factual notice and acknowledge continuation only at real dispatch.
        sqlx::query(
            "UPDATE messages SET content=rtrim(content,'。') || ?
             WHERE session_id=? AND role='system' AND completion_state='turn_notice'
               AND content NOT LIKE '%已自动继续%' AND id=(
                 SELECT message_id FROM gate_events WHERE session_id=?
                 AND kind='notice_marker' AND content=?)",
        )
        .bind(RESUMED_SUFFIX)
        .bind(session)
        .bind(session)
        .bind(format!("startup-interrupted-tools:{root}"))
        .execute(&mut *tx)
        .await?;
    }
    if !owns_restart(session, &guard.control) {
        tx.rollback().await?;
        release_rejected_restart(db, guard).await?;
        return Ok(false);
    }
    tx.commit().await?;
    history.push(message);
    Ok(true)
}

// A model timer is one-shot, just like the startup scan. If an installer
// temporarily owns admission, retain only this wait and this turn. The retry
// count distinguishes renewals that have the same deadline and timestamp.
#[derive(PartialEq, sqlx::FromRow)]
struct DeferredModelWake {
    wait_row: i64,
    resume_at_ms: Option<i64>,
    root_turn_id: String,
    attempts: i64,
    updated_at: i64,
    objective_id: String,
    revision: i64,
    turn_updated: i64,
    last_message: Option<i64>,
    last_run: Option<i64>,
}

async fn deferred_model_wake(
    conn: &mut sqlx::SqliteConnection,
    session: &str,
) -> sqlx::Result<Option<DeferredModelWake>> {
    sqlx::query_as(
        "SELECT w.rowid AS wait_row, w.resume_at_ms, w.attempts, w.updated_at,
                t.root_turn_id, t.objective_id, o.revision,
                CASE WHEN t.updated_at > 0 THEN t.updated_at ELSE h.updated_at END AS turn_updated,
                (SELECT max(seq) FROM messages WHERE session_id=?1
                  AND NOT (role='system' AND completion_state IS 'turn_notice'
                           AND id GLOB 'manual-model-switch:*')) AS last_message,
                (SELECT max(rowid) FROM chat_run_controls WHERE session_id=?1) AS last_run
         FROM model_availability_waits w
         JOIN thin_session_state h USING(session_id)
         JOIN chat_turn_state t USING(session_id)
         JOIN objectives o ON o.id=t.objective_id AND o.session_id=t.session_id
         JOIN sessions s ON s.id=t.session_id AND s.delivery_mode='thin'
         WHERE w.session_id=?1
           AND o.status IN ('active','waiting_system')
           AND t.completed_at IS NULL AND t.terminal_reason IS NULL
           AND t.terminal_revision IS NULL AND t.visible_final_message_id IS NULL
           AND (h.state='running' OR (h.state='waiting_wake' AND h.wake_source='model-availability'
                AND h.question IS NULL AND h.failure_signature IS NULL))
           AND NOT EXISTS (SELECT 1 FROM chat_session_cancel_intents c
                           WHERE c.session_id=?1 AND c.status='requested')
           AND NOT EXISTS (SELECT 1 FROM chat_turn_state n WHERE n.session_id=?1 AND n.rowid>t.rowid)",
    )
    .bind(session)
    .fetch_optional(conn)
    .await
}

// A saturated pool is not a decision about a one-shot timer. Wait outside
// the global admission lock. Closed pools and other errors still propagate.
async fn model_wake_connection(
    db: &sqlx::SqlitePool,
) -> sqlx::Result<sqlx::pool::PoolConnection<sqlx::Sqlite>> {
    loop {
        match db.acquire().await {
            Err(sqlx::Error::PoolTimedOut) => {
                #[cfg(test)]
                restart_admission_tests::observe(restart_admission_tests::WakeStep::PoolTimeout);
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            result => return result,
        }
    }
}

async fn admit_due_wake(
    db: &sqlx::SqlitePool,
    runs: &crate::ChatCancelMap,
    reserved: &std::sync::atomic::AtomicBool,
    session_id: &str,
    run_control: Arc<crate::ChatRunControl>,
) -> Result<Option<(ChatRunningSetupGuard, DeferredModelWake, String)>, AppError> {
    // Select the root and wait version in one read, before waiting for the
    // updater or admission lock. Never recapture a replacement as the original.
    let (wake, content) = {
        let mut conn = model_wake_connection(db).await?;
        let Some(wake) = deferred_model_wake(&mut conn, session_id).await? else {
            return Ok(None);
        };
        if wake.resume_at_ms.is_some_and(|at| at > Utc::now().timestamp_millis()) {
            return Ok(None);
        }
        let content: Option<String> = sqlx::query_scalar(
            "SELECT content FROM messages WHERE id=? AND session_id=? AND role='user'",
        )
        .bind(&wake.root_turn_id)
        .bind(session_id)
        .fetch_optional(&mut *conn)
        .await?;
        (wake, content.unwrap_or_default())
    };
    #[cfg(test)]
    restart_admission_tests::observe(restart_admission_tests::WakeStep::Selected);
    let guard = admit_selected_wake(db, runs, reserved, session_id, &wake, run_control).await?;
    Ok(guard.map(|guard| (guard, wake, content)))
}

// Both the wall-clock timer and a caller with an already selected root use
// this same ownership fence. The selected deadline must not change either.
async fn admit_selected_wake(
    db: &sqlx::SqlitePool,
    runs: &crate::ChatCancelMap,
    reserved: &std::sync::atomic::AtomicBool,
    session_id: &str,
    wake: &DeferredModelWake,
    run_control: Arc<crate::ChatRunControl>,
) -> Result<Option<ChatRunningSetupGuard>, AppError> {
    loop {
        if run_control.cancel.load(Ordering::SeqCst) || crate::session_executor_alive(session_id) != Some(false) {
            return Ok(None);
        }
        if reserved.load(Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            continue;
        }
        // Never wait for a pool slot with admissions locked or wait for the
        // lock while holding a connection needed by another admission.
        let mut conn = model_wake_connection(db).await?;
        let Ok(mut active) = runs.try_lock() else {
            drop(conn);
            drop(runs.lock().await);
            continue;
        };
        if reserved.load(Ordering::SeqCst) {
            continue;
        }
        if active.contains_key(session_id)
            || deferred_model_wake(&mut conn, session_id).await?.as_ref() != Some(wake)
            || crate::session_executor_alive(session_id) != Some(false)
            || run_control.cancel.load(Ordering::SeqCst)
        {
            return Ok(None);
        }
        crate::register_session_executor(session_id, &run_control);
        active.insert(session_id.to_owned(), run_control.clone());
        let guard = ChatRunningSetupGuard::new(runs.clone(), session_id.to_owned(), run_control);
        return Ok(Some(guard));
    }
}

async fn admit_scheduled_resume(
    db: &sqlx::SqlitePool,
    runs: &crate::ChatCancelMap,
    reserved: &std::sync::atomic::AtomicBool,
    session_id: &str,
    root_turn_id: &str,
    restart: Option<(&str, i64)>,
    run_control: Arc<crate::ChatRunControl>,
) -> Result<Option<(ChatRunningSetupGuard, String)>, AppError> {
    if restart.is_none() {
        // This caller selected an exact root with its own policy clock.
        let mut conn = model_wake_connection(db).await?;
        let Some(wake) = deferred_model_wake(&mut conn, session_id).await? else {
            return Ok(None);
        };
        drop(conn);
        if wake.root_turn_id != root_turn_id {
            return Ok(None);
        }
        let owner = admit_selected_wake(db, runs, reserved, session_id, &wake, run_control).await?;
        return Ok(owner.map(|guard| (guard, format!("model:{root_turn_id}"))));
    }
    // Only the captured turn may wait. Subscribe under the admission lock,
    // never hold it across a wait, and do not follow a replacement owner.
    let mut released_owner = false;
    loop {
        let mut active = runs.lock().await;
        if let Some(owner) = active.get(session_id) {
            if released_owner
                || crate::session_executor_run(session_id).as_deref()
                    != Some(owner.run_instance_id.as_str())
            {
                return Ok(None);
            }
            let mut released = owner.released.subscribe();
            let cancelled = owner.cancel.clone();
            drop(active);
            if released.wait_for(|done| *done).await.is_err() || cancelled.load(Ordering::SeqCst) {
                return Ok(None);
            }
            released_owner = true;
            continue;
        }
        if crate::session_executor_alive(session_id) != Some(false) {
            return Ok(None);
        }
        if !reserved.load(Ordering::SeqCst) {
            crate::register_session_executor(session_id, &run_control);
            active.insert(session_id.to_owned(), run_control.clone());
            break;
        }
        // The updater exposes only a flag. Recheck it without scanning the
        // database or retrying any tool while a restart is reserved.
        drop(active);
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    finish_thin_resume(db, runs, session_id, root_turn_id, restart, run_control).await
}

#[cfg(test)]
async fn admit_thin_resume(
    db: &sqlx::SqlitePool,
    runs: &crate::ChatCancelMap,
    reserved: &std::sync::atomic::AtomicBool,
    session_id: &str,
    root_turn_id: &str,
    restart: Option<(&str, i64)>,
    run_control: Arc<crate::ChatRunControl>,
) -> Result<Option<(ChatRunningSetupGuard, String)>, AppError> {
    // A busy session or a pending app restart can reject a healthy retry.
    // Reserve the local slot first. A durable claim is never safe to undo.
    if let Err(error) = admit_chat_run(runs, reserved, session_id, run_control.clone()).await {
        tracing::info!(session = %session_id, %error, "thin restart: admission deferred");
        return Ok(None);
    }
    finish_thin_resume(db, runs, session_id, root_turn_id, restart, run_control).await
}

async fn finish_thin_resume(
    db: &sqlx::SqlitePool,
    runs: &crate::ChatCancelMap,
    session_id: &str,
    root_turn_id: &str,
    restart: Option<(&str, i64)>,
    run_control: Arc<crate::ChatRunControl>,
) -> Result<Option<(ChatRunningSetupGuard, String)>, AppError> {
    let mut guard =
        ChatRunningSetupGuard::new(runs.clone(), session_id.to_owned(), run_control.clone());
    let Some(target) = restart else {
        return Ok(Some((guard, format!("model:{root_turn_id}"))));
    };
    let claim = match claim_and_register_restart(db, session_id, root_turn_id, target, &run_control)
        .await
    {
        Ok(None) => {
            adopt_restart_preparation(db, session_id, root_turn_id, target, &run_control).await
        }
        other => other,
    };
    match claim {
        Ok(Some(key)) => Ok(Some((guard, key))),
        skipped => {
            // No durable owner was registered. Release only our own slot,
            // including on a database error, before returning to the caller.
            clear_chat_running_if_current(runs, session_id, &run_control).await;
            guard.disarm();
            skipped?;
            Ok(None)
        }
    }
}

#[cfg(test)]
mod restart_admission_tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    async fn interrupted_session(url: &str, session: &str) -> (sqlx::SqlitePool, String, i64) {
        let db = crate::storage::db::connect(url).await.unwrap();
        sqlx::query(
            "INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode)
                     VALUES (?,'fixture','/synthetic','model',1,1,'thin')",
        )
        .bind(session)
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO messages(id,session_id,role,content,created_at)
            VALUES ('root',?,'user','Write the requested artifact once.',1)",
        )
        .bind(session)
        .execute(&db)
        .await
        .unwrap();
        sqlx::query("INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at)
                     VALUES ('root',?,'running','running',1,1)")
            .bind(session).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO chat_run_controls(run_instance_id,session_id,root_turn_id,status,created_process_instance,created_at,updated_at)
                     VALUES ('old',?,'root','active','2147483647:unknown-process-start',1,1)")
            .bind(session).execute(&db).await.unwrap();
        let job = crate::agent::objective::ObjectiveStore::new(db.clone())
            .ensure_chat_objective(
                session,
                "root",
                crate::agent::objective::ObjectiveKind::LocalMutation,
                "validated_change",
            )
            .await
            .unwrap();
        sqlx::query("UPDATE chat_turn_state SET objective_id=? WHERE root_turn_id='root'")
            .bind(&job.id)
            .execute(&db)
            .await
            .unwrap();
        crate::agent::thin_restart::capture_restart_interruptions(&db)
            .await
            .unwrap();
        crate::agent::objective::ObjectiveStore::new(db.clone())
            .reconcile_stale_chat_run_controls(&crate::agent::objective::current_process_instance())
            .await
            .unwrap();
        (db, job.id, job.revision)
    }

    async fn interrupted_model_wake(session: &str) -> (sqlx::SqlitePool, String, i64) {
        model_wake_at("sqlite::memory:", session).await
    }

    async fn model_wake_at(url: &str, session: &str) -> (sqlx::SqlitePool, String, i64) {
        use crate::agent::thin_state::{save, SessionState, ThinState};
        let result = interrupted_session(url, session).await;
        let db = &result.0;
        sqlx::query("UPDATE chat_turn_state SET status='active',recent_activity_kind='tool' WHERE root_turn_id='root'")
            .execute(db).await.unwrap();
        save(db, session, &ThinState {
            state: SessionState::WaitingWake,
            wake_source: Some("model-availability".into()),
            waiting_for: Some("model".into()),
            reason: Some("model".into()),
            ..ThinState::running()
        }).await.unwrap();
        result
    }

    #[tokio::test]
    async fn dot044_reserved_due_wake_survives_failed_update_once() {
        use std::time::Duration;
        let session = "due-model-wake-while-updating";
        let (db, _, _) = interrupted_model_wake(session).await;
        crate::agent::usage_windows::model_wait::record(&db, session, "temporary", Some(1))
            .await.unwrap();
        let runs = crate::ChatCancelMap::default();
        let reserved = AtomicBool::new(true);
        let next = Arc::new(crate::ChatRunControl::pending());
        let attempt = admit_due_wake(
            &db, &runs, &reserved, session, next.clone(),
        );
        tokio::pin!(attempt);
        assert!(
            tokio::time::timeout(Duration::from_millis(35), &mut attempt).await.is_err(),
            "the due model wake returned while the updater held the slot"
        );
        assert!(runs.lock().await.is_empty());
        reserved.store(false, Ordering::SeqCst);
        let (mut guard, wake, _) = tokio::time::timeout(Duration::from_secs(3), attempt)
            .await.unwrap().unwrap().expect("the original due wake must survive");
        assert_eq!(wake.root_turn_id, "root");
        assert!(Arc::ptr_eq(&runs.lock().await[session], &next));
        assert!(admit_due_wake(
            &db, &runs, &reserved, session,
            Arc::new(crate::ChatRunControl::pending()),
        ).await.unwrap().is_none());
        // This fixture only creates the claim table when startup tries to claim.
        let claims: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='thin_restart_claims'",
        )
            .fetch_one(&db).await.unwrap();
        assert_eq!(claims, 0);
        clear_chat_running_if_current(&runs, session, &next).await;
        guard.disarm();
    }

    #[tokio::test]
    async fn dot044_reserved_old_wake_cannot_take_over_a_changed_session() {
        use std::time::Duration;
        for case in ["stop", "renew", "clear", "revision", "message", "terminal", "owner"] {
            let session = format!("reserved-model-{case}");
            let (db, _, _) = interrupted_model_wake(&session).await;
            let record = || crate::agent::usage_windows::model_wait::record(
                &db, &session, "temporary", Some(1),
            );
            record().await.unwrap();
            let runs = crate::ChatCancelMap::default();
            let reserved = AtomicBool::new(true);
            let next = Arc::new(crate::ChatRunControl::pending());
            let attempt = admit_due_wake(
                &db, &runs, &reserved, &session, next,
            );
            tokio::pin!(attempt);
            assert!(tokio::time::timeout(Duration::from_millis(35), &mut attempt)
                .await.is_err(), "{case}: returned before release");
            let replacement = Arc::new(crate::ChatRunControl::pending());
            match case {
                "stop" => {
                    crate::agent::objective::ObjectiveStore::new(db.clone())
                        .request_chat_session_cancel(&session).await.unwrap();
                }
                "renew" => { record().await.unwrap(); }
                "clear" => {
                    sqlx::query("DELETE FROM model_availability_waits").execute(&db).await.unwrap();
                }
                "revision" => {
                    sqlx::query("UPDATE objectives SET revision=revision+1").execute(&db).await.unwrap();
                }
                "message" => {
                    sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at)
                        VALUES ('later',?,'user','Different task',0)")
                        .bind(&session).execute(&db).await.unwrap();
                }
                "terminal" => {
                    sqlx::query("UPDATE chat_turn_state SET completed_at=2").execute(&db).await.unwrap();
                }
                "owner" => {
                    reserved.store(false, Ordering::SeqCst);
                    admit_chat_run(&runs, &reserved, &session, replacement.clone()).await.unwrap();
                }
                _ => unreachable!(),
            }
            reserved.store(false, Ordering::SeqCst);
            let result = tokio::time::timeout(Duration::from_secs(3), attempt).await.unwrap();
            assert!(result.unwrap().is_none(), "{case}: stale timer took the session");
            if case == "owner" {
                assert!(Arc::ptr_eq(&runs.lock().await[&session], &replacement));
                clear_chat_running_if_current(&runs, &session, &replacement).await;
            }
            assert!(runs.lock().await.is_empty());
            let pending = crate::agent::usage_windows::model_wait::load(&db, &session)
                .await.unwrap().map(|wait| wait.attempts);
            assert_eq!(pending, match case {
                "clear" | "stop" => None,
                "renew" => Some(2),
                _ => Some(1),
            });
        }
    }

    #[tokio::test]
    async fn dot044_reserved_manual_model_change_keeps_the_due_wake() {
        use std::time::Duration;
        let session = "reserved-wake-new-model";
        let (db, _, _) = interrupted_model_wake(session).await;
        crate::agent::usage_windows::model_wait::record(&db, session, "temporary", Some(1))
            .await.unwrap();
        let runs = crate::ChatCancelMap::default();
        let reserved = AtomicBool::new(true);
        let next = Arc::new(crate::ChatRunControl::pending());
        let attempt = admit_due_wake(
            &db, &runs, &reserved, session, next.clone(),
        );
        tokio::pin!(attempt);
        assert!(tokio::time::timeout(Duration::from_millis(35), &mut attempt).await.is_err());
        let mut tx = crate::storage::db::begin_write(&db).await.unwrap();
        sqlx::query("UPDATE sessions SET model_id='replacement' WHERE id=?")
            .bind(session).execute(&mut *tx).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,completion_state,created_at)
            VALUES ('manual-model-switch:fixture',?,'system','Changed model','turn_notice',2)")
            .bind(session).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        reserved.store(false, Ordering::SeqCst);
        let (mut guard, wake, _) = tokio::time::timeout(Duration::from_secs(3), attempt)
            .await.unwrap().unwrap().expect("a switch notice is not a new request");
        assert_eq!(wake.root_turn_id, "root");
        clear_chat_running_if_current(&runs, session, &next).await;
        guard.disarm();
    }

    #[derive(Debug, PartialEq)]
    pub(super) enum WakeStep {
        PoolTimeout,
        Selected,
    }

    tokio::task_local! {
        static WAKE_STEPS: tokio::sync::mpsc::UnboundedSender<WakeStep>;
    }

    pub(super) fn observe(step: WakeStep) {
        let _ = WAKE_STEPS.try_with(|tx| tx.send(step));
    }

    #[tokio::test]
    async fn dot044_reserved_pool_timeout_does_not_consume_the_wake() {
        use std::time::Duration;
        let session = "reserved-wake-pool-timeout";
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("wake.db");
        let url = format!("sqlite:{}?mode=rwc", file.display());
        let (fixture, _, _) = model_wake_at(&url, session).await;
        crate::agent::usage_windows::model_wait::record(&fixture, session, "temporary", Some(1))
            .await.unwrap();
        fixture.close().await;
        let db = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1)
            .acquire_timeout(Duration::from_millis(120))
            .connect(&url).await.unwrap();
        let runs = crate::ChatCancelMap::default();
        let reserved = AtomicBool::new(true);
        let next = Arc::new(crate::ChatRunControl::pending());
        let held = db.acquire().await.unwrap();
        let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        let attempt = WAKE_STEPS.scope(
            tx,
            admit_due_wake(&db, &runs, &reserved, session, next.clone()),
        );

        // Keep polling the wake while orchestrating contention. Parking it on
        // a timer can strand the sole connection halfway through the SELECT.
        let contention = async {
            assert_eq!(events.recv().await, Some(WakeStep::PoolTimeout));
            assert!(runs.try_lock().is_ok());
            drop(held);
            loop {
                match events.recv().await.expect("wake ended before selection") {
                    WakeStep::Selected => break,
                    WakeStep::PoolTimeout => continue,
                }
            }
            let held = db.acquire().await.unwrap();
            reserved.store(false, Ordering::SeqCst);
            assert_eq!(events.recv().await, Some(WakeStep::PoolTimeout));
            assert!(runs.try_lock().is_ok());
            drop(held);
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(attempt, contention)
        })
        .await
        .expect("wake stalled during pool handoff");
        let (mut guard, wake, _) = result.unwrap().expect("original wake was lost");
        assert_eq!(wake.root_turn_id, "root");
        clear_chat_running_if_current(&runs, session, &next).await;
        guard.disarm();
        db.close().await;
    }

    #[tokio::test]
    async fn dot044_reserved_old_timer_cannot_claim_renewal_before_first_lock() {
        use std::time::Duration;
        let session = "reserved-wake-renewal-before-lock";
        let (db, _, _) = interrupted_model_wake(session).await;
        let record = || crate::agent::usage_windows::model_wait::record(&db, session, "busy", Some(1));
        record().await.unwrap();
        let runs = crate::ChatCancelMap::default();
        let reserved = AtomicBool::new(true);
        let held = runs.lock().await;
        let old = admit_due_wake(
            &db, &runs, &reserved, session, Arc::new(crate::ChatRunControl::pending()),
        );
        tokio::pin!(old);
        assert!(tokio::time::timeout(Duration::from_millis(70), &mut old).await.is_err());
        assert_eq!(record().await.unwrap().attempts, 2);
        drop(held);
        reserved.store(false, Ordering::SeqCst);
        assert!(tokio::time::timeout(Duration::from_secs(3), old).await.unwrap().unwrap().is_none(),
            "the first timer stole the new wait");
        assert!(runs.lock().await.is_empty());
        let next = Arc::new(crate::ChatRunControl::pending());
        let (mut guard, _, _) = admit_due_wake(
            &db, &runs, &reserved, session, next.clone(),
        ).await.unwrap().unwrap();
        clear_chat_running_if_current(&runs, session, &next).await;
        guard.disarm();
    }

    #[tokio::test]
    async fn dot044_reserved_route_change_keeps_untimed_wait() {
        use std::time::Duration;
        let session = "reserved-wake-settings-change";
        let (db, _, _) = interrupted_model_wake(session).await;
        crate::agent::usage_windows::model_wait::record(&db, session, "unavailable", None)
            .await.unwrap();
        let runs = crate::ChatCancelMap::default();
        let reserved = AtomicBool::new(true);
        let next = Arc::new(crate::ChatRunControl::pending());
        let attempt = admit_due_wake(
            &db, &runs, &reserved, session, next.clone(),
        );
        tokio::pin!(attempt);
        assert!(tokio::time::timeout(Duration::from_millis(70), &mut attempt).await.is_err(),
            "dropping the settings wake leaves no timer to resume the session");
        reserved.store(false, Ordering::SeqCst);
        let (mut guard, _, _) = tokio::time::timeout(Duration::from_secs(3), attempt)
            .await.unwrap().unwrap().unwrap();
        clear_chat_running_if_current(&runs, session, &next).await;
        guard.disarm();
    }

    #[tokio::test]
    async fn dot044_reserved_pool_contention_leaves_other_sessions_available() {
        use std::time::Duration;
        let session = "reserved-wake-busy-pool";
        let (db, _, _) = interrupted_model_wake(session).await;
        crate::agent::usage_windows::model_wait::record(&db, session, "temporary", Some(1))
            .await.unwrap();
        let runs = crate::ChatCancelMap::default();
        let reserved = AtomicBool::new(true);
        let next = Arc::new(crate::ChatRunControl::pending());
        let attempt = admit_due_wake(
            &db, &runs, &reserved, session, next.clone(),
        );
        tokio::pin!(attempt);
        assert!(tokio::time::timeout(Duration::from_millis(35), &mut attempt).await.is_err());
        let mut held = vec![];
        for _ in 0..db.options().get_max_connections() {
            held.push(db.acquire().await.unwrap());
        }
        reserved.store(false, Ordering::SeqCst);
        assert!(tokio::time::timeout(Duration::from_millis(650), &mut attempt).await.is_err());
        assert!(runs.try_lock().is_ok(), "one model wait blocked all chat admissions");
        drop(held);
        let (mut guard, _, _) = tokio::time::timeout(Duration::from_secs(3), attempt)
            .await.unwrap().unwrap().unwrap();
        clear_chat_running_if_current(&runs, session, &next).await;
        guard.disarm();
    }

    #[tokio::test]
    async fn dot048c_deferred_model_restart_is_visible_to_heartbeat_only_after_wait_is_gone() {
        use crate::agent::thin_restart::running_without_executor;
        let session = "deferred-restart";
        let (db, _, _) = interrupted_model_wake(session).await;
        let now = Utc::now().timestamp_millis() + 600_000;
        sqlx::query("INSERT INTO model_availability_waits(session_id,reason,updated_at) VALUES (?,'busy',1)")
            .bind(session).execute(&db).await.unwrap();
        assert!(running_without_executor(&db, now, 0, |_| false).await.unwrap().is_empty());
        sqlx::query("DELETE FROM model_availability_waits").execute(&db).await.unwrap();
        assert!(running_without_executor(&db, now, 0, |_| true).await.unwrap().is_empty());
        assert_eq!(running_without_executor(&db, now, 0, |_| false).await.unwrap(), [session]);
        sqlx::query("DELETE FROM thin_restart_interruptions").execute(&db).await.unwrap();
        assert!(running_without_executor(&db, now, 0, |_| false).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn dot048c_wake_text_requires_ownership_before_streaming_or_settling() {
        use crate::agent::{model_transport::tests::{wake_round, WakeReply}, thin_restart::MODEL_WAKE, usage_windows::model_wait};
        let session = "wake-text";
        let (db, job, rev) = interrupted_model_wake(session).await;
        let control = crate::ChatRunControl::pending();
        bind_thin_restart(&db, &control, session, "root", &job, rev).await.unwrap();
        crate::register_session_executor(session, &control);
        let request = |kind| MODEL_WAKE.scope(
            (session.to_owned(), "root".to_owned(), control.run_instance_id.clone()),
            wake_round(&db, session, "root", kind),
        );
        // First answer lost its wait to a later retry. A late answer must not
        // stream, close the turn, or consume the newer timer.
        sqlx::query("INSERT INTO model_availability_waits(session_id,reason,updated_at) VALUES (?,'new',9999999999999)")
            .bind(session).execute(&db).await.unwrap();
        for reply in [WakeReply::MissingAuth, WakeReply::Obsolete] {
            let stale = request(reply).await.expect_err("new wait superseded this answer");
            assert!(stale.forbids_replay());
            assert!(stale.message().ends_with(crate::agent::model_transport::WAKE_RESPONSE_REJECTED));
        }
        assert!(model_wait::load(&db, session).await.unwrap().is_some());
        sqlx::query("UPDATE model_availability_waits SET updated_at=1").execute(&db).await.unwrap();
        let missing = request(WakeReply::MissingAuth).await.expect_err("current missing credential");
        assert!(!missing.message().ends_with(crate::agent::model_transport::WAKE_RESPONSE_REJECTED));
        let cancelled = request(WakeReply::CancelRetry).await.expect_err("cancelled during retry");
        assert!(cancelled.forbids_replay());
        assert!(model_wait::load(&db, session).await.unwrap().is_some());
        // A retry can use different wording because the partial text was
        // never delivered. Only the complete, accepted answer is emitted.
        assert_eq!(request(WakeReply::Truncated).await.unwrap(), 0);
        assert!(model_wait::load(&db, session).await.unwrap().is_none());
        // Later responses without a pending timer still need a current objective.
        assert_eq!(request(WakeReply::Text).await.unwrap(), 0);
        // A completed failure must not leave the parent claiming future
        // messages. It also must not clear a newer wait on a late error.
        sqlx::query("INSERT INTO model_availability_waits(session_id,reason,updated_at) VALUES (?,'due',1)")
            .bind(session).execute(&db).await.unwrap();
        let exhausted = request(WakeReply::Exhausted).await.expect_err("truncated three times");
        assert!(exhausted.message().starts_with("MODEL_OUTPUT_TRUNCATED"));
        assert!(model_wait::load(&db, session).await.unwrap().is_none());
        sqlx::query("UPDATE objectives SET revision=revision+1").execute(&db).await.unwrap();
        assert!(request(WakeReply::Obsolete).await.expect_err("late answer to an old objective").forbids_replay());
        crate::unregister_session_executor(session, &control);
    }

    #[tokio::test]
    async fn dot048c_model_response_retires_only_its_own_wait_and_projection() {
        use crate::agent::{model_transport::tests::{wake_round, WakeReply}, thin_restart::MODEL_WAKE, thin_state, usage_windows::model_wait};
        let session = "response-wake";
        let (db, job, rev) = interrupted_model_wake(session).await;
        let control = crate::ChatRunControl::pending();
        bind_thin_restart(&db, &control, session, "root", &job, rev).await.unwrap();
        sqlx::query("INSERT INTO model_availability_waits(session_id,reason,updated_at) VALUES (?,'busy',1)")
            .bind(session).execute(&db).await.unwrap();
        let respond = |run: String| MODEL_WAKE.scope(
            (session.to_owned(), "root".to_owned(), run), model_wait::clear_after_response(&db, session, Some(control.cancel.as_ref())),
        );
        assert!(!respond("old".to_owned()).await.unwrap());
        assert!(model_wait::load(&db, session).await.unwrap().is_some(), "late response erased a newer wait");
        let state = || thin_state::load(&db, session);
        assert_eq!(state().await.unwrap().unwrap().state, thin_state::SessionState::WaitingWake);
        crate::register_session_executor(session, &control);
        let run = control.run_instance_id.clone();
        sqlx::query("UPDATE model_availability_waits SET updated_at=9999999999999").execute(&db).await.unwrap();
        assert!(!respond(run.clone()).await.unwrap());
        assert!(model_wait::load(&db, session).await.unwrap().is_some());
        sqlx::query("UPDATE model_availability_waits SET updated_at=1").execute(&db).await.unwrap();
        control.cancel.store(true, Ordering::SeqCst);
        assert!(!respond(run.clone()).await.unwrap());
        assert!(model_wait::load(&db, session).await.unwrap().is_some());
        assert_eq!(state().await.unwrap().unwrap().state, thin_state::SessionState::WaitingWake);
        control.cancel.store(false, Ordering::SeqCst);
        sqlx::query("CREATE TRIGGER reject_projection BEFORE UPDATE ON thin_session_state BEGIN SELECT RAISE(ABORT,'blocked'); END")
            .execute(&db).await.unwrap();
        let request = || MODEL_WAKE.scope(
            (session.to_owned(), "root".to_owned(), run.clone()),
            wake_round(&db, session, "root", WakeReply::Tool),
        );
        let error = request().await.expect_err("rolled-back wake returned an executable tool");
        assert!(error.forbids_replay(), "{error}");
        assert!(!error.message().contains("blocked"));
        assert!(model_wait::load(&db, session).await.unwrap().is_some());
        assert_eq!(state().await.unwrap().unwrap().state, thin_state::SessionState::WaitingWake);
        sqlx::query("DROP TRIGGER reject_projection").execute(&db).await.unwrap();
        assert_eq!(request().await.unwrap(), 1);
        // Later tool rounds on the same executor have no wait left to retire.
        assert_eq!(request().await.unwrap(), 1);
        // Losing the objective revision between rounds invalidates the
        // executor even if it successfully consumed its original wait.
        sqlx::query("UPDATE objectives SET revision=revision+1").execute(&db).await.unwrap();
        let stale = MODEL_WAKE.scope(
            (session.to_owned(), "root".to_owned(), run.clone()),
            wake_round(&db, session, "root", WakeReply::ObsoleteTool),
        ).await.expect_err("obsolete objective reached the provider");
        assert!(stale.forbids_replay());
        sqlx::query("UPDATE objectives SET revision=revision-1").execute(&db).await.unwrap();
        // A transient write-lock failure can clear before the final ownership
        // check. A later round must be able to stop, despite having no timer.
        let mut tx = crate::storage::db::begin_write(&db).await.unwrap();
        assert!(model_wait::claim_wake_response(
            &mut tx, session, "root", &run, Utc::now().timestamp_millis(),
        ).await.unwrap(), "current later round cannot settle");
        tx.rollback().await.unwrap();
        crate::unregister_session_executor(session, &control);
        assert!(model_wait::load(&db, session).await.unwrap().is_none());
        let active = state().await.unwrap().unwrap();
        assert_eq!(active.state, thin_state::SessionState::Running);
        assert!(active.waiting_for.is_none() && active.wake_source.is_none() && active.reason.is_none());
    }

    // CF-DOT-048-C. The model responded, the tool finished, then the host died
    // before the next response. Old builds deleted the wait but left its projection.
    #[tokio::test]
    async fn second_restart_after_model_wake_claims_only_the_interrupted_active_turn() {
        let session = "second-restart";
        let (db, objective, revision) = interrupted_model_wake(session).await;
        let claim = || async {
            claim_and_register_restart(&db, session, "root", (&objective, revision), &crate::ChatRunControl::pending())
                .await.unwrap()
        };
        for (block, undo) in [
            ("INSERT INTO model_availability_waits(session_id,reason,updated_at) VALUES ('second-restart','busy',1)",
             "DELETE FROM model_availability_waits"),
            ("UPDATE thin_session_state SET wake_source='background-task'", "UPDATE thin_session_state SET wake_source='model-availability'"),
            ("UPDATE chat_turn_state SET status='waiting'", "UPDATE chat_turn_state SET status='active'"),
            ("UPDATE chat_turn_state SET terminal_reason='cancelled'", "UPDATE chat_turn_state SET terminal_reason=NULL"),
            ("INSERT INTO chat_session_cancel_intents(session_id,status,requested_at,updated_at) VALUES ('second-restart','requested',2,2)",
             "DELETE FROM chat_session_cancel_intents WHERE session_id='second-restart'"),
            ("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('later','second-restart','user','new task',2)",
             "DELETE FROM messages WHERE id='later'"),
        ] {
            sqlx::query(block).execute(&db).await.unwrap();
            assert!(claim().await.is_none(), "{block}");
            let saved = crate::agent::thin_state::load(&db, session).await.unwrap().unwrap();
            assert_eq!(saved.state, crate::agent::thin_state::SessionState::WaitingWake);
            assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM thin_restart_claims WHERE root_turn_id='root'")
                .fetch_one(&db).await.unwrap(), 0, "{block}");
            sqlx::query(undo).execute(&db).await.unwrap();
        }
        assert!(claim().await.is_some(), "a cleared model wait cannot strand a captured active turn");
        assert!(claim().await.is_none(), "never register a second owner");
        let state = crate::agent::thin_state::load(&db, session).await.unwrap().unwrap();
        assert_eq!(state.state, crate::agent::thin_state::SessionState::Running);
        assert!(state.waiting_for.is_none() && state.wake_source.is_none() && state.reason.is_none());
    }

    async fn managed_restart_artifact(
        db: &sqlx::SqlitePool,
        job: &str,
        session: &str,
        repo: &std::path::Path,
        container: &std::path::Path,
    ) -> anyhow::Result<std::path::PathBuf> {
        use crate::util::no_window::NoWindow;
        use crate::agent::execution_workspace::{allocate_or_attach, ExecutionWorkspaceRequest};
        for args in [
            &["symbolic-ref", "HEAD", "refs/heads/main"][..],
            &["-c", "user.name=Test", "-c", "user.email=test@example.com",
              "-c", "commit.gpgsign=false", "commit", "--allow-empty", "-m", "base"],
        ] {
            let out = std::process::Command::new("git").no_window()
                .current_dir(repo).args(args).output()?;
            assert!(out.status.success(), "failed to initialize managed repository");
        }
        let ws = Box::pin(allocate_or_attach(db, ExecutionWorkspaceRequest {
            objective_id: job.to_owned(),
            session_id: Some(session.to_owned()),
            source_cwd: repo.to_path_buf(),
            workspace_container: container.to_path_buf(),
            process_instance: crate::agent::objective::current_process_instance(),
        })).await?;
        Ok(ws.worktree_path.join("artifact.txt"))
    }

    #[tokio::test]
    async fn dot048d_conflict_during_waiting_system_restart_must_end_the_owned_turn() -> anyhow::Result<()> {
        use crate::agent::thin_state;
        let session = "dot048d-system-restart";
        let (db, job, rev) = interrupted_session("sqlite::memory:", session).await;
        sqlx::query("UPDATE objectives SET status='waiting_system' WHERE id=?")
            .bind(&job).execute(&db).await.unwrap();
        let sandbox = tempfile::tempdir()?;
        let repo = sandbox.path().join("source");
        let container = sandbox.path().join("worktrees");
        use crate::util::no_window::NoWindow;
        assert!(std::process::Command::new("git").no_window()
            .args(["init", "-q"]).arg(&repo).output()?.status.success());
        let file = managed_restart_artifact(&db, &job, session, &repo, &container).await?;
        std::fs::write(&file, "preserved")?;
        let runs = crate::ChatCancelMap::default();
        let (mut guard, key) = admit_scheduled_resume(
            &db, &runs, &AtomicBool::new(false), session, "root", Some((&job, rev)),
            Arc::new(crate::ChatRunControl::pending()),
        ).await.unwrap().unwrap();
        guard.attach_durable_db(db.clone());
        assert!(prepare_restart_dispatch(&db, &mut guard, &key).await.unwrap());
        assert!(retain_restart(&db, &mut guard, &key, "started").await.unwrap());
        // A waiting job is still visible until its owner settles the conflict.
        use crate::commands::liveness_store as live;
        let now = Utc::now().timestamp_millis();
        assert_eq!(live::project_unfinished_objectives(&db, now).await?, 1);
        let wake = || sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM session_liveness_leases
             WHERE session_id=? AND objective_id=? AND owner_kind='wake' AND status='active'",
        ).bind(session).bind(&job).fetch_one(&db);
        assert_eq!(wake().await?, 1);
        guard.settle_now(Some(turn_directory::CONFLICT)).await.unwrap();
        assert!(runs.lock().await.is_empty());
        let stopped: bool = sqlx::query_scalar(
            "SELECT completed_at IS NOT NULL AND terminal_reason LIKE '%目录%'
             FROM chat_turn_state WHERE root_turn_id='root'"
        ).fetch_one(&db).await.unwrap();
        assert!(stopped, "resumed waiting_system turn lost its directory failure");
        let state = thin_state::load(&db, session).await.unwrap().unwrap();
        assert_eq!(state.failure_signature.as_deref(), Some("round_stopped"));
        // An ended wait must not fabricate a wake after startup or lose work.
        let age = live::STALE_OBJECTIVE_AGE_MS + 1;
        let changed = sqlx::query(
            "UPDATE execution_workspaces SET updated_at=?,lease_expires_at=? WHERE objective_id=?",
        ).bind(now - age).bind(now - 1).bind(&job).execute(&db).await?;
        assert_eq!(changed.rows_affected(), 1);
        let projected = live::project_unfinished_objectives(&db, now + 5_000).await?;
        let events = live::run_supervision_cycle(&db, now + 66_000).await?;
        let cleanup = Box::pin(crate::agent::execution_workspace::run_cleanup_pass(
            &db, &container, "stopped-waiting-test",
        )).await?;
        assert_eq!((projected, events.len(), cleanup.closed, file.is_file()), (0, 0, 0, true));
        assert_eq!(wake().await?, 0);
        assert_eq!(std::fs::read_to_string(&file)?, "preserved");
        Ok(())
    }

    #[tokio::test]
    async fn waiting_resume_keeps_user_root_and_current_grant_without_steers() {
        use crate::agent::TurnCapability::{Deliver, Implement, ReviewOnly};
        let session = "waiting-plain";
        let (db, _, _) = interrupted_session("sqlite::memory:", session).await;
        let mut history = crate::storage::load_agent_history(&db, session).await.unwrap();
        let text = "先系统分析，不要修改代码";
        sqlx::query("UPDATE sessions SET delivery_authorized=1 WHERE id=?")
            .bind(session).execute(&db).await.unwrap();
        for (ceiling, expected) in [(Deliver, Deliver), (Implement, Implement), (ReviewOnly, ReviewOnly)] {
            let cap = thin_resume_contract(&db, session, "root", text, &mut history, ceiling)
                .await.unwrap().unwrap().capability;
            assert_eq!(cap, expected);
        }
        sqlx::query("UPDATE sessions SET delivery_authorized=0 WHERE id=?")
            .bind(session).execute(&db).await.unwrap();
        let revoked = thin_resume_contract(&db, session, "root", "implement", &mut history, Deliver)
            .await.unwrap().unwrap();
        assert_eq!(revoked.capability, Implement);
        history.push(thin_resume_message("wake", session, 1, "resume"));
        let root = history.iter().rev()
            .find(|m| m.role == "user" && m.completion_state.is_none()).unwrap();
        assert_eq!(root.id, "root");
    }

    #[tokio::test]
    async fn thin_resume_preserves_strict_read_only_for_delegated_read_only_sub_sessions() {
        use crate::agent::TurnCapability::{Deliver, Implement, ReviewOnly, StrictReadOnly};
        let session = "delegated-strict-ro";
        let (db, _, _) = interrupted_session("sqlite::memory:", session).await;
        sqlx::query(
            "INSERT INTO task_runs(id, session_id, title, description, status, cwd, sub_session_id, created_at, read_only)
             VALUES ('task-ro-1', 'parent-session', '只读核查', '只读审查', 'running', '/tmp/proj', ?, '2026-12-30T00:00:00Z', 1)",
        )
        .bind(session)
        .execute(&db)
        .await
        .unwrap();
        sqlx::query("UPDATE sessions SET delivery_authorized=1 WHERE id=?")
            .bind(session)
            .execute(&db)
            .await
            .unwrap();

        let mut history = crate::storage::load_agent_history(&db, session).await.unwrap();
        for ceiling in [Deliver, Implement, ReviewOnly, StrictReadOnly] {
            let restored = thin_resume_contract(
                &db,
                session,
                "root",
                "先系统分析，不要修改代码",
                &mut history,
                ceiling,
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(restored.capability, StrictReadOnly);
            assert!(restored.grants.explicit_read_only);
        }

        // An applied_steer_review event must never relax StrictReadOnly into ReviewOnly.
        sqlx::query(
            "INSERT INTO messages(id, session_id, role, content, created_at)
             VALUES ('steer-ro', ?, 'user', '继续只读分析', 3)",
        )
        .bind(session)
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO chat_run_controls(run_instance_id, session_id, root_turn_id, objective_id, objective_revision, status, created_process_instance, created_at, updated_at, settled_at)
             SELECT 'run-ro', session_id, root_turn_id, objective_id, 1, 'completed', 'proc-ro', 1, 2, 2
             FROM chat_turn_state WHERE session_id=? AND root_turn_id='root'",
        )
        .bind(session)
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO gate_events(id, session_id, kind, content, message_id, created_at)
             VALUES ('ge-ro', ?, 'applied_steer_review', 'run-ro', 'steer-ro', 3)",
        )
        .bind(session)
        .execute(&db)
        .await
        .unwrap();
        let mut history_with_steer = crate::storage::load_agent_history(&db, session).await.unwrap();
        assert_eq!(
            restore_steer_limits(&db, session, "root", &mut history_with_steer, StrictReadOnly)
                .await
                .unwrap(),
            Some(StrictReadOnly)
        );
    }

    #[tokio::test]
    async fn internal_user_role_warnings_do_not_supersede_a_request() {
        let session = "internal-warning";
        let (db, _, _) = interrupted_session("sqlite::memory:", session).await;
        for state in ["gate_warning", "turn_error", "turn_notice"] {
            sqlx::query(
                "INSERT INTO messages(id,session_id,role,content,completion_state,created_at)
                 VALUES (?,?,'user','notice',?,2)",
            )
            .bind(state).bind(session).bind(state).execute(&db).await.unwrap();
        }
        let mut history = crate::storage::load_agent_history(&db, session).await.unwrap();
        let restored = thin_resume_contract(
            &db, session, "root", "implement", &mut history, crate::agent::TurnCapability::Implement,
        ).await.unwrap();
        let mut conn = db.acquire().await.unwrap();
        let current = restart_still_current(&mut conn, session, "root").await.unwrap();
        assert_eq!((restored.is_some(), current), (true, true));
        assert_eq!(history.last().unwrap().completion_state.as_deref(), Some("turn_notice"));
    }

    #[tokio::test]
    async fn earlier_steer_remains_bound_across_objective_revisions() {
        let session = "steer-revision";
        let (db, job, rev) = interrupted_session("sqlite::memory:", session).await;
        sqlx::query("UPDATE chat_run_controls SET objective_id=?,objective_revision=? WHERE run_instance_id='old'")
            .bind(&job).bind(rev).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('note',?,'user','note',2)")
            .bind(session).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO gate_events(id,session_id,kind,content,message_id,created_at)
                     VALUES ('event',?,'applied_steer_review','old','note',2)")
            .bind(session).execute(&db).await.unwrap();
        let mut conn = db.acquire().await.unwrap();
        for (revision, actor, expected) in [(rev, rev, true), (rev + 1, rev, true), (rev, rev + 1, false)] {
            sqlx::query("UPDATE chat_run_controls SET objective_revision=? WHERE run_instance_id='old'")
                .bind(actor).execute(&mut *conn).await.unwrap();
            sqlx::query("UPDATE objectives SET revision=? WHERE id=?")
                .bind(revision).bind(&job).execute(&mut *conn).await.unwrap();
            assert_eq!(restart_still_current(&mut conn, session, "root").await.unwrap(), expected, "revision {revision}");
        }
    }

    #[tokio::test]
    async fn restart_only_recovers_steers_of_the_interrupted_owner() {
        let session = "applied-steer";
        let (db, job, rev) = interrupted_session("sqlite::memory:", session).await;
        sqlx::query("UPDATE chat_run_controls SET objective_id=?,objective_revision=? WHERE run_instance_id='old'")
            .bind(&job).bind(rev).execute(&db).await.unwrap();
        let mut conn = db.acquire().await.unwrap();
        sqlx::query(
            "INSERT INTO messages(id,session_id,role,content,created_at)
            VALUES ('note',?,'user','Report the result only.',2)",
        )
        .bind(session)
        .execute(&mut *conn)
        .await
        .unwrap();
        assert!(!restart_still_current(&mut conn, session, "root")
            .await
            .unwrap());
        for (owner, kind, valid) in [
            ("other", "applied_steer_review", false),
            ("old", "notice_marker", false),
            ("old", "applied_steer_review", true),
        ] {
            sqlx::query(
                "INSERT OR REPLACE INTO gate_events(id,session_id,kind,content,message_id,created_at)
                VALUES ('event',?,?,?,'note',2)",
            )
            .bind(session)
            .bind(kind)
            .bind(owner)
            .execute(&mut *conn)
            .await
            .unwrap();
            assert_eq!(
                restart_still_current(&mut conn, session, "root")
                    .await
                    .unwrap(),
                valid,
                "{owner}/{kind}"
            );
        }
        drop(conn);
        use crate::agent::TurnCapability::{Deliver, ReviewOnly};
        let mut history = crate::storage::load_agent_history(&db, session)
            .await
            .unwrap();
        let restored = thin_resume_contract(
            &db, session, "root", "implement", &mut history, Deliver,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(restored.capability, ReviewOnly);
        assert!(restored.grants.explicit_read_only);
        let root = history
            .iter()
            .rev()
            .find(|m| m.role == "user" && m.completion_state.is_none())
            .unwrap();
        assert_eq!(root.id, "root");
        assert_eq!(
            restore_steer_limits(&db, session, "root", &mut history, Deliver)
                .await
                .unwrap(),
            Some(ReviewOnly)
        );
        assert_eq!(
            history.last().unwrap().completion_state.as_deref(),
            Some("applied_steer")
        );
        let mut conn = db.acquire().await.unwrap();
        // The same words can be a new turn. No inference from text or timestamps.
        sqlx::query(
            "INSERT INTO messages(id,session_id,role,content,created_at)
            SELECT 'new',session_id,role,content,created_at FROM messages WHERE id='note'",
        )
        .execute(&mut *conn)
        .await
        .unwrap();
        assert!(!restart_still_current(&mut conn, session, "root")
            .await
            .unwrap());
        drop(conn);
        let mut history = crate::storage::load_agent_history(&db, session)
            .await
            .unwrap();
        assert!(thin_resume_contract(
            &db, session, "root", "implement", &mut history, Deliver,
        )
        .await
        .unwrap()
        .is_none());
        assert!(
            restore_steer_limits(&db, session, "root", &mut history, Deliver)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn restart_owner_failure_leaves_no_claim_after_reopen() {
        let session = "restart-failed-owner";
        let temp = tempfile::tempdir().unwrap();
        let url = format!(
            "sqlite:{}?mode=rwc",
            temp.path().join("restart.db").display()
        );
        let (db, job, revision) = interrupted_session(&url, session).await;
        let runs = crate::ChatCancelMap::default();
        let reserved = AtomicBool::new(false);
        let first = Arc::new(crate::ChatRunControl::pending());
        sqlx::query(
            "CREATE TRIGGER reject_owner BEFORE INSERT ON chat_run_controls
                     BEGIN SELECT RAISE(ABORT,'fixture rejected owner'); END",
        )
        .execute(&db)
        .await
        .unwrap();
        let error = admit_thin_resume(
            &db,
            &runs,
            &reserved,
            session,
            "root",
            Some((&job, revision)),
            first,
        )
        .await
        .err()
        .expect("expected the owner registration to fail");
        assert!(
            error.to_string().contains("fixture rejected owner"),
            "{error}"
        );
        assert!(runs.lock().await.is_empty());
        crate::storage::db::close_and_release_files(db).await;
        let db = crate::storage::db::connect(&url).await.unwrap();
        let claims: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM thin_restart_claims")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(claims, 0, "restart claim escaped without its owner");
        sqlx::query("DROP TRIGGER reject_owner")
            .execute(&db)
            .await
            .unwrap();
        let stale = Arc::new(crate::ChatRunControl::pending());
        assert!(admit_thin_resume(
            &db,
            &runs,
            &reserved,
            session,
            "root",
            Some((&job, revision + 1)),
            stale
        )
        .await
        .unwrap()
        .is_none());
        assert!(runs.lock().await.is_empty());
        let retry = Arc::new(crate::ChatRunControl::pending());
        let (mut guard, key) = admit_thin_resume(
            &db,
            &runs,
            &reserved,
            session,
            "root",
            Some((&job, revision)),
            retry.clone(),
        )
        .await
        .unwrap()
        .expect("the next owner must be able to resume");
        let count:i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM thin_restart_claims c JOIN chat_run_controls r USING(session_id,root_turn_id)
             WHERE c.claim_key=? AND r.run_instance_id=? AND r.status='active'
               AND r.objective_id=? AND r.objective_revision=? AND r.created_at>=c.claimed_at")
            .bind(&key).bind(&retry.run_instance_id).bind(&job).bind(revision).fetch_one(&db).await.unwrap();
        assert_eq!(count, 1);
        clear_chat_running_if_current(&runs, session, &retry).await;
        guard.disarm();
        crate::storage::db::close_and_release_files(db).await;
    }

    #[tokio::test]
    async fn restart_crash_on_either_side_of_commit() {
        use crate::util::no_window::NoWindow;
        const STAGE: &str = "CODEFACTORY_RESTART_COMMIT_FIXTURE";
        const SESSION: &str = "restart-crash";
        if let Ok(stage) = std::env::var(STAGE) {
            let db = crate::storage::db::connect("sqlite:recovery-fixture.db?mode=rw")
                .await
                .unwrap();
            if stage == "before" {
                let (key, _, _tx) =
                    crate::agent::thin_restart::begin_restart_claim(&db, SESSION, "root")
                        .await
                        .unwrap()
                        .unwrap();
                assert_eq!(key, "turn:root");
                // No Drop, rollback or graceful pool shutdown.
                std::process::exit(73);
            }
            assert_eq!(stage, "after");
            let (id, rev): (String, i64) =
                sqlx::query_as("SELECT id,revision FROM objectives WHERE root_turn_id='root'")
                    .fetch_one(&db)
                    .await
                    .unwrap();
            let owner = crate::ChatRunControl::pending();
            assert_eq!(
                claim_and_register_restart(&db, SESSION, "root", (&id, rev), &owner)
                    .await
                    .unwrap()
                    .as_deref(),
                Some("turn:root")
            );
            std::process::exit(74);
        }
        let dir = tempfile::tempdir().unwrap();
        let url = format!(
            "sqlite:{}?mode=rwc",
            dir.path().join("recovery-fixture.db").display()
        );
        let (db, job, revision) = interrupted_session(&url, SESSION).await;
        crate::agent::thin_state::save(
            &db,
            SESSION,
            &crate::agent::thin_state::ThinState::running(),
        )
        .await
        .unwrap();
        crate::storage::db::close_and_release_files(db).await;
        for (stage, code, expected) in [("before", 73, 0_i64), ("after", 74, 1)] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .no_window()
                .args(["--exact", "commands::chat::restart_admission_tests::restart_crash_on_either_side_of_commit", "--nocapture"])
                .env(STAGE, stage).current_dir(dir.path()).output().unwrap();
            assert_eq!(
                output.status.code(),
                Some(code),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let db = crate::storage::db::connect(&url).await.unwrap();
            let rows:(i64,i64) = sqlx::query_as("SELECT
                 (SELECT COUNT(*) FROM thin_restart_claims),
                 (SELECT COUNT(*) FROM chat_run_controls WHERE run_instance_id<>'old' AND objective_id=? AND objective_revision=?)")
                 .bind(&job).bind(revision).fetch_one(&db).await.unwrap();
            assert_eq!(rows, (expected, expected));
            if stage == "after" {
                crate::agent::thin_restart::capture_restart_interruptions(&db)
                    .await
                    .unwrap();
                crate::agent::thin_restart::reconcile_interrupted_tool_calls_on_startup(&db)
                    .await
                    .unwrap();
                crate::agent::objective::ObjectiveStore::new(db.clone())
                    .reconcile_stale_chat_run_controls(
                        &crate::agent::objective::current_process_instance(),
                    )
                    .await
                    .unwrap();
                assert!(claim_and_register_restart(
                    &db,
                    SESSION,
                    "root",
                    (&job, revision),
                    &crate::ChatRunControl::pending()
                )
                .await
                .unwrap()
                .is_none());
                // The original claim cannot be issued again. Only hand off setup
                // if this exact process exited before the dispatch fence.
                crate::agent::thin_derive::reconcile_orphan_turns(&db)
                    .await
                    .unwrap();
                let candidates = crate::agent::thin_restart::ResumeOrigin::Startup
                    .candidates(&db, Utc::now().timestamp_millis(), |id| {
                        crate::session_executor_alive(id) != Some(false)
                    })
                    .await
                    .unwrap();
                assert_eq!(candidates, vec![SESSION]);
                // Simulate a backwards clock step between admission and
                // handoff. The original receipt fence is keyed by claimed_at.
                let claimed_at = Utc::now().timestamp_millis() + 60_000;
                sqlx::query("UPDATE thin_restart_claims SET claimed_at=?")
                    .bind(claimed_at)
                    .execute(&db)
                    .await
                    .unwrap();
                let runs = crate::ChatCancelMap::default();
                let retry = Arc::new(crate::ChatRunControl::pending());
                let (mut guard, key) = admit_thin_resume(
                    &db,
                    &runs,
                    &AtomicBool::new(false),
                    SESSION,
                    "root",
                    Some((&job, revision)),
                    retry.clone(),
                )
                .await
                .unwrap()
                .expect("a dead owner lost the unstarted dispatch");
                assert_eq!(key, "turn:root");
                let counts: (i64, i64, i64) = sqlx::query_as(
                    "SELECT
                     (SELECT COUNT(*) FROM thin_restart_claims),
                     (SELECT COUNT(*) FROM chat_run_controls WHERE status='active'),
                     (SELECT COUNT(*) FROM messages WHERE role='user')",
                )
                .fetch_one(&db)
                .await
                .unwrap();
                let registered: i64 = sqlx::query_scalar(
                    "SELECT created_at FROM chat_run_controls WHERE run_instance_id=?",
                )
                .bind(&retry.run_instance_id)
                .fetch_one(&db)
                .await
                .unwrap();
                assert!(
                    registered >= claimed_at,
                    "handoff must preserve the receipt fence"
                );
                assert_eq!(counts, (1, 1, 1));
                assert!(!start_restart_dispatch(
                    &db,
                    SESSION,
                    &key,
                    &crate::ChatRunControl::pending()
                )
                .await
                .unwrap());
                assert!(start_restart_dispatch(&db, SESSION, &key, &retry)
                    .await
                    .unwrap());
                assert!(!start_restart_dispatch(&db, SESSION, &key, &retry)
                    .await
                    .unwrap());
                clear_chat_running_if_current(&runs, SESSION, &retry).await;
                guard.disarm();
            }
            crate::storage::db::close_and_release_files(db).await;
        }
    }

    #[tokio::test]
    async fn interrupted_dispatch_cannot_disappear_on_same_root_revision_change() -> anyhow::Result<()> {
        for case in [
            "managed",
            "preserved",
            "twice",
            "gap",
            "spent",
            "new_user",
            "live_lease",
            "waiting",
            "stop",
            "changed",
            "missing",
            "ambiguous",
            "invalid",
            "preparing",
        ] {
            let name = format!("interrupted-dispatch-{case}");
            let session = name.as_str();
            let (db, job, rev) = interrupted_session("sqlite::memory:", session).await;
            crate::agent::thin_state::save(&db, session, &crate::agent::thin_state::ThinState::running()).await?;
            let runs = crate::ChatCancelMap::default();
            let reserved = AtomicBool::new(false);
            let now = Utc::now().timestamp_millis();
            let steps = if matches!(case, "twice" | "gap") { 2 } else { 1 };
            let current = rev + steps;
            // M306 preserves a stale objective when there is uncommitted work.
            // It advances the revision without assigning another executor.
            use crate::util::no_window::NoWindow;
            let repo = tempfile::tempdir()?;
            assert!(std::process::Command::new("git")
                .no_window()
                .current_dir(repo.path())
                .args(["init", "-q"])
                .output()
                .unwrap()
                .status
                .success());
            let managed = tempfile::tempdir()?;
            let container = managed.path().join("worktrees");
            let file = if case == "managed" {
                managed_restart_artifact(&db, &job, session, repo.path(), &container).await?
            } else {
                let path = repo.path().to_string_lossy();
                let file = repo.path().join("artifact.txt");
                sqlx::query("INSERT INTO execution_workspaces(id,objective_id,session_id,repo_identity,repo_root,git_common_dir,worktree_path,worktree_identity,branch_name,base_ref,base_sha,head_sha,state,created_at,updated_at) VALUES ('ws',?,?,'fixture',?,?,?,?,'main','main','base','head','active',1,1)")
                        .bind(&job).bind(session).bind(path.as_ref()).bind(repo.path().join(".git").to_string_lossy().as_ref())
                        .bind(path.as_ref()).bind(path.as_ref()).execute(&db).await?;
                file
            };
            std::fs::write(&file, "preserved")?;
            for attempt in 0..=usize::from(case == "spent") {
                let owner = Arc::new(crate::ChatRunControl::pending());
                let (mut guard, key) = admit_thin_resume(
                    &db,
                    &runs,
                    &reserved,
                    session,
                    "root",
                    Some((&job, rev)),
                    owner.clone(),
                )
                .await?
                .unwrap();
                if !matches!(case, "preparing" | "spent") {
                    assert!(start_restart_dispatch(&db, session, &key, &owner).await?);
                }
                if case != "spent" || attempt == 1 {
                    for _ in 0..steps {
                        sqlx::query("UPDATE objectives SET updated_at=1 WHERE id=?")
                            .bind(&job)
                            .execute(&db)
                            .await?;
                        assert!(crate::commands::liveness_store::run_supervision_cycle(&db, now)
                            .await?
                            .is_empty());
                    }
                    let seen:i64=sqlx::query_scalar("SELECT o.revision FROM objectives o JOIN objective_events e
                            ON e.objective_id=o.id AND e.revision=o.revision WHERE o.id=? AND o.root_turn_id='root'
                            AND e.event_type='continuation_preserved' AND json_extract(e.detail_json,'$.reason')='dirty_workspace'")
                            .bind(&job).fetch_one(&db).await?;
                    assert_eq!(seen, current);
                }
                clear_chat_running_if_current(&runs, session, &owner).await;
                guard.disarm();
                sqlx::query("UPDATE chat_run_controls SET created_process_instance='2147483647:fixture' WHERE run_instance_id=?")
                    .bind(&owner.run_instance_id).execute(&db).await?;
                crate::agent::thin_restart::capture_restart_interruptions(&db).await?;
                crate::agent::objective::ObjectiveStore::new(db.clone())
                    .reconcile_stale_chat_run_controls(&crate::agent::objective::current_process_instance())
                    .await?;
            }
            let eligible = crate::agent::thin_restart::ResumeOrigin::Startup
                .candidates(&db, now + 1000, |_| false)
                .await?;
            assert!(
                eligible.iter().any(|s| s == session),
                "startup must see the interrupted root"
            );
            match case {
                "stop" => {
                    crate::agent::objective::ObjectiveStore::new(db.clone())
                        .request_chat_session_cancel(session)
                        .await?;
                }
                "new_user" => {
                    sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('later',?,'user','new work',?)")
                            .bind(session).bind(now+1).execute(&db).await?;
                }
                "waiting" => {
                    sqlx::query("INSERT INTO model_availability_waits(session_id,reason,resume_at_ms,updated_at) VALUES (?,'wait',9999999999999,2)")
                            .bind(session).execute(&db).await?;
                }
                "managed" | "preserved" | "preparing" | "twice" | "spent" => {}
                "gap" => {
                    assert_eq!(sqlx::query("DELETE FROM objective_events WHERE event_type='continuation_preserved' AND revision=?")
                            .bind(rev+1).execute(&db).await?.rows_affected(), 1);
                }
                _ => {
                    let change = match case {
                            "live_lease" => "UPDATE objectives SET lease_expires_at=9999999999999",
                            "changed" => "UPDATE objective_events SET event_type='status_transition' WHERE event_type='continuation_preserved'",
                            "missing" => "DELETE FROM objective_events WHERE event_type='continuation_preserved'",
                            "ambiguous" => "INSERT INTO objective_events(id,objective_id,revision,event_type,status,domain,detail_json,created_at)
                                SELECT 'extra',objective_id,revision,event_type,status,domain,detail_json,created_at FROM objective_events WHERE event_type='continuation_preserved'",
                            "invalid" => "UPDATE objective_events SET detail_json='{' WHERE event_type='continuation_preserved'",
                            _ => unreachable!(),
                        };
                    assert_eq!(sqlx::query(change).execute(&db).await?.rows_affected(), 1);
                }
            }
            for _ in 0..2 {
                crate::agent::thin_derive::reconcile_running_liveness(&db).await?;
                assert!(admit_thin_resume(
                    &db,
                    &runs,
                    &reserved,
                    session,
                    "root",
                    Some((&job, current)),
                    Arc::new(crate::ChatRunControl::pending()),
                )
                .await?
                .is_none());
            }
            assert!(runs.lock().await.is_empty());
            let db_state: (String, String, i64, i64, i64) = sqlx::query_as(
                "SELECT s.state,p.phase,(SELECT count(*) FROM thin_restart_claims),
                       (SELECT count(*) FROM chat_run_controls WHERE status='active'),
                       (SELECT count(*) FROM chat_turn_state WHERE completed_at IS NOT NULL)
                     FROM thin_session_state s CROSS JOIN thin_restart_preparations p WHERE s.session_id=?",
            )
            .bind(session)
            .fetch_one(&db)
            .await?;
            assert_eq!(std::fs::read_to_string(&file)?, "preserved");
            if !matches!(case, "managed" | "preserved" | "twice" | "spent") {
                assert_eq!((db_state.2, db_state.3, db_state.4), (1, 0, 0), "{case}");
                continue;
            }
            use crate::agent::objective::{DecisionRouter, ObjectiveStatus, ObjectiveStore, RouteSignal};
            let store = ObjectiveStore::new(db.clone());
            // An exhausted, superseded restart must retire without another
            // liveness lease. Its dirty directory still belongs to this turn.
            assert_eq!(store.get(&job).await?.unwrap().status, ObjectiveStatus::LegacyOrphan, "{case}");
            if case == "managed" {
                let age = crate::commands::liveness_store::STALE_OBJECTIVE_AGE_MS + 1;
                let marked = sqlx::query(
                    "UPDATE execution_workspaces SET updated_at=?,lease_expires_at=? WHERE objective_id=?",
                ).bind(now - age).bind(now - 1).bind(&job).execute(&db).await?;
                assert_eq!(marked.rows_affected(), 1);
                assert!(crate::commands::liveness_store::run_supervision_cycle(&db, now + age).await?.is_empty());
                let pass = Box::pin(crate::agent::execution_workspace::run_cleanup_pass(
                    &db, &container, "stopped-restart-test",
                )).await?;
                assert_eq!(pass.closed, 0, "archived work after interrupted dispatch");
                assert_eq!(std::fs::read_to_string(&file)?, "preserved");
                let audited: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM objective_events WHERE objective_id=?
                     AND event_type='status_transition' AND status='legacy_orphan'",
                ).bind(&job).fetch_one(&db).await?;
                assert_eq!(audited, 1);
            }
            for at in [now + 5000, now + 120_000] {
                let recoveries = crate::commands::liveness_store::run_supervision_cycle(&db, at).await?;

                for r in recoveries {
                    let id = r.objective_id.as_deref().unwrap();
                    assert_eq!(id, job);
                    let o = store.get(id).await?.unwrap();
                    if o.status == ObjectiveStatus::Active {
                        let d = DecisionRouter::route(
                            &o,
                            RouteSignal::TechnicalFailure {
                                domain: o.domain,
                                failure_code: "session_liveness_deadline_exceeded".into(),
                                failure_signature: format!("session_liveness_deadline_exceeded:{}", o.id),
                                next_observation_at: at + 5000,
                                resume_cursor: o.resume_cursor.clone().or_else(|| o.root_turn_id.clone()),
                            },
                        )
                        .unwrap();
                        store.apply_decision(o.revision, d.as_convergence()).await?;
                        crate::commands::liveness_store::resolve_event(
                            &db,
                            &r.event_id,
                            "recovered",
                            "decision_applied",
                            at,
                        )
                        .await?;
                    }
                }
            }
            let end: (String, i64, i64, i64, i64, i64) = sqlx::query_as(
                "SELECT status,
                    (SELECT COUNT(*) FROM objective_remediations WHERE status IN ('pending','claimed')),
                    (SELECT COUNT(*) FROM chat_run_controls WHERE status='active'),
                    (SELECT COUNT(*) FROM thin_restart_claims),
                    (SELECT COUNT(*) FROM chat_turn_state WHERE completed_at IS NOT NULL),
                    (SELECT COUNT(*) FROM session_liveness_leases WHERE status='active')
                    FROM objectives WHERE id=?",
            )
            .bind(&job)
            .fetch_one(&db)
            .await?;

            assert_eq!(end, ("legacy_orphan".into(), 0, 0, 1, 1, 0), "{case}");
            assert_eq!(std::fs::read_to_string(&file)?, "preserved");
            crate::agent::thin_derive::reconcile_running_liveness(&db).await?;
            for origin in [
                crate::agent::thin_restart::ResumeOrigin::Startup,
                crate::agent::thin_restart::ResumeOrigin::Heartbeat,
            ] {
                assert!(!origin
                    .candidates(&db, now + 180_000, |_| false)
                    .await?
                    .contains(&name));
            }
            let view = crate::agent::turn_view::read(&db, session).await?;
            assert!(
                matches!(&view,crate::agent::turn_view::TurnView::Ended {reason} if reason.contains(if case=="spent" {"已停止重试"} else {"无法确认"})),
                "after second interruption: {view:?} {db_state:?}"
            );
            let phase = if case == "spent" {
                "interrupted"
            } else {
                "uncertain"
            };
            assert_eq!(db_state, ("ended".into(), phase.into(), 1, 0, 1));
        }
        Ok(())
    }

    #[tokio::test]
    async fn only_a_dead_preparation_may_transfer_once() {
        for case in [
            "legacy", "stop", "newer", "answer", "revision", "sent", "sent-stale", "woken", "woken-wait", "woken-again", "spent", "wait", "system",
        ] {
            let session = format!("handoff-{case}");
            let session = session.as_str();
            let (db, job, rev) = interrupted_session("sqlite::memory:", session).await;
            crate::agent::thin_state::save(
                &db,
                session,
                &crate::agent::thin_state::ThinState::running(),
            )
            .await
            .unwrap();
            let runs = crate::ChatCancelMap::default();
            let reserved = AtomicBool::new(false);
            let get =
                |c| admit_thin_resume(&db, &runs, &reserved, session, "root", Some((&job, rev)), c);
            for round in 0..=usize::from(matches!(case, "spent" | "system")) {
                let owner = Arc::new(crate::ChatRunControl::pending());
                let (mut guard, key) = get(owner.clone()).await.unwrap().unwrap();
                if matches!(case, "sent" | "sent-stale" | "woken" | "woken-again" | "woken-wait" | "wait") {
                    assert!(start_restart_dispatch(&db, session, &key, &owner)
                        .await
                        .unwrap());
                }
                if case == "legacy" {
                    sqlx::query("DELETE FROM thin_restart_preparations")
                        .execute(&db)
                        .await
                        .unwrap();
                }
                clear_chat_running_if_current(&runs, session, &owner).await;
                guard.disarm();
                let owner = if matches!(case, "woken" | "woken-again" | "woken-wait") {
                    // The original restart settled while waiting for the model.
                    // Its later executor is the one that actually crashed.
                    settle_chat_run_control(&db, &owner.run_instance_id).await.unwrap();
                    let next = Arc::new(crate::ChatRunControl::pending());
                    bind_thin_restart(&db, &next, session, "root", &job, rev).await.unwrap();
                    next
                } else {
                    owner
                };
                // The cross-process test covers the real exit. Exercise each
                // fence between death and adoption with an isolated database.
                let interrupt = |owner: Arc<crate::ChatRunControl>| {
                    let db = db.clone();
                    async move {
                        sqlx::query("UPDATE chat_run_controls SET created_process_instance='2147483647:fixture' WHERE run_instance_id=?")
                            .bind(&owner.run_instance_id).execute(&db).await.unwrap();
                        crate::agent::thin_restart::capture_restart_interruptions(&db)
                            .await
                            .unwrap();
                        crate::agent::objective::ObjectiveStore::new(db.clone())
                            .reconcile_stale_chat_run_controls(
                                &crate::agent::objective::current_process_instance(),
                            )
                            .await
                            .unwrap();
                    }
                };
                if case == "woken-again" {
                    sqlx::query("INSERT INTO model_availability_waits(session_id,reason,resume_at_ms,updated_at) VALUES (?,'wait',0,2)")
                        .bind(session).execute(&db).await.unwrap();
                }
                interrupt(owner).await;
                if case == "woken-again" {
                    assert!(get(Arc::new(crate::ChatRunControl::pending()))
                        .await.unwrap().is_none());
                    let last = Arc::new(crate::ChatRunControl::pending());
                    bind_thin_restart(&db, &last, session, "root", &job, rev).await.unwrap();
                    crate::agent::usage_windows::model_wait::clear(&db, session)
                        .await.unwrap();
                    interrupt(last).await;
                }
                if matches!(case, "spent" | "system") && round == 0 {
                    continue;
                }
                match case {
                    "sent-stale" => {
                        sqlx::query("UPDATE chat_turn_state SET status='active'").execute(&db).await.unwrap();
                        sqlx::query("UPDATE thin_session_state SET state='waiting_wake',wake_source='model-availability'")
                            .execute(&db).await.unwrap();
                    }
                    "system" => {
                        sqlx::query("UPDATE objectives SET status='waiting_system'")
                            .execute(&db)
                            .await
                            .unwrap();
                    }
                    "wait" | "woken-wait" => {
                        sqlx::query("INSERT INTO model_availability_waits(session_id,reason,resume_at_ms,updated_at) VALUES (?,'wait',9999999999999,2)")
                            .bind(session).execute(&db).await.unwrap();
                    }
                    "stop" => {
                        crate::agent::objective::ObjectiveStore::new(db.clone())
                            .request_chat_session_cancel(session)
                            .await
                            .unwrap();
                    }
                    "newer" | "answer" => {
                        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('later',?,?,'Later',3)")
                            .bind(session).bind(if case=="newer" {"user"}else{"assistant"}).execute(&db).await.unwrap();
                    }
                    "revision" => {
                        sqlx::query("UPDATE objectives SET revision=revision+1")
                            .execute(&db)
                            .await
                            .unwrap();
                    }
                    _ => {}
                }
            }
            for _ in 0..3 {
                assert!(
                    get(Arc::new(crate::ChatRunControl::pending()))
                        .await
                        .unwrap()
                        .is_none(),
                    "{case}"
                );
                assert!(runs.lock().await.is_empty());
            }
            let counts: (i64, i64, i64) = sqlx::query_as(
                "SELECT
                 (SELECT COUNT(*) FROM thin_restart_claims),
                 (SELECT COUNT(*) FROM chat_run_controls WHERE status='active'),
                 (SELECT COUNT(*) FROM chat_turn_state WHERE completed_at IS NOT NULL)",
            )
            .fetch_one(&db)
            .await
            .unwrap();
            assert_eq!(
                counts,
                (1, 0, i64::from(matches!(case, "spent" | "sent" | "sent-stale" | "woken" | "woken-again" | "system"))),
                "{case}"
            );
            if matches!(case, "spent" | "sent" | "sent-stale" | "woken" | "woken-again" | "system") {
                assert!(
                    matches!(crate::agent::turn_view::read(&db,session).await.unwrap(),
                    crate::agent::turn_view::TurnView::Ended {reason} if !reason.is_empty()),
                    "{case}"
                );
            }
        }
    }

    #[tokio::test]
    async fn dot048c_unconfirmed_script_stops_before_resume_can_claim_success_or_write_again() {
        for (case, recorded, stop) in [
            ("current", "old", true),
            ("unrelated", "other", false),
            ("read", "old", false),
            ("confirmed", "old", false),
        ] {
            let session = &format!("script-interruption-{case}");
            let (db, job, rev) = interrupted_session("sqlite::memory:", session).await;
            sqlx::query("UPDATE chat_run_controls SET objective_id=?,objective_revision=? WHERE run_instance_id='old'")
                .bind(&job).bind(rev).execute(&db).await.unwrap();
            sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('a',?,'assistant','',2)")
                .bind(session).execute(&db).await.unwrap();
            let mut metadata = serde_json::json!({
                "execution_started_at_ms": 2, "write_owner": {"run": recorded, "attempt":"1"}
            });
            if case != "read" {
                metadata["write_owner"]["action"] = "script".into();
                metadata["write_owner"]["cwd"] = "workspace".into();
            }
            sqlx::query("INSERT INTO tool_calls(id,message_id,tool_name,arguments,status,metadata,created_at)
                         VALUES ('call','a','bash','{}','pending',?,2)")
                .bind(metadata.to_string()).execute(&db).await.unwrap();
            if case == "confirmed" {
                sqlx::query("UPDATE tool_calls SET status='done',result='output' WHERE id='call'")
                    .execute(&db).await.unwrap();
            }
            crate::agent::thin_restart::reconcile_interrupted_tool_calls_on_startup(&db).await.unwrap();
            let runs = crate::ChatCancelMap::default();
            let owner = Arc::new(crate::ChatRunControl::pending());
            let (mut guard, key) = admit_thin_resume(
                &db, &runs, &AtomicBool::new(false), session, "root", Some((&job, rev)), owner.clone(),
            ).await.unwrap().unwrap();
            guard.attach_durable_db(db.clone());
            let admitted = prepare_restart_dispatch(&db, &mut guard, &key).await.unwrap();
            if admitted {
                release_rejected_restart(&db, &mut guard).await.unwrap();
            }
            assert_eq!(admitted, !stop, "unexpected model dispatch for {case}");
            if stop {
                let stopped: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM chat_turn_state t JOIN thin_session_state s USING(session_id)
                     WHERE t.root_turn_id='root' AND t.completed_at IS NOT NULL AND s.state='ended'
                       AND t.terminal_reason='tool_result_unknown' AND t.visible_final_message_id IS NULL
                       AND NOT EXISTS (SELECT 1 FROM chat_run_controls WHERE status='active')
                       AND NOT EXISTS (SELECT 1 FROM messages WHERE content LIKE '%已自动继续%'))",
                ).fetch_one(&db).await.unwrap();
                assert!(stopped);
                assert_eq!(crate::session_executor_alive(session), Some(false));
            }
        }
    }

    #[tokio::test]
    async fn startup_reconciliation_does_not_announce_an_unstarted_resume() {
        for resume in [true, false] {
            let session = if resume {
                "actual-startup"
            } else {
                "aborted-startup"
            };
            let (db, job, rev) = interrupted_session("sqlite::memory:", session).await;
            sqlx::query("INSERT INTO messages(id,session_id,role,content,completion_state,created_at)
                         VALUES ('notice',?,'user','internal','gate_warning',1)")
                .bind(session).execute(&db).await.unwrap();
            sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('a',?,'assistant','',2)")
                .bind(session).execute(&db).await.unwrap();
            sqlx::query("INSERT INTO tool_calls(id,message_id,tool_name,arguments,status,created_at) VALUES ('call','a','read_file','{}','pending',2)")
                .execute(&db).await.unwrap();
            assert_eq!(
                crate::agent::thin_restart::reconcile_interrupted_tool_calls_on_startup(&db)
                    .await
                    .unwrap(),
                1
            );
            let before: (String, String) = sqlx::query_as(
                "SELECT id,content FROM messages WHERE completion_state='turn_notice'",
            )
            .fetch_one(&db)
            .await
            .unwrap();
            assert!(
                before.1.contains("read_file")
                    && before.1.contains("结果未知")
                    && !before.1.contains("已自动继续"),
                "startup announced an unstarted resume"
            );
            let runs = crate::ChatCancelMap::default();
            let owner = Arc::new(crate::ChatRunControl::pending());
            let (mut guard, key) = admit_thin_resume(
                &db,
                &runs,
                &AtomicBool::new(false),
                session,
                "root",
                Some((&job, rev)),
                owner.clone(),
            )
            .await
            .unwrap()
            .unwrap();
            guard.attach_durable_db(db.clone());
            let mut history = crate::storage::load_agent_history(&db, session)
                .await
                .unwrap();
            assert!(prepare_restart_dispatch(&db, &mut guard, &key)
                .await
                .unwrap());
            if !resume {
                clear_chat_running_if_current(&runs, session, &owner).await;
            }
            assert_eq!(
                finish_restart_setup(&db, &mut guard, &key, 2, &mut history)
                    .await
                    .unwrap(),
                resume
            );
            let notices: Vec<(String, String)> = sqlx::query_as(
                "SELECT id,content FROM messages WHERE completion_state='turn_notice'",
            )
            .fetch_all(&db)
            .await
            .unwrap();
            assert_eq!(
                notices,
                vec![(
                    before.0,
                    if resume {
                        interrupt_notice_text(Some("read_file"))
                    } else {
                        before.1
                    }
                )]
            );
            clear_chat_running_if_current(&runs, session, &owner).await;
            guard.disarm();
        }
    }

    #[tokio::test]
    async fn losing_local_ownership_or_stopping_cannot_dispatch() {
        let mut lost = Vec::new();
        for session in [
            "internal-stop",
            "slot-gone",
            "durable-stop",
            "lost-during-setup",
            "granted",
        ] {
            let (db, job, rev) = interrupted_session("sqlite::memory:", session).await;
            sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('call',?,'assistant','',2)")
                .bind(session).execute(&db).await.unwrap();
            sqlx::query(
                "INSERT INTO tool_calls(id,message_id,tool_name,arguments,status,created_at)
                VALUES ('tool','call','bash','{}','pending',2)",
            )
            .execute(&db)
            .await
            .unwrap();
            let runs = crate::ChatCancelMap::default();
            let owner = Arc::new(crate::ChatRunControl::pending());
            let (mut guard, key) = admit_thin_resume(
                &db,
                &runs,
                &AtomicBool::new(false),
                session,
                "root",
                Some((&job, rev)),
                owner.clone(),
            )
            .await
            .unwrap()
            .unwrap();
            guard.attach_durable_db(db.clone());
            assert_eq!(key, "tool:tool");
            let mut history = crate::storage::load_agent_history(&db, session)
                .await
                .unwrap();
            if session == "granted" || session == "lost-during-setup" {
                assert!(prepare_restart_dispatch(&db, &mut guard, &key)
                    .await
                    .unwrap());
                if session == "lost-during-setup" {
                    clear_chat_running_if_current(&runs, session, &owner).await;
                }
                if session == "granted" {
                    sqlx::query("INSERT INTO tool_calls(id,message_id,tool_name,arguments,status,created_at,metadata) VALUES ('other','call','newer_tool','{}','pending',3,json_object('write_owner',json_object('run','other-run')))")
                        .execute(&db).await.unwrap();
                }
                let accepted = finish_restart_setup(&db, &mut guard, &key, 2, &mut history)
                    .await
                    .unwrap();
                let notices: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM messages WHERE content LIKE '%已自动继续%'",
                )
                .fetch_one(&db)
                .await
                .unwrap();
                let prompts = history
                    .iter()
                    .filter(|m| m.completion_state.as_deref() == Some("thin_resume"))
                    .count();
                assert_eq!(accepted, session == "granted");
                assert_eq!(
                    (notices, prompts),
                    (accepted as i64, accepted as usize),
                    "{session}"
                );
                if accepted {
                    let untouched: String =
                        sqlx::query_scalar("SELECT status FROM tool_calls WHERE id='other'")
                            .fetch_one(&db)
                            .await
                            .unwrap();
                    assert_eq!(untouched, "pending", "resume touched another invocation");
                    assert!(
                        history.last().unwrap().content.contains("bash")
                            && !history.last().unwrap().content.contains("newer_tool")
                    );
                    assert!(!persist_resume_interrupt_notice(&db, session, &key)
                        .await
                        .unwrap());
                    clear_chat_running_if_current(&runs, session, &owner).await;
                    guard.disarm();
                }
                assert!(!guard.armed);
                continue;
            }
            match session {
                "internal-stop" => assert!(crate::request_chat_run_stop_internal(
                    &owner.run_instance_id
                )),
                "slot-gone" => clear_chat_running_if_current(&runs, session, &owner).await,
                _ => {
                    crate::agent::objective::ObjectiveStore::new(db.clone())
                        .request_chat_session_cancel(session)
                        .await
                        .unwrap();
                }
            }
            let before: (String,Option<String>,Option<i64>)=sqlx::query_as(
                "SELECT status,terminal_reason,completed_at FROM chat_turn_state WHERE root_turn_id='root'")
                .fetch_one(&db).await.unwrap();
            if prepare_restart_dispatch(&db, &mut guard, &key)
                .await
                .unwrap()
            {
                lost.push(session);
            }
            assert!(!guard.armed);
            let after:(String,Option<String>,Option<i64>)=sqlx::query_as(
                "SELECT status,terminal_reason,completed_at FROM chat_turn_state WHERE root_turn_id='root'")
                .fetch_one(&db).await.unwrap();
            let (control, intent, tool, notices): (String, Option<String>, String, i64) =
                sqlx::query_as(
                    "SELECT
                (SELECT status FROM chat_run_controls WHERE run_instance_id=?),
                (SELECT status FROM chat_session_cancel_intents LIMIT 1),
                (SELECT status FROM tool_calls WHERE id='tool'),
                (SELECT count(*) FROM messages WHERE content LIKE '%已自动继续%')",
                )
                .bind(&owner.run_instance_id)
                .fetch_one(&db)
                .await
                .unwrap();
            assert!(!history
                .iter()
                .any(|m| m.completion_state.as_deref() == Some("thin_resume")));
            if (session != "durable-stop" && after != before)
                || (session == "durable-stop"
                    && (intent.as_deref() != Some("settled")
                        || !after
                            .1
                            .as_deref()
                            .is_some_and(|r| r.starts_with("cancelled"))))
                || (session != "durable-stop" && (intent.is_some() || tool != "pending"))
                || notices > 0
                || !runs.lock().await.is_empty()
                || control == "active"
            {
                lost.push(session);
            }
        }
        assert!(
            lost.is_empty(),
            "rejected restart changed the turn or leaked ownership: {lost:?}"
        );
    }

    #[tokio::test]
    async fn stopped_after_scan_cannot_claim_the_interrupted_turn() {
        let session = "restart-stop-after-scan";
        let (db, job, revision) = interrupted_session("sqlite::memory:", session).await;
        let eligible = crate::agent::thin_restart::running_interrupted_by_restart(
            &db,
            Utc::now().timestamp_millis(),
            |_| false,
        )
        .await
        .unwrap();
        assert_eq!(eligible, [session]);

        // The stop fence has committed, but settlement has not reached the objective yet.
        crate::agent::objective::ObjectiveStore::new(db.clone())
            .request_chat_session_cancel(session)
            .await
            .unwrap();
        let runs = crate::ChatCancelMap::default();
        let reserved = AtomicBool::new(false);
        let admitted = admit_thin_resume(
            &db,
            &runs,
            &reserved,
            session,
            "root",
            Some((&job, revision)),
            Arc::new(crate::ChatRunControl::pending()),
        )
        .await
        .unwrap();
        assert!(
            admitted.is_none(),
            "the durable stop was bypassed after scanning"
        );
        assert!(runs.lock().await.is_empty());
        let counts: (i64, i64) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM thin_restart_claims),
                    (SELECT COUNT(*) FROM chat_run_controls WHERE run_instance_id<>'old')",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(counts, (0, 0));
    }

    // A startup scan is one-shot. No second invocation or database reopen
    // should be needed after a transient reservation or a competing local slot.
    async fn deferred_startup(case: &str) {
        use crate::agent::thin_restart::ResumeOrigin;
        use std::time::Duration;
        let session = format!("deferred-restart-{case}");
        let (db, job, rev) = interrupted_session("sqlite::memory:", &session).await;
        let runs = crate::ChatCancelMap::default();
        let reserved = AtomicBool::new(case == "update");
        let owner = Arc::new(crate::ChatRunControl::pending());
        if case == "busy" {
            admit_chat_run(&runs, &reserved, &session, owner.clone())
                .await
                .unwrap();
        }
        let pending = ResumeOrigin::Startup
            .candidates(&db, Utc::now().timestamp_millis(), |s| {
                crate::session_executor_alive(s) != Some(false)
            })
            .await
            .unwrap();
        assert_eq!(
            pending,
            [session.as_str()],
            "startup forgot an occupied session"
        );
        if case != "busy" && case != "update" {
            admit_chat_run(&runs, &reserved, &session, owner.clone())
                .await
                .unwrap();
        }

        let next = Arc::new(crate::ChatRunControl::pending());
        let attempt = admit_scheduled_resume(
            &db,
            &runs,
            &reserved,
            &session,
            "root",
            Some((&job, rev)),
            next.clone(),
        );
        tokio::pin!(attempt);
        assert!(
            tokio::time::timeout(Duration::from_millis(25), &mut attempt)
                .await
                .is_err(),
            "startup returned while the original slot was unavailable"
        );
        if case == "update" {
            reserved.store(false, Ordering::SeqCst);
        } else {
            assert!(Arc::ptr_eq(&runs.lock().await[&session], &owner));
            match case {
                "stop" => {
                    crate::agent::objective::ObjectiveStore::new(db.clone())
                        .request_chat_session_cancel(&session)
                        .await
                        .unwrap();
                }
                "later" | "answer" => {
                    sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('later',?,?,'Later',0)")
                        .bind(&session).bind(if case == "later" { "user" } else { "assistant" }).execute(&db).await.unwrap();
                }
                "revision" => {
                    sqlx::query("UPDATE objectives SET revision=revision+1 WHERE id=?")
                        .bind(&job)
                        .execute(&db)
                        .await
                        .unwrap();
                }
                "ended" => {
                    crate::agent::thin_state::save(
                        &db,
                        &session,
                        &crate::agent::thin_state::ThinState::ended("cancelled", "synthetic"),
                    )
                    .await
                    .unwrap();
                }
                "model-wait" => {
                    sqlx::query("INSERT INTO model_availability_waits(session_id,reason,resume_at_ms,updated_at) VALUES (?,'wait',9999999999999,2)")
                        .bind(&session).execute(&db).await.unwrap();
                }
                "next-turn" => {
                    sqlx::query("INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at)
                        VALUES ('later',?,'running','running',0,0)")
                        .bind(&session).execute(&db).await.unwrap();
                }
                "cancel" => owner.cancel.store(true, Ordering::SeqCst),
                "busy" | "race" | "replace" | "late-answer" => {}
                _ => unreachable!(),
            }
            clear_chat_running_if_current(&runs, &session, &owner).await;
        }
        let other = Arc::new(crate::ChatRunControl::pending());
        if case == "replace" {
            admit_chat_run(&runs, &reserved, &session, other.clone())
                .await
                .unwrap();
        }
        let result = tokio::time::timeout(Duration::from_secs(5), &mut attempt)
            .await
            .expect("original startup did not wake")
            .unwrap();
        if case == "replace" {
            assert!(Arc::ptr_eq(&runs.lock().await[&session], &other));
            clear_chat_running_if_current(&runs, &session, &other).await;
        }
        let expected = matches!(case, "busy" | "update" | "race" | "late-answer");
        assert_eq!(result.is_some(), expected, "{case}");
        if let Some((mut guard, key)) = result {
            assert_eq!(key, "turn:root");
            if case == "late-answer" {
                sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('answer',?,'assistant','Done',0)")
                    .bind(&session).execute(&db).await.unwrap();
            }
            assert_eq!(
                start_restart_dispatch(&db, &session, &key, &next)
                    .await
                    .unwrap(),
                case != "late-answer"
            );
            assert!(!start_restart_dispatch(&db, &session, &key, &next)
                .await
                .unwrap());
            clear_chat_running_if_current(&runs, &session, &next).await;
            guard.disarm();
        }
        assert!(runs.lock().await.is_empty());
        let registered: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM chat_run_controls WHERE run_instance_id<>'old'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(registered, i64::from(expected));
    }

    #[tokio::test]
    async fn deferred_startup_waits_for_busy_slot() {
        deferred_startup("busy").await;
    }

    #[tokio::test]
    async fn deferred_startup_waits_for_update() {
        deferred_startup("update").await;
    }

    #[tokio::test]
    async fn deferred_startup_lost_admission_race() {
        deferred_startup("race").await;
    }

    #[tokio::test]
    async fn deferred_startup_does_not_revive_stale_work() {
        for case in [
            "stop",
            "cancel",
            "later",
            "answer",
            "revision",
            "replace",
            "model-wait",
            "next-turn",
            "late-answer",
        ] {
            deferred_startup(case).await;
        }
    }

    #[tokio::test]
    async fn deferred_startup_keeps_an_ended_session_closed() {
        deferred_startup("ended").await;
    }

    #[tokio::test]
    async fn restart_clock_previous_reply_cannot_hide_an_interrupted_turn() {
        let session = "previous-reply";
        let (db, _, _) = interrupted_session("sqlite::memory:", session).await;
        sqlx::query(
            "INSERT INTO messages(id,session_id,role,content,created_at,seq)
                     VALUES ('earlier',?,'assistant','Previous answer',100,0)",
        )
        .bind(session)
        .execute(&db)
        .await
        .unwrap();
        let pending = crate::agent::thin_restart::ResumeOrigin::Startup
            .candidates(&db, 200, |_| false)
            .await
            .unwrap();
        assert_eq!(pending, [session]);
    }

    async fn check_denied_restart(current: bool) {
        let session = if current {
            "denied-current"
        } else {
            "denied-previous"
        };
        let (db, job, rev) = interrupted_session("sqlite::memory:", session).await;
        let denied_job = if current {
            job.clone()
        } else {
            use crate::agent::objective::*;
            ObjectiveStore::new(db.clone())
                .create(CreateObjective {
                    id: Uuid::new_v4().to_string(),
                    kind: ObjectiveKind::LocalMutation,
                    session_id: Some(session.to_string()),
                    root_turn_id: Some("other".into()),
                    domain: RecoveryDomain::Chat,
                    requested_acceptance: "validated_change".into(),
                    created_surface: "permission-test".into(),
                })
                .await
                .unwrap()
                .id
        };
        sqlx::query("INSERT INTO objective_bindings(id,objective_id,domain,resource_kind,resource_id,
                     resource_generation,identity_digest,created_at,updated_at)
                     VALUES ('denied-binding',?,'chat','chat_root_turn','denied-fixture',1,'synthetic',1,1)")
            .bind(&denied_job).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO permission_intents(intent_id,objective_id,objective_revision,binding_id,
            resource_generation,session_id,provider_tool_call_id,tool_name,prompt_args_json,action_signature,
            prompt_generation,status,failure_code,expires_at,decided_at,created_process_instance,created_at,updated_at)
            VALUES ('denied',?,?,'denied-binding',1,?,'test-call','bash','{}',?,1,'denied',
                    'permission_denied_by_user',300,101,?,?,101)")
            .bind(&denied_job).bind(rev).bind(session).bind("a".repeat(64))
            .bind(if current { "2147483647:unknown-process-start" } else { "other-process" })
            .bind(if current { 0_i64 } else { 100_i64 }).execute(&db).await.unwrap();
        let control = crate::ChatRunControl::pending();
        let result = claim_and_register_restart(&db, session, "root", (&job, rev), &control)
            .await
            .unwrap();
        assert_eq!(
            result.is_some(),
            !current,
            "permission must follow the original task"
        );
    }

    #[tokio::test]
    async fn restart_clock_denial_survives_rollback() {
        check_denied_restart(true).await;
    }

    #[tokio::test]
    async fn restart_clock_other_tasks_denial_is_unrelated() {
        check_denied_restart(false).await;
    }

    #[tokio::test]
    async fn restart_clock_queued_user_precedes_system_wake() {
        let session = "queued-user";
        let (db, job, rev) = interrupted_session("sqlite::memory:", session).await;
        crate::commands::queued_delivery::ensure_schema(&db)
            .await
            .unwrap();
        sqlx::raw_sql("CREATE TABLE IF NOT EXISTS thin_system_wake_roots(root_turn_id TEXT PRIMARY KEY);
                       INSERT INTO thin_system_wake_roots VALUES ('root');
                       INSERT INTO queued_dispatch_messages(id,session_id,content,root_turn_id,status,created_at,updated_at)
                       VALUES ('queued','queued-user','next','next','queued',0,0);")
            .execute(&db).await.unwrap();
        let control = crate::ChatRunControl::pending();
        assert!(
            claim_and_register_restart(&db, session, "root", (&job, rev), &control)
                .await
                .unwrap()
                .is_none()
        );
    }

    async fn refused_then_restarted(session: &str, busy: bool) {
        let temp = tempfile::tempdir().unwrap();
        let url = format!(
            "sqlite:{}?mode=rwc",
            temp.path().join("restart.db").display()
        );
        let (db, job, revision) = interrupted_session(&url, session).await;
        let runs = crate::ChatCancelMap::default();
        let reserved = AtomicBool::new(!busy);
        let control = || Arc::new(crate::ChatRunControl::pending());
        let other = control();
        if busy {
            admit_chat_run(&runs, &reserved, session, other.clone())
                .await
                .unwrap();
        }
        let first = admit_thin_resume(
            &db,
            &runs,
            &reserved,
            session,
            "root",
            Some((&job, revision)),
            control(),
        )
        .await
        .unwrap();
        assert!(first.is_none());
        if busy {
            assert!(Arc::ptr_eq(&runs.lock().await[session], &other));
            clear_chat_running_if_current(&runs, session, &other).await;
        }
        assert!(runs.lock().await.is_empty());
        crate::storage::db::close_and_release_files(db).await;
        let db = crate::storage::db::connect(&url).await.unwrap();
        let reserved = AtomicBool::new(false);
        let next = control();
        let (mut guard, key) = admit_thin_resume(
            &db,
            &runs,
            &reserved,
            session,
            "root",
            Some((&job, revision)),
            next.clone(),
        )
        .await
        .unwrap()
        .expect("refused admission consumed the restart claim");
        assert_eq!(key, "turn:root");
        clear_chat_running_if_current(&runs, session, &next).await;
        guard.disarm();
        assert!(admit_thin_resume(
            &db,
            &runs,
            &reserved,
            session,
            "root",
            Some((&job, revision)),
            control()
        )
        .await
        .unwrap()
        .is_none());
        assert!(runs.lock().await.is_empty());
        assert_eq!(crate::session_executor_alive(session), Some(false));
        crate::storage::db::close_and_release_files(db).await;
    }

    #[tokio::test]
    async fn update_reservation_does_not_consume_restart_claim() {
        refused_then_restarted("restart-update-reserved", false).await;
    }

    #[tokio::test]
    async fn racing_owner_does_not_consume_restart_claim() {
        refused_then_restarted("restart-owner-race", true).await;
    }

    #[tokio::test]
    async fn failed_claim_releases_local_slot_without_stealing_model_resume() {
        let db = crate::storage::db::connect("sqlite::memory:")
            .await
            .unwrap();
        db.close().await;
        let session = "restart-failed-claim";
        let runs = crate::ChatCancelMap::default();
        let reserved = AtomicBool::new(false);
        let control = || Arc::new(crate::ChatRunControl::pending());
        assert!(admit_thin_resume(
            &db,
            &runs,
            &reserved,
            session,
            "root",
            Some(("missing", 1)),
            control()
        )
        .await
        .is_err());
        assert!(runs.lock().await.is_empty());
        assert_eq!(crate::session_executor_alive(session), Some(false));

        let current = control();
        let (mut guard, key) = admit_thin_resume(
            &db,
            &runs,
            &reserved,
            session,
            "root",
            None,
            current.clone(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(key, "model:root");
        clear_chat_running_if_current(&runs, session, &current).await;
        guard.disarm();
    }
}

pub(crate) async fn bind_thin_restart(
    db: &sqlx::SqlitePool,
    control: &crate::ChatRunControl,
    session: &str,
    root: &str,
    objective_id: &str,
    revision: i64,
) -> Result<Option<crate::agent::objective::ObjectiveSnapshot>, AppError> {
    register_chat_run_control(db, control, session).await?;
    bind_chat_run_root(db, &control.run_instance_id, session, root).await?;
    bind_chat_run_objective(db, &control.run_instance_id, session, root, objective_id, revision).await
}

/// 阶段 2 P0/R2：应用启动或心跳发现 thin 会话停在 `running` 且没有活着的回合
/// 执行者时，从这里真正续跑。
///
/// 复用持久化的根回合（不插入合成的用户消息、不新建第二个根回合），并在历史里
/// 追加阶段 1 R3 的中断提示，让模型先确认现场再继续。结算仍走 thin 唯一结算入口，
/// 所以续跑后的回合可以把会话结到 `ended`/`waiting_*`。
pub(crate) async fn resume_thin_running_session(
    app: AppHandle,
    session_id: String,
    origin: crate::agent::thin_restart::ResumeOrigin,
) -> Result<(), AppError> {
    let db = app.state::<AppState>().db.read().await.clone();
    let state = app.state::<AppState>();
    let run_control = Arc::new(crate::ChatRunControl::pending());
    let cancel_flag = run_control.cancel.clone();
    let model_resume = origin == crate::agent::thin_restart::ResumeOrigin::ModelAvailability;
    let (mut running_guard, resume_key, root_turn_id, objective_id, objective_revision, interrupt_at, original_content) =
    if model_resume {
        let Some((guard, wake, content)) = admit_due_wake(
            &db, &state.chat_cancels, &state.update_restart_reserved, &session_id, run_control.clone(),
        ).await? else {
            return Ok(());
        };
        let key = format!("model:{}", wake.root_turn_id);
        (guard, key, wake.root_turn_id, wake.objective_id, wake.revision, wake.turn_updated, content)
    } else {
        if !crate::agent::thin::is_thin(&db, &session_id).await {
            return Ok(());
        }
        let thin = crate::agent::thin_state::load(&db, &session_id)
            .await.map_err(|error| AppError::Other(error.to_string()))?
            .unwrap_or_else(crate::agent::thin_state::ThinState::running);
        let eligible = origin
            .candidates(&db, Utc::now().timestamp_millis(), |id| {
                crate::session_executor_alive(id) != Some(false)
            })
            .await?;
        if !eligible.contains(&session_id) {
            return Ok(());
        }
        let resumable: Option<(String, String, i64, i64)> = sqlx::query_as(
            "SELECT turn.root_turn_id, objective.id, objective.revision, turn.updated_at
             FROM chat_turn_state turn
             JOIN objectives objective ON objective.id=turn.objective_id
             JOIN thin_restart_interruptions interruption
               ON interruption.root_turn_id=turn.root_turn_id AND interruption.session_id=turn.session_id
             WHERE turn.session_id=? AND turn.completed_at IS NULL AND turn.terminal_reason IS NULL
               AND objective.status IN ('active','waiting_system')
             ORDER BY turn.updated_at DESC LIMIT 1",
        )
        .bind(&session_id)
        .fetch_optional(&db)
        .await?;
        let Some((root_turn_id, objective_id, objective_revision, last_progress_at)) = resumable else {
            // No exact interrupted root to resume. Leave the conversation unchanged.
            return Ok(());
        };
        let original_content: Option<String> = sqlx::query_scalar(
            "SELECT content FROM messages WHERE id=? AND session_id=? AND role='user'",
        )
        .bind(&root_turn_id)
        .bind(&session_id)
        .fetch_optional(&db)
        .await?;
        let original_content = original_content.unwrap_or_default();

        let Some((running_guard, resume_key)) = admit_scheduled_resume(
            &db,
            &state.chat_cancels,
            &state.update_restart_reserved,
            &session_id,
            &root_turn_id,
            Some((objective_id.as_str(), objective_revision)),
            run_control.clone(),
        )
        .await?
        else {
            return Ok(());
        };
        let interrupt_at = if last_progress_at > 0 {
            last_progress_at
        } else {
            thin.updated_at
        };
        (running_guard, resume_key, root_turn_id, objective_id, objective_revision, interrupt_at, original_content)
    };
    running_guard.attach_durable_db(db.clone());
    #[cfg(not(test))]
    running_guard.attach_event_app(app.clone());
    let cancellation = if model_resume {
        bind_thin_restart(
            &db, &run_control, &session_id, &root_turn_id, &objective_id, objective_revision,
        ).await?
    } else {
        consume_requested_chat_cancel(&db, &run_control.run_instance_id).await?
    };
    if let Some(cancelled) = cancellation {
        run_control.cancel.store(true, Ordering::SeqCst);
        project_chat_objective(
            &db,
            &app,
            &format!("stream:{session_id}"),
            &root_turn_id,
            &cancelled,
        )
        .await?;
        clear_chat_running_if_current(&state.chat_cancels, &session_id, &run_control).await;
        emit_chat_turn_settled(
            &app,
            &format!("stream:{session_id}"),
            &run_control,
            Some(&root_turn_id),
            Some(&cancelled.id),
            chat_settlement_status(&cancelled),
        );
        running_guard.disarm();
        return Ok(());
    }

    let settings_snapshot = state.settings.read().await.clone();
    let settings_state = state.settings.clone();
    let pending_permissions = state.pending_permissions.clone();
    let chat_cancels = state.chat_cancels.clone();
    let interjections = state.interjections.clone();
    let tracked_run_control = run_control.clone();
    drop(state);
    let mcp_manager = Arc::clone(&*app.state::<Arc<McpManager>>());

    let session = sqlx::query_as::<_, crate::storage::Session>("SELECT * FROM sessions WHERE id=?")
        .bind(&session_id)
        .fetch_one(&db)
        .await?;
    let mut history = crate::storage::load_agent_history(&db, &session_id).await?;
    let requires_vision = history.iter().any(|message| {
        !crate::agent::attachments::extract_openai_parts(&message.content).is_empty()
    });
    // M155 R1：续跑与正常回合共用同一个路由入口，不再自己拼一套。
    let (route_plan, _) = match resolve_turn_route_with_history(
        &settings_snapshot,
        session.endpoint_id.as_deref(),
        &session.model_id,
        &session.model_policy,
        requires_vision,
        &history,
    )
    .await
    {
        Ok(route) => (route.plan, route.excluded),
        Err(error) => {
            // M155 R2：这一回合已经准入（`running` + `working`），随后在**模型调用
            // 之前**就失败（路由不可解析、额度、凭据）。过去这里直接 `?` 返回，
            // 只留一行日志：thin_session_state 永远 running、chat_turn_state 永远
            // working、零模型调用，用户的下一条消息被排在一个死回合后面。
            // 现在原子结算成可解释的等待，完整原因写进会话与日志。
            if !model_resume && !retain_restart(&db, &mut running_guard, &resume_key, "preparing").await? {
                return Ok(());
            }
            let reason = error.to_string();
            if let Err(settle_error) = running_guard.settle_now(Some(&reason)).await {
                tracing::error!(
                    session = %session_id,
                    %settle_error,
                    reason = %reason,
                    "failed to settle resumed turn after route resolution failed"
                );
            }
            tracing::warn!(
                session = %session_id,
                reason = %reason,
                "thin restart: route resolution failed; turn settled as a wait"
            );
            return Err(error);
        }
    };
    let primary_route = route_plan
        .candidates()
        .first()
        .ok_or_else(|| AppError::Other("thin restart has no model route".into()))?
        .clone();
    let Some(contract) = thin_resume_contract(
        &db, &session_id, &root_turn_id, &original_content, &mut history,
        crate::agent::TurnCapability::Deliver,
    )
    .await?
    else {
        release_rejected_restart(&db, &mut running_guard).await?;
        return Ok(());
    };
    // Workspace setup can already write files. Consume the durable authorization
    // before doing that work, not after the first model or tool response.
    if !model_resume && !prepare_restart_dispatch(&db, &mut running_guard, &resume_key).await? {
        return Ok(());
    }
    let turn = turn_directory::Turn { session: &session_id, root: &root_turn_id, objective: &objective_id };
    let effective_cwd = match turn.resolve_chat_execution_cwd(
        || &app, &db, &session.cwd, contract.capability,
        matches!(session.kind.as_str(), "project_pm" | "project_pm_archived"),
        turn_directory::Entry::Resume,
    )
    .await
    {
        Ok(cwd) => cwd,
        Err(error) => {
            // M151 R10: workspace preparation is the last fallible step before
            // the model is called. A failure here used to unwind through `?`,
            // leaving chat_turn_state at `working` with zero model calls — the
            // session then showed "working" forever. Settle the admitted turn
            // atomically, with a human reason, before surfacing the error.
            if !model_resume && !retain_restart(&db, &mut running_guard, &resume_key, "started").await? {
                return Ok(());
            }
            let reason = setup_failure_reason(&error);
            if let Err(settle_error) = running_guard.settle_now(Some(&reason)).await {
                tracing::error!(
                    session = %session_id,
                    %settle_error,
                    "failed to settle admitted chat setup after workspace preparation failed"
                );
            }
            return Err(error);
        }
    };

    // An old success must not reach a model if the file was removed or
    // changed while the process or the provider was unavailable.
    let Some(outputs) = crate::agent::thin_restart::restart_file_proofs(
        &db, &session_id, &root_turn_id, &running_guard.control.run_instance_id, &effective_cwd,
    ).await? else {
        let mut tx = crate::storage::db::begin_write(&db).await?;
        let current = if model_resume {
            // Model waits have no restart claim. Retire only the due wait
            // still owned by this exact active run, never a later turn.
            sqlx::query(
                "DELETE FROM model_availability_waits WHERE session_id=?1
                   AND (resume_at_ms IS NULL OR resume_at_ms<=?2)
                   AND EXISTS (SELECT 1 FROM chat_run_controls r
                     JOIN chat_turn_state t USING(session_id,root_turn_id,objective_id)
                     JOIN objectives o ON o.id=t.objective_id
                     WHERE r.session_id=?1 AND r.root_turn_id=?3 AND r.run_instance_id=?4
                       AND r.status='active' AND r.cancel_requested_at IS NULL AND r.settled_at IS NULL
                       AND o.revision=r.objective_revision AND o.status IN ('active','waiting_system')
                       AND t.completed_at IS NULL AND t.terminal_reason IS NULL
                       AND NOT EXISTS (SELECT 1 FROM chat_turn_state n WHERE n.session_id=?1 AND n.rowid>t.rowid)
                       AND NOT EXISTS (SELECT 1 FROM chat_session_cancel_intents c
                                       WHERE c.session_id=?1 AND c.status='requested'))"
            ).bind(&session_id).bind(Utc::now().timestamp_millis()).bind(&root_turn_id)
             .bind(&running_guard.control.run_instance_id).execute(&mut *tx).await?.rows_affected() == 1
        } else {
            restart_matches(&mut tx, &session_id, &resume_key, &running_guard.control, "started").await?
        };
        if current && owns_restart(&session_id, &running_guard.control) {
            crate::agent::thin_state::stop_interrupted_restart(
                &db, tx, &session_id, &root_turn_id,
                "无法确认中断前写入的文件是否仍与原结果一致，已停止本轮执行，未重复写入。",
            ).await?;
        } else {
            tx.rollback().await?;
        }
        release_rejected_restart(&db, &mut running_guard).await?;
        return Ok(());
    };

    let mut history = match stage_chat_documents(
        history, &session.cwd, &effective_cwd, contract.capability,
        attachment_staging::Handoff {
            db: &db, turn, run: &running_guard.control.run_instance_id, entry: turn_directory::Entry::Resume,
            outputs: Some(&outputs),
        },
    ).await {
        Ok(history) => history,
        Err(error) => {
            if !model_resume && !retain_restart(&db, &mut running_guard, &resume_key, "started").await? {
                return Ok(());
            }
            running_guard.settle_now(Some(&setup_failure_reason(&error))).await?;
            return Err(error);
        }
    };
    if !model_resume && !finish_restart_setup(
        &db, &mut running_guard, &resume_key, interrupt_at, &mut history,
    ).await? {
        return Ok(());
    }
    let event_name = format!("stream:{session_id}");
    let app_for_run = app.clone();
    let db_for_run = db.clone();
    let session_for_run = session_id.clone();
    let session_for_error = session_id.clone();
    let interjections_cleanup = interjections.clone();
    let wake_owner = model_resume.then(|| (
        session_id.clone(), root_turn_id.clone(), running_guard.control.run_instance_id.clone(),
    ));
    let loop_result = supervise_chat_task(async move {
        let mut agent = AgentLoop::new_with_mode(
            app_for_run,
            db_for_run,
            session_for_run,
            primary_route.endpoint_name,
            primary_route.model_id,
            primary_route.base_url,
            String::new(),
            primary_route.api_style,
            effective_cwd,
            settings_state,
            pending_permissions,
            mcp_manager,
            Some(crate::agent::AgentExecutionContext {
                parent_session_id: None,
                task_id: None,
                knowledge_library_ids: Vec::new(),
                usage_surface: crate::agent::UsageSurface::Interactive,
                // A restart resume carries no new authorization: it continues
                // the persisted turn under exactly the authority it had.
                mutation_permit: None,
                force_context_compression: None,
            }),
            contract.mode,
        )
        .with_turn_capability(contract.capability)
        .with_turn_grants(contract.grants)
        .with_failover_plan(route_plan)
        .with_cancel(cancel_flag)
        .with_steer(interjections);
        let run = agent.run_for_chat(history);
        let result = match wake_owner {
            Some(owner) => crate::agent::thin_restart::MODEL_WAKE.scope(owner, run).await,
            None => run.await,
        };
        match result {
            Err(crate::agent::ChatRunError::Loop(codefactory_agent_loop::run::LoopError::Transport(e)))
                if model_resume && e.message().strip_prefix(codefactory_agent_loop::transport::NO_REPLAY)
                    == Some(crate::agent::model_transport::WAKE_RESPONSE_REJECTED) => Ok(None),
            other => other.map(Some),
        }
    })
    .await;

    let mut steer_stopped = false;
    let mut settled_objective = match loop_result {
        Ok(None) => {
            // Recheck ownership after rollback. A later wait or a user stop
            // belongs to its own handler and must survive this stale reply.
            let mut tx = crate::storage::db::begin_write(&db).await?;
            if owns_restart(&session_id, &tracked_run_control)
                && crate::agent::usage_windows::model_wait::claim_wake_response(
                    &mut tx, &session_id, &root_turn_id, &tracked_run_control.run_instance_id,
                    Utc::now().timestamp_millis(),
                ).await?
            {
                crate::agent::thin_state::stop_interrupted_restart(
                    &db, tx, &session_id, &root_turn_id,
                    "未能保存模型恢复状态，已停止本轮执行，没有执行本次工具调用。",
                ).await?;
            } else {
                tx.rollback().await?;
            }
            None
        }
        Ok(Some(outcome)) => Some(
            settle_chat_objective_from_outcome(
                &db,
                &app,
                &event_name,
                &objective_id,
                objective_revision,
                &root_turn_id,
                &outcome,
                None,
            )
            .await?,
        ),
        Err(failure) if failure.directory_conflict() => {
            turn.stop_dispatch(&db).await?;
            None
        }
        // A rejected steer also stops a resumed turn. Keep the committed
        // result and let the normal run-control cleanup emit TurnSettled.
        Err(failure) if failure.committed_steer_stop(&db, turn).await? => {
            steer_stopped = true;
            let current = crate::agent::objective::ObjectiveStore::new(db.clone())
                .get(&objective_id).await.map_err(|error| AppError::Other(error.to_string()))?;
            Some(current.ok_or_else(|| AppError::Other(format!("objective {objective_id} missing")))?)
        }
        Err(error_text) if crate::agent::failover::ModelUnavailable::parse(&error_text).is_some() => Some(
            settle_chat_objective_from_error(&db, &app, &event_name, &objective_id, objective_revision, &root_turn_id, false, &error_text, None).await?.0,
        ),
        Err(error_text) => {
            tracing::error!("thin restart agent loop error: {error_text}");
            // M154：过去这里写死常量 "agent loop error"，真实错误被丢掉，
            // 界面只剩「同一个技术失败连续 3 次: agent loop stopped: agent loop
            // error」，无法判断是不是历史形状被 provider 拒绝。保留首行细节。
            let stop_label = {
                let first = error_text
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .chars()
                    .take(160)
                    .collect::<String>();
                if first.trim().is_empty() {
                    "agent loop error".to_string()
                } else {
                    format!("agent loop error: {first}")
                }
            };
            let settled = crate::agent::thin_state::settle_outcome(
                &db,
                &session_id,
                &root_turn_id,
                false,
                false,
                "",
                &stop_label,
                None,
            )
            .await
            .map_err(|error| AppError::Other(error.to_string()))?;
            // M154：失败时关闭 objective，否则会话停在 running（幽灵回合）。
            crate::agent::thin_state::close_objective(&db, &objective_id, &settled)
                .await
                .map_err(|error| AppError::Other(error.to_string()))?;
            sqlx::query(
                "UPDATE chat_turn_state SET revision=revision+1, updated_at=? WHERE root_turn_id=?",
            )
            .bind(Utc::now().timestamp_millis())
            .bind(&root_turn_id)
            .execute(&db)
            .await?;
            None
        }
    };

    if let Some(cancelled) =
        settle_chat_run_control(&db, &tracked_run_control.run_instance_id).await?
    {
        settled_objective = Some(cancelled);
    }
    clear_chat_running_if_current(&chat_cancels, &session_id, &tracked_run_control).await;
    if let Some(event) = released_timeout_event(&db, &tracked_run_control.run_instance_id).await? {
        app.emit(&event_name, event).ok();
    } else if let Some(settled) = settled_objective.as_ref() {
        emit_chat_turn_settled(
            &app,
            &event_name,
            &tracked_run_control,
            Some(&root_turn_id),
            Some(&settled.id),
            chat_run_status(
                settled,
                steer_stopped,
                committed_chat_settlement_status(&db, &session_id, &root_turn_id, settled).await,
            ),
        );
    }
    crate::commands::interjections::drain_for_session(&interjections_cleanup, &session_for_error)
        .await;
    let reclaimed = crate::tools::browser_session::close_for_session(&session_for_error).await;
    if reclaimed > 0 {
        tracing::info!("thin restart reclaimed {reclaimed} browser session(s)");
    }
    running_guard.disarm();
    Ok(())
}

/// 阶段 1 R3 的中断提示，追加为一条 system 历史（不是用户消息、不落第二个根回合）。
/// 旧恢复路径与重启续跑共用这一份实现。
pub(crate) async fn push_thin_resume_prompt(
    db: &sqlx::SqlitePool,
    session_id: &str,
    key: &str,
    interrupted_at: i64,
    history: &mut Vec<crate::storage::Message>,
) -> Result<(), AppError> {
    let (message, _) = thin_resume_prompt(&mut *db.acquire().await?,session_id,key,interrupted_at).await?;
    // 阶段 2 P0/R2：重启后不可能再拿到真实结果的工具调用必须显式标成中断，
    // 而不是继续挂在 pending 上让界面显示“正在执行”。
    if let Err(error) = crate::agent::thin_restart::mark_interrupted_tool_calls(db, session_id).await
    {
        tracing::warn!(%error, session = %session_id, "thin restart: failed to mark interrupted tool calls");
    }
    history.push(message);
    Ok(())
}

async fn thin_resume_prompt(
    conn: &mut sqlx::SqliteConnection,
    session_id: &str,
    key: &str,
    interrupted_at: i64,
) -> Result<(crate::storage::Message, Option<String>), AppError> {
    let last: Option<(String, String, i64, String)> = sqlx::query_as(
        "SELECT tool.tool_name, tool.arguments, tool.created_at, tool.status FROM tool_calls tool JOIN messages message ON message.id=tool.message_id WHERE message.session_id=? AND (? IS NULL OR tool.id=?) ORDER BY tool.created_at DESC,tool.id DESC LIMIT 1",
    )
    .bind(session_id)
    .bind(key.strip_prefix("tool:"))
    .bind(key.strip_prefix("tool:"))
    .fetch_optional(conn)
    .await?;
    let name = last.as_ref().map(|row| row.0.clone());
    let (summary, at) = last
        .map(|(name, arguments, at, status)| {
            let arguments = arguments.chars().take(500).collect::<String>();
            if matches!(status.as_str(), "pending" | "approved") {
                (
                    format!("{name}: {arguments}（中断，结果未知）"),
                    at,
                )
            } else {
                (format!("{name}: {arguments}"), at)
            }
        })
        .unwrap_or_else(|| ("模型请求（结果未知）".into(), interrupted_at));
    Ok((thin_resume_message(key, session_id, at, &summary), name))
}

const RESUMED_SUFFIX: &str = "，系统已自动继续，不需要你再补一句。";

pub(crate) fn interrupted_step_text(tool: &str) -> String {
    format!("上一轮执行在 {tool} 这一步被应用重启中断（结果未知）。")
}

/// M170 R1：重启续跑时对话里那句人话说明。
///
/// 只描述「哪一步 + 结果未知 + 已自动继续」，**不复述工具原始参数**（命令、路径、
/// JSON 都不进对话），也不出现 `thin`/`objective`/`completion_state` 这类内部词汇。
pub(crate) fn interrupt_notice_text(tool_name: Option<&str>) -> String {
    match tool_name {
        Some(tool) => format!("{}{RESUMED_SUFFIX}", interrupted_step_text(tool).trim_end_matches('。')),
        None => "上一轮执行在模型回复阶段被应用重启中断（结果未知），系统已自动继续，不需要你再补一句。"
            .to_string(),
    }
}

/// M170 R1/R2：把「上一轮被中断」写成一条可见的系统消息，同一次中断只写一次。
///
/// `key` 是本次中断在续跑侧的稳定标识（重启续跑用 `thin-restart:<session>:<at>`）；
/// 同一 key 再次续跑不会追加第二行（`storage::persist_turn_notice_once` 的
/// marker 去重）。返回是否真的写下了这一行。
pub(crate) async fn persist_resume_interrupt_notice(
    db: &sqlx::SqlitePool,
    session_id: &str,
    key: &str,
) -> Result<bool, AppError> {
    let tool: Option<String> = sqlx::query_scalar(
        "SELECT tool.tool_name FROM tool_calls tool \
         JOIN messages message ON message.id=tool.message_id \
         WHERE message.session_id=? AND (? IS NULL OR tool.id=?) ORDER BY tool.created_at DESC LIMIT 1",
    )
    .bind(session_id)
    .bind(key.strip_prefix("tool:"))
    .bind(key.strip_prefix("tool:"))
    .fetch_optional(db)
    .await?;
    let content = interrupt_notice_text(tool.as_deref());
    let wrote = crate::storage::persist_turn_notice_once(
        db,
        session_id,
        &format!("resume-interrupt:{key}"),
        &content,
    )
    .await?;
    Ok(wrote)
}

/// M154：续跑提示必须是 `user` 角色，见 `m154_resume_message_is_a_user_turn`。
///
/// 历史末尾那条提示过去是 `system`：ChatGPT / Anthropic 两条 wire 路径对
/// `system` 都是「赋值」而不是「追加」（`agent/model_transport.rs` 里
/// `instructions = ...` / `system = ...`），一句几十字的续跑提示会把整段系统
/// 提示词（工具协议、完成门槛、objective 规则）整体覆盖；另有 provider 直接
/// 拒绝出现在对话中间或末尾的 system 消息。两种情况都会让续跑的第一轮请求
/// 在几秒内失败，且失败发生在任何 assistant 消息落库之前。
pub(crate) fn thin_resume_message(
    key: &str,
    session_id: &str,
    at: i64,
    summary: &str,
) -> crate::storage::Message {
    crate::storage::Message {
        seq: None,
        revision: 1,
        id: format!("thin-resume:{key}"),
        session_id: session_id.to_string(),
        role: "user".into(),
        content: crate::agent::thin::resume_prompt(at, summary),
        endpoint_id: None,
        model_id: None,
        input_tokens: None,
        output_tokens: None,
        tool_calls: None,
        reasoning_content: None,
        // Keep the user-role wire prompt, but never grant it the root or
        // acceptance criteria of the original user-authored turn.
        completion_state: Some("thin_resume".into()),
        created_at: Utc::now().timestamp_millis(),
    }
}

// Both restart and WaitingSystem must authenticate persisted instructions
// before adding the synthetic user-role prompt. The objective can only
// narrow today's session grant, never restore one that was revoked.
async fn thin_resume_contract(
    db: &sqlx::SqlitePool,
    session: &str,
    root: &str,
    original: &str,
    history: &mut [crate::storage::Message],
    ceiling: crate::agent::TurnCapability,
) -> Result<Option<crate::agent::dispatch::ChatContract>, AppError> {
    let structured_read_only = crate::storage::tasks::sub_session_read_only(db, session).await?;
    let system_wake: bool = if sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='thin_system_wake_roots')",
    )
    .fetch_one(db)
    .await?
    {
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM thin_system_wake_roots WHERE root_turn_id=?)")
            .bind(root)
            .fetch_one(db)
            .await?
    } else {
        false
    };
    let (mut contract, _) = crate::agent::resolve_turn_delivery_authorization(
        None,
        if system_wake { "" } else { original },
        crate::agent::TurnIntent { structured_read_only },
        crate::agent::fetch_session_delivery_authorized(db, session).await,
    );
    let limit = ceiling.min_ceiling(contract.capability);
    let Some(limit) = restore_steer_limits(db, session, root, history, limit).await? else {
        return Ok(None);
    };
    contract.capability = limit;
    if limit.is_read_only() {
        contract.mode = crate::agent::AgentMode::Interactive;
        contract.grants.explicit_read_only = true;
    }
    Ok(Some(contract))
}

async fn resume_chat_objective_inner(
    app: AppHandle,
    objective: crate::agent::objective::ObjectiveSnapshot,
    mutation_permit: codefactory_agent_loop::tool::MutationPermit,
    context_authorization: Option<crate::agent::context_recovery::ContextRecoveryAuthorization>,
) -> Result<(), AppError> {
    use crate::agent::objective::{ObjectiveKind, ObjectiveStatus};

    if objective.status != ObjectiveStatus::WaitingSystem {
        return Ok(());
    }
    if mutation_permit.objective_id != objective.id {
        return Err(AppError::Other(
            "chat recovery mutation permit objective mismatch".into(),
        ));
    }
    let session_id = objective
        .session_id
        .clone()
        .ok_or_else(|| AppError::Other("chat objective has no session identity".into()))?;
    let root_turn_id = objective
        .resume_cursor
        .clone()
        .or_else(|| objective.root_turn_id.clone())
        .ok_or_else(|| AppError::Other("chat objective has no active resume cursor".into()))?;

    let state = app.state::<AppState>();
    let run_control = Arc::new(crate::ChatRunControl::pending());
    let cancel_flag = run_control.cancel.clone();
    admit_chat_run(
        &state.chat_cancels,
        &state.update_restart_reserved,
        &session_id,
        run_control.clone(),
    )
    .await?;
    let mut running_guard = ChatRunningSetupGuard::new(
        state.chat_cancels.clone(),
        session_id.clone(),
        run_control.clone(),
    );
    let db = state.db.read().await.clone();
    running_guard.attach_durable_db(db.clone());
    #[cfg(not(test))]
    running_guard.attach_event_app(app.clone());
    let current_binding: Option<String> = sqlx::query_scalar(
        "SELECT objective_id FROM chat_turn_state
         WHERE root_turn_id=? AND session_id=?",
    )
    .bind(&root_turn_id)
    .bind(&session_id)
    .fetch_optional(&db)
    .await?
    .flatten();
    if current_binding.as_deref() != Some(objective.id.as_str()) {
        return Err(AppError::Other(
            "chat objective resume cursor is not bound to the claimed Objective".into(),
        ));
    }
    register_chat_run_control(&db, &run_control, &session_id).await?;
    bind_chat_run_root(
        &db,
        &run_control.run_instance_id,
        &session_id,
        &root_turn_id,
    )
    .await?;
    if let Some(cancelled) = bind_chat_run_objective(
        &db,
        &run_control.run_instance_id,
        &session_id,
        &root_turn_id,
        &objective.id,
        objective.revision,
    )
    .await?
    {
        run_control.cancel.store(true, Ordering::SeqCst);
        project_chat_objective(
            &db,
            &app,
            &format!("stream:{session_id}"),
            &root_turn_id,
            &cancelled,
        )
        .await?;
        clear_chat_running_if_current(&state.chat_cancels, &session_id, &run_control).await;
        emit_chat_turn_settled(
            &app,
            &format!("stream:{session_id}"),
            &run_control,
            Some(&root_turn_id),
            Some(&cancelled.id),
            chat_settlement_status(&cancelled),
        );
        running_guard.disarm();
        return Ok(());
    }
    let settings_snapshot = state.settings.read().await.clone();
    let settings_state = state.settings.clone();
    let pending_permissions = state.pending_permissions.clone();
    let chat_cancels = state.chat_cancels.clone();
    let interjections = state.interjections.clone();
    let tracked_run_control = run_control.clone();
    drop(state);
    let mcp_manager = Arc::clone(&*app.state::<Arc<McpManager>>());

    let session = sqlx::query_as::<_, crate::storage::Session>("SELECT * FROM sessions WHERE id=?")
        .bind(&session_id)
        .fetch_one(&db)
        .await?;
    let original_content: String = sqlx::query_scalar(
        "SELECT content FROM messages WHERE id=? AND session_id=? AND role='user'",
    )
    .bind(&root_turn_id)
    .bind(&session_id)
    .fetch_one(&db)
    .await?;
    // Do not fall back to the legacy path when the mode lookup fails.
    let thin_mode = sqlx::query_scalar::<_, String>("SELECT delivery_mode FROM sessions WHERE id=?")
        .bind(&session_id)
        .fetch_one(&db)
        .await?
        != "legacy";
    let mut history = crate::storage::load_agent_history(&db, &session_id).await?;
    let (mode, capability) = match objective.kind {
        ObjectiveKind::Informational => (
            crate::agent::AgentMode::Interactive,
            crate::agent::TurnCapability::ReviewOnly,
        ),
        ObjectiveKind::LocalMutation => (
            crate::agent::AgentMode::Execute,
            crate::agent::TurnCapability::Implement,
        ),
        ObjectiveKind::Delivery | ObjectiveKind::Live => (
            crate::agent::AgentMode::Execute,
            crate::agent::TurnCapability::Deliver,
        ),
        ObjectiveKind::LegacyOrphan => {
            return Err(AppError::Other(
                "legacy objective requires identity reconciliation before resume".into(),
            ));
        }
    };
    let (mode, capability, grants) = if thin_mode {
        let restored = thin_resume_contract(
            &db, &session_id, &root_turn_id, &original_content, &mut history, capability,
        )
        .await
        .and_then(|contract| {
            contract.ok_or_else(|| AppError::Other("chat recovery turn identity changed".into()))
        });
        let contract = match restored {
            Ok(contract) => contract,
            Err(error) => {
                let reason = setup_failure_reason(&error);
                running_guard.settle_now(Some(&reason)).await?;
                return Err(error);
            }
        };
        let mode = if contract.capability.is_read_only() {
            crate::agent::AgentMode::Interactive
        } else {
            mode
        };
        (mode, contract.capability, contract.grants)
    } else {
        let structured_read_only =
            crate::storage::tasks::sub_session_read_only(&db, &session_id).await?;
        let mut inferred = crate::agent::decide_chat_contract_with_intent(
            None,
            &original_content,
            crate::agent::TurnIntent { structured_read_only },
        );
        // Restore the original read-only ceiling before workspace resolution:
        // a review must never run writable reattachment or automatic repair.
        let capability = if inferred.capability.is_read_only() {
            capability.min_ceiling(inferred.capability)
        } else { capability };
        let limit = match restore_legacy_document_limits(
            &db, &session_id, &root_turn_id, &mut history, capability,
        ).await {
            Ok(limit) => limit,
            Err(error) => {
                running_guard.settle_with_claim(Some(&setup_failure_reason(&error)), Some(&mutation_permit)).await?;
                return Err(error);
            }
        };
        let mode = if limit.is_read_only() {
            inferred.grants.explicit_read_only = true;
            crate::agent::AgentMode::Interactive
        } else { mode };
        (mode, limit, inferred.grants)
    };
    if thin_mode {
        push_thin_resume_prompt(
            &db,
            &session_id,
            &format!("{}:{}", objective.id, objective.revision),
            objective.updated_at,
            &mut history,
        )
        .await?;
    }
    if let Some(continuation) = crate::agent::objective::incomplete_objective_continuation_prompt(
        objective.failure_code.as_deref(),
    ) {
        history.push(crate::storage::Message {
            seq: None,
            revision: 1,
            id: format!("system-continuation:{}:{}", objective.id, objective.revision),
            session_id: session_id.clone(),
            role: "system".into(),
            content: continuation.into(),
            endpoint_id: None,
            model_id: None,
            input_tokens: None,
            output_tokens: None,
            tool_calls: None,
            reasoning_content: None,
            completion_state: None,
            created_at: chrono::Utc::now().timestamp_millis(),
        });
    }
    let requires_vision = history.iter().any(|message| {
        !crate::agent::attachments::extract_openai_parts(&message.content).is_empty()
    });
    // M155 R1/R2：与 thin restart 同一条路由入口、同一套前置失败结算。
    let (route_plan, _) = match resolve_turn_route_with_history(
        &settings_snapshot,
        session.endpoint_id.as_deref(),
        &session.model_id,
        &session.model_policy,
        requires_vision,
        &history,
    )
    .await
    {
        Ok(route) => (route.plan, route.excluded),
        Err(error) => {
            let reason = error.to_string();
            if let Err(settle_error) = running_guard.settle_now(Some(&reason)).await {
                tracing::error!(
                    session = %session_id,
                    %settle_error,
                    reason = %reason,
                    "failed to settle resumed objective after route resolution failed"
                );
            }
            return Err(error);
        }
    };
    let primary_route = route_plan
        .candidates()
        .first()
        .ok_or_else(|| AppError::Other("objective resume has no model route".into()))?
        .clone();
    let endpoint_for_error = primary_route.endpoint_name.clone();
    let turn = turn_directory::Turn { session: &session_id, root: &root_turn_id, objective: &objective.id };
    let effective_cwd = match async {
        turn.prepare_claimed_workspace(
            &db, std::path::Path::new(&session.cwd), capability, &run_control, &mutation_permit,
            || Ok(app.path().app_data_dir()?.join("execution-workspaces")),
        ).await?;
        turn.resolve_chat_execution_cwd(
            || &app, &db, &session.cwd, capability,
            matches!(session.kind.as_str(), "project_pm" | "project_pm_archived"),
            turn_directory::Entry::Resume,
        ).await
    }.await {
        Ok(cwd) => cwd,
        Err(error) => {
            // M151 R10: same contract as the thin-restart path — a workspace
            // preparation failure settles the admitted turn with a human
            // reason instead of leaving it `working` forever.
            let reason = setup_failure_reason(&error);
            if let Err(settle_error) = running_guard.settle_now(Some(&reason)).await {
                tracing::error!(
                    session = %session_id,
                    %settle_error,
                    "failed to settle admitted chat setup after workspace preparation failed"
                );
            }
            return Err(error);
        }
    };

    let history = match stage_chat_documents(
        history, &session.cwd, &effective_cwd, capability,
        attachment_staging::Handoff {
            db: &db, turn, run: &run_control.run_instance_id, entry: turn_directory::Entry::Resume,
            outputs: None,
        },
    ).await {
        Ok(history) => history,
        Err(error) => {
            running_guard.settle_with_claim(Some(&setup_failure_reason(&error)), Some(&mutation_permit)).await?;
            return Err(error);
        }
    };
    let event_name = format!("stream:{session_id}");
    let force_context_compression = context_authorization.and_then(|authorization| {
        crate::agent::claimed_context_compression_authorization(
            &objective,
            &mutation_permit,
            authorization,
        )
    });
    let app_for_run = app.clone();
    let db_for_run = db.clone();
    let session_for_run = session_id.clone();
    let permit_for_run = mutation_permit.clone();
    let loop_result = supervise_chat_task(async move {
        let mut agent = AgentLoop::new_with_mode(
            app_for_run,
            db_for_run,
            session_for_run,
            primary_route.endpoint_name,
            primary_route.model_id,
            primary_route.base_url,
            String::new(),
            primary_route.api_style,
            effective_cwd,
            settings_state,
            pending_permissions,
            mcp_manager,
            Some(crate::agent::AgentExecutionContext {
                parent_session_id: None,
                task_id: None,
                knowledge_library_ids: Vec::new(),
                usage_surface: crate::agent::UsageSurface::Interactive,
                mutation_permit: Some(permit_for_run),
                force_context_compression,
            }),
            mode,
        )
        .with_turn_capability(capability)
        .with_turn_grants(grants)
        .with_failover_plan(route_plan)
        .with_cancel(cancel_flag)
        .with_steer(interjections);
        agent.run_for_chat(history).await
    })
    .await;

    let mut steer_stopped = false;
    let mut settled_objective = match loop_result {
        Ok(outcome) => Some(
            settle_chat_objective_from_outcome(
                &db,
                &app,
                &event_name,
                &objective.id,
                objective.revision,
                &root_turn_id,
                &outcome,
                Some(&mutation_permit),
            )
            .await?,
        ),
        Err(error_text) => {
            // The other settle-from-error site has always logged this; this one
            // did not, so half of every `agent_loop_error` left no trace at all.
            tracing::error!("Agent loop error: {error_text}");
            let auth_expired = is_chatgpt_auth_expired(&endpoint_for_error, &error_text);
            let (settled, stopped) = settle_chat_objective_from_error(
                &db,
                &app,
                &event_name,
                &objective.id,
                objective.revision,
                &root_turn_id,
                auth_expired,
                &error_text,
                Some(&mutation_permit),
            )
            .await?;
            steer_stopped = stopped;
            if auth_expired {
                app.emit(
                    &event_name,
                    StreamEvent::RuntimeError {
                        code: "AUTH_EXPIRED".into(),
                        message: "ChatGPT 授权已过期。重新验证成功后，系统会从安全检查点自动续接当前目标。".into(),
                        endpoint_id: Some(crate::codex_auth::CHATGPT_ENDPOINT_KEY.into()),
                        recoverable: true,
                    },
                )
                .ok();
            }
            Some(settled)
        }
    };

    if let Some(cancelled) =
        settle_chat_run_control(&db, &tracked_run_control.run_instance_id).await?
    {
        settled_objective = Some(cancelled);
    }

    clear_chat_running_if_current(&chat_cancels, &session_id, &tracked_run_control).await;
    if let Some(event) = released_timeout_event(&db, &tracked_run_control.run_instance_id).await? {
        app.emit(&event_name, event).ok();
    } else if let Some(settled) = settled_objective.as_ref() {
        emit_chat_turn_settled(
            &app,
            &event_name,
            &tracked_run_control,
            Some(&root_turn_id),
            Some(&settled.id),
            chat_run_status(
                settled,
                steer_stopped,
                committed_chat_settlement_status(&db, &session_id, &root_turn_id, settled).await,
            ),
        );
    }
    let reclaimed = crate::tools::browser_session::close_for_session(&session_id).await;
    if reclaimed > 0 {
        tracing::info!("objective resume reclaimed {reclaimed} browser session(s)");
    }
    running_guard.disarm();
    Ok(())
}

/// One turn of an anonymous conversation, supplied by the frontend — which
/// holds the ONLY copy of the history (nothing is persisted server-side).
#[derive(serde::Deserialize)]
pub struct AnonTurn {
    pub role: String,
    pub content: String,
}

fn anon_message(session_id: &str, role: String, content: String) -> crate::storage::Message {
    // Dummy id / timestamps: these Messages only feed the model this run and
    // are never written to the DB.
    crate::storage::Message {
        seq: None,
        revision: 1,
        id: Uuid::new_v4().to_string(),
        session_id: session_id.to_string(),
        role,
        content,
        endpoint_id: None,
        model_id: None,
        input_tokens: None,
        output_tokens: None,
        tool_calls: None,
        reasoning_content: None,
        completion_state: None,
        created_at: 0,
    }
}

/// Send a message in an ANONYMOUS / ephemeral session.
///
/// Nothing is persisted: no user/assistant/tool messages, no cost entries, no
/// checkpoints, and no `sessions` row. The frontend owns the entire history
/// (`history`), and the conversation exists only in memory + this run's model
/// context — a private/sensitive chat leaves no trace on disk.
///
/// `session_id` is a frontend-generated id used purely to route stream events
/// (`stream:<id>`); it never touches the DB. `cwd` + `model_id` are passed
/// explicitly since there is no session row to read them from.
#[tauri::command]
pub async fn send_message_anonymous(
    app: AppHandle,
    session_id: String,
    content: String,
    history: Vec<AnonTurn>,
    cwd: String,
    model_id: String,
    endpoint_id: Option<String>,
    model_policy: Option<String>,
    state: State<'_, AppState>,
    mcp: State<'_, Arc<McpManager>>,
) -> Result<(), AppError> {
    // Match persisted chats: expose the cancellation flag before setup work.
    let run_control = Arc::new(crate::ChatRunControl::ephemeral());
    let cancel_flag = run_control.cancel.clone();
    admit_chat_run(
        &state.chat_cancels,
        &state.update_restart_reserved,
        &session_id,
        run_control.clone(),
    )
    .await?;
    let mut running_setup_guard = ChatRunningSetupGuard::new(
        state.chat_cancels.clone(),
        session_id.clone(),
        run_control.clone(),
    );

    let settings = state.settings.read().await.clone();

    // In-memory chats have no persisted session cwd. Scope tools to the
    // same isolated upload directory instead of the shared quick-task parent.
    let cwd = if cwd.trim().is_empty() {
        let data = app.path().app_data_dir().map_err(|e| AppError::Other(e.to_string()))?;
        chat_links::anonymous_workspace(&data, &session_id)
            .map_err(AppError::Other)?
            .to_string_lossy().into_owned()
    } else {
        cwd
    };

    let prev_assistant = history
        .iter()
        .rev()
        .find(|turn| {
            turn.role == "assistant"
                && (!crate::agent::is_contextual_approval(&content)
                    || crate::agent::proposal_capability(&turn.content).is_some())
        })
        .map(|turn| turn.content.as_str());
    let db = state.db.read().await.clone();
    let authorized = crate::agent::fetch_session_delivery_authorized(&db, &session_id).await;
    let (mut contract, delivery_update) = crate::agent::resolve_turn_delivery_authorization(
        prev_assistant,
        &content,
        crate::agent::TurnIntent::default(),
        authorized,
    );
    match delivery_update {
        crate::agent::DeliveryAuthorizationUpdate::Revoked => {
            crate::agent::set_session_delivery_authorized(&db, &session_id, false).await;
        }
        crate::agent::DeliveryAuthorizationUpdate::Granted => {
            crate::agent::set_session_delivery_authorized(&db, &session_id, true).await;
        }
        crate::agent::DeliveryAuthorizationUpdate::Unchanged => {}
    }

    // Build in-memory history: prior turns from the frontend + this new message.
    let mut full_history: Vec<crate::storage::Message> = history
        .into_iter()
        .map(|t| anon_message(&session_id, t.role, t.content))
        .collect();
    full_history.push(anon_message(&session_id, "user".into(), content));
    let active_policy = model_policy.as_deref().unwrap_or("prefer");
    let requires_vision = full_history.iter().any(|message| {
        !crate::agent::attachments::extract_openai_parts(&message.content).is_empty()
    });
    // M155 R1：用户「继续/重试」也走同一个路由入口。
    let (route_plan, _excluded_routes) = resolve_turn_route(
        &settings,
        endpoint_id.as_deref(),
        &model_id,
        active_policy,
        requires_vision,
    )
    .await
    .map(|route| (route.plan, route.excluded))?;
    let primary_route = route_plan
        .candidates()
        .first()
        .expect("route plan always has a primary")
        .clone();
    let endpoint_name = primary_route.endpoint_name.clone();
    let resolved_model = primary_route.model_id.clone();
    let base_url = primary_route.base_url.clone();
    let api_key = String::new();
    let api_style = primary_route.api_style.clone();

    let db = state.db.read().await.clone();
    let settings_state = state.settings.clone();
    let pending_permissions = state.pending_permissions.clone();
    let mcp_manager: Arc<McpManager> = Arc::clone(&mcp);

    let app_clone = app.clone();
    let event_name = format!("stream:{}", session_id);
    let session_id_clone = session_id.clone();
    let chat_cancels = state.chat_cancels.clone();
    let tracked_run_control = run_control.clone();
    let interjections = state.interjections.clone();
    let interjections_cleanup = state.interjections.clone();
    tokio::spawn(async move {
        let completed_session_id = session_id_clone.clone();
        let loop_result = supervise_chat_task(async move {
            // `.anonymous()` disables every DB write + cost record in the loop.
            let mut agent = AgentLoop::new(
                app,
                db,
                session_id_clone,
                endpoint_name,
                resolved_model,
                base_url,
                api_key,
                api_style,
                std::path::PathBuf::from(cwd),
                settings_state,
                pending_permissions,
                mcp_manager,
                None,
            )
            .anonymous()
            .with_turn_capability(contract.capability)
            .with_turn_grants(contract.grants)
            .with_failover_plan(route_plan)
            .with_cancel(cancel_flag)
            .with_steer(interjections);
            agent.run(full_history).await
        })
        .await;
        let transport_succeeded = loop_result.is_ok();
        if let Err(error_text) = loop_result {
            tracing::error!("Anonymous agent loop error: {error_text}");
            app_clone
                .emit(
                    &event_name,
                    StreamEvent::Error {
                        message: error_text.text,
                    },
                )
                .ok();
        }
        clear_chat_running_if_current(&chat_cancels, &completed_session_id, &tracked_run_control)
            .await;
        let settlement_status = if tracked_run_control.cancel.load(Ordering::SeqCst) {
            "cancelled"
        } else if transport_succeeded {
            "completed"
        } else {
            "failed_setup"
        };
        emit_chat_turn_settled(
            &app_clone,
            &event_name,
            &tracked_run_control,
            None,
            None,
            settlement_status,
        );
        // Same race as the persisted path: a steer that arrived after the last
        // round boundary is dropped here rather than leaking into a later turn.
        crate::commands::interjections::drain_for_session(
            &interjections_cleanup,
            &completed_session_id,
        )
        .await;
        let reclaimed =
            crate::tools::browser_session::close_for_session(&completed_session_id).await;
        if reclaimed > 0 {
            tracing::info!(
                "anonymous chat: reclaimed {reclaimed} browser session(s) for {completed_session_id}"
            );
        }
    });
    running_setup_guard.disarm();

    Ok(())
}

fn select_chat_mode(
    _full_access: bool,
    prev_assistant: Option<&str>,
    content: &str,
) -> crate::agent::AgentMode {
    crate::agent::decide_chat_mode(prev_assistant, content)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::failover::{ActiveRouteState, EndpointHealthRegistry};

    #[tokio::test]
    async fn dot048d_directory_failure_on_new_request_cannot_leave_it_running_behind_old_wait() {
        check_directory_failure_behind_old_wait("dot048d-new-request", None).await;
    }

    #[tokio::test]
    async fn dot048d_restart_after_running_turn_projection_stops_on_directory_conflict() {
        check_directory_failure_behind_old_wait("dot048d-progress-turn", Some("working")).await;
    }

    #[tokio::test]
    async fn dot048d_restart_after_running_objective_projection_stops_on_directory_conflict() {
        check_directory_failure_behind_old_wait("dot048d-progress-objective", Some("active")).await;
    }

    #[tokio::test]
    async fn dot048d_conflict_after_permission_channel_closed_preserves_the_old_wait() {
        check_directory_failure_behind_old_wait("dot048d-permission-closed", Some("waiting")).await;
    }

    async fn check_directory_failure_behind_old_wait(id: &str, progress: Option<&str>) {
        use crate::agent::{failover::ModelUnavailable, thin_restart::ResumeOrigin, thin_state, usage_windows::model_wait};
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let path = project.to_str().unwrap();
        let url = format!("sqlite:{}", tmp.path().join("state.db").display());
        let db = crate::storage::db::connect(&url).await.unwrap();
        crate::commands::session::materialize_session_and_first_message(
            &db, id, "project", path, "chatgpt", "fixture", "fixed", "first", "export", 1,
        ).await.unwrap();
        let prior = crate::ChatRunControl::pending();
        let first = admit_persisted_chat_turn(&db, &prior, id, Some("first"), "export").await.unwrap();
        turn_directory::Turn { session: id, root: "first", objective: &first.objective.id }
            .resolve_chat_execution_cwd(|| panic!(), &db, path, first.contract.capability, false, first.directory_entry)
            .await.unwrap();
        let reset = if progress.is_some() { 1 } else { Utc::now().timestamp_millis() + 600_000 };
        let error = ModelUnavailable { resume_at_ms: Some(reset), notice: "m329:fixture".into() }.encode();
        thin_state::settle_error(&db, id, "first", &error).await.unwrap();
        settle_chat_run_control(&db, &prior.run_instance_id).await.unwrap();

        let next = crate::ChatRunControl::pending();
        let turn = admit_persisted_chat_turn(&db, &next, id, Some("second"), "read file").await.unwrap();
        crate::register_session_executor(id, &next);
        let before = thin_state::load(&db, id).await.unwrap().unwrap();
        assert_eq!(before.state, thin_state::SessionState::Running);
        assert!(before.wake_source.is_none());
        let activity: String = sqlx::query_scalar("SELECT recent_activity_kind FROM chat_turn_state WHERE root_turn_id='second'")
            .fetch_one(&db).await.unwrap();
        assert_eq!(activity, "turn_started");
        assert_eq!(model_wait::load(&db, id).await.unwrap().unwrap().resume_at_ms, Some(reset));
        let owner = turn_directory::Turn { session: id, root: "second", objective: &turn.objective.id };
        let (db, next, entry) = if let Some(expected_status) = progress {
            owner.resolve_chat_execution_cwd(
                || panic!(), &db, path, turn.contract.capability, false, turn.directory_entry,
            ).await.unwrap();
            if expected_status == "waiting" {
                sqlx::query("UPDATE chat_turn_state SET status='waiting',phase='waiting',
                             terminal_reason='permission_channel_closed' WHERE root_turn_id='second'")
                    .execute(&db).await.unwrap();
                thin_state::settle_outcome(&db, id, "second", false, false, "", "PlatformIncident", None)
                    .await.unwrap();
                sqlx::query("UPDATE chat_run_controls SET created_process_instance='2147483647:unknown-process-start'
                             WHERE run_instance_id=?")
                    .bind(&next.run_instance_id).execute(&db).await.unwrap();
            } else if expected_status == "working" {
                thin_state::project_turn(&db, "second", &before).await.unwrap();
            } else {
                assert!(persist_chat_objective_projection(&db, "second", &turn.objective).await.unwrap().is_some());
            }
            settle_chat_run_control(&db, &next.run_instance_id).await.unwrap();
            crate::unregister_session_executor(id, &next);
            db.close().await;
            let db = crate::storage::db::connect(&url).await.unwrap();
            let current: (String, String) = sqlx::query_as(
                "SELECT recent_activity_kind,status FROM chat_turn_state WHERE root_turn_id='second' AND completed_at IS NULL"
            ).fetch_one(&db).await.unwrap();
            if expected_status == "waiting" {
                crate::agent::thin_restart::capture_restart_interruptions(&db).await.unwrap();
                assert_eq!(current.1, "waiting");
                assert!(sqlx::query_scalar::<_, bool>("SELECT terminal_reason IS NULL FROM chat_turn_state WHERE root_turn_id='second'")
                    .fetch_one(&db).await.unwrap());
            } else {
                assert_eq!(current, ("thin_running".into(), expected_status.into()));
            }
            let eligible = ResumeOrigin::ModelAvailability.candidates(
                &db, Utc::now().timestamp_millis(), |s| crate::session_executor_alive(s) != Some(false),
            ).await.unwrap();
            assert_eq!(eligible, [id]);
            let resumed = crate::ChatRunControl::pending();
            bind_thin_restart(&db, &resumed, id, "second", &turn.objective.id, turn.objective.revision)
                .await.unwrap();
            crate::register_session_executor(id, &resumed);
            (db, resumed, turn_directory::Entry::Resume)
        } else {
            (db, next, turn.directory_entry)
        };
        std::fs::rename(&project, tmp.path().join("moved")).unwrap();
        let reason = owner.resolve_chat_execution_cwd(
            || panic!(), &db, path, turn.contract.capability, false, entry,
        ).await.unwrap_err().to_string();
        assert_eq!(reason, turn_directory::CONFLICT);
        // A stale executor or revised objective must not settle even the latest root.
        owner.stop_conflict(&db, Some(&prior), &reason).await.unwrap();
        sqlx::query("UPDATE objectives SET revision=revision+1 WHERE id=?").bind(owner.objective).execute(&db).await.unwrap();
        owner.stop_conflict(&db, Some(&next), &reason).await.unwrap();
        assert_eq!(thin_state::load(&db, id).await.unwrap().unwrap().state, thin_state::SessionState::Running);
        sqlx::query("UPDATE objectives SET revision=revision-1 WHERE id=?").bind(owner.objective).execute(&db).await.unwrap();
        converge_aborted_chat_setup(&db, &next, id, Some(&reason)).await.unwrap();
        crate::unregister_session_executor(id, &next);
        db.close().await;

        let db = crate::storage::db::connect(&url).await.unwrap();
        let ended = thin_state::load(&db, id).await.unwrap().unwrap();
        assert_eq!(ended.state, thin_state::SessionState::Ended, "new request still running after its executor exited");
        assert!(ResumeOrigin::ModelAvailability.candidates(
            &db, Utc::now().timestamp_millis(), |_| false,
        ).await.unwrap().is_empty());
        assert_eq!(crate::agent::thin_derive::refresh(&db, id).await.unwrap().state, thin_state::SessionState::Ended);
        assert_eq!(ended.failure_signature.as_deref(), Some("round_stopped"));
        assert_eq!(model_wait::load(&db, id).await.unwrap().unwrap().resume_at_ms, Some(reset));
        let settled: bool = sqlx::query_scalar(
            "SELECT t.completed_at IS NOT NULL AND t.terminal_reason LIKE '%目录%' AND r.settled_at IS NOT NULL
             FROM chat_turn_state t JOIN chat_run_controls r USING(session_id,root_turn_id)
             WHERE t.root_turn_id='second' AND r.run_instance_id=?"
        ).bind(&next.run_instance_id).fetch_one(&db).await.unwrap();
        assert!(settled);
    }

    #[tokio::test]
    async fn dot048d_stopped_model_resume_retires_only_its_own_due_wait() {
        use crate::agent::{failover::ModelUnavailable, thin_state, usage_windows::model_wait};
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        let id = "dot048d-unbound-wake";
        let root = "pending";
        crate::commands::session::materialize_session_and_first_message(
            &db, id, "project", "/synthetic", "chatgpt", "fixture", "fixed", root, "export", 1,
        ).await.unwrap();
        let original = crate::ChatRunControl::pending();
        let turn = admit_persisted_chat_turn(&db, &original, id, Some(root), "export").await.unwrap();
        let error = ModelUnavailable { resume_at_ms: None, notice: "m329:fixture".into() }.encode();
        let wait = thin_state::settle_error(&db, id, root, &error).await.unwrap();
        assert_eq!(wait.wake_source.as_deref(), Some("model-availability"));
        settle_chat_run_control(&db, &original.run_instance_id).await.unwrap();
        model_wait::record(&db, "other", "independent", None).await.unwrap();
        let control = Arc::new(crate::ChatRunControl::pending());
        bind_thin_restart(&db, &control, id, root, &turn.objective.id, turn.objective.revision)
            .await.unwrap();
        crate::register_session_executor(id, &control);
        let owner = turn_directory::Turn { session: id, root, objective: &turn.objective.id };
        let reason = turn_directory::CONFLICT;
        owner.stop_conflict(&db, Some(&original), reason).await.unwrap();
        assert!(model_wait::load(&db, id).await.unwrap().is_some());
        let future = Utc::now().timestamp_millis() + 600_000;
        model_wait::record(&db, id, "renewed", Some(future)).await.unwrap();
        owner.stop_conflict(&db, Some(&control), reason).await.unwrap();
        assert_eq!(model_wait::load(&db, id).await.unwrap().unwrap().resume_at_ms, Some(future));
        model_wait::record(&db, id, "due", Some(1)).await.unwrap();
        sqlx::query("INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at)
                     VALUES ('newer',?,'waiting','waiting',2,2)").bind(id).execute(&db).await.unwrap();
        owner.stop_conflict(&db, Some(&control), reason).await.unwrap();
        assert!(model_wait::load(&db, id).await.unwrap().is_some());
        sqlx::query("DELETE FROM chat_turn_state WHERE root_turn_id='newer'").execute(&db).await.unwrap();
        assert_eq!(thin_state::load(&db, id).await.unwrap().unwrap().wake_source.as_deref(), Some("model-availability"));
        converge_aborted_chat_setup(&db, &control, id, Some(reason)).await.unwrap();
        crate::unregister_session_executor(id, &control);
        let ended = thin_state::load(&db, id).await.unwrap().unwrap();
        assert_eq!(ended.failure_signature.as_deref(), Some("round_stopped"));
        assert!(ended.reason.as_deref().unwrap().contains(turn_directory::CONFLICT));
        assert!(model_wait::load(&db, "other").await.unwrap().is_some());
        assert!(model_wait::load(&db, id).await.unwrap().is_none(), "stopped turn retained its model wait");
    }

    #[tokio::test]
    async fn dot048d_dispatch_conflict_stops_only_the_live_turn() {
        use crate::agent::thin_state;
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().to_str().unwrap();
        crate::commands::session::materialize_session_and_first_message(
            &db, "s", "project", path, "chatgpt", "fixture", "fixed", "r", "export", 1,
        ).await.unwrap();
        let run = crate::ChatRunControl::pending();
        let admitted = admit_persisted_chat_turn_with_origin(
            &db, &run, "s", Some("r"), "export", crate::agent::objective::TurnOrigin::User,
        ).await.unwrap();
        let turn = turn_directory::Turn {
            session: "s", root: "r", objective: &admitted.objective.id,
        };
        turn.resolve_chat_execution_cwd(
            || panic!(), &db, path, crate::agent::TurnCapability::Implement, false,
            admitted.directory_entry,
        ).await.unwrap();
        let message = turn_directory::CONFLICT.to_string();
        let provider = ChatFailure::from(AppError::Other(message.clone()));
        assert!(!provider.directory_conflict());
        let denied = ChatFailure::from(crate::agent::ChatRunError::Loop(
            codefactory_agent_loop::run::LoopError::Tool(codefactory_agent_loop::tool::ToolError { message }),
        ));
        assert!(denied.directory_conflict());
        let stale = turn_directory::Turn { root: "older", ..turn };
        stale.stop_dispatch(&db).await.unwrap();
        let done = || sqlx::query_scalar::<_, bool>(
            "SELECT completed_at IS NOT NULL FROM chat_turn_state WHERE root_turn_id='r'",
        ).fetch_one(&db);
        assert!(!done().await.unwrap());
        turn.stop_dispatch(&db).await.unwrap();
        assert!(done().await.unwrap());
        settle_chat_run_control(&db, &run.run_instance_id).await.unwrap();
        let state = thin_state::load(&db, "s").await.unwrap().unwrap();
        assert_eq!(state.state.as_str(), "ended");
        assert_eq!(state.reason.as_deref(), Some(turn_directory::CONFLICT));
        assert_eq!(state.failure_signature.as_deref(), Some("round_stopped"));
        assert!(state.wake_source.is_none());
    }

    #[tokio::test]
    async fn subscription_dispatch_failed_post_never_wakes() {
        let pool = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        let id = format!("{}post-failure", crate::agent::dispatch_subscription_policy::SESSION_PREFIX);
        crate::commands::session::materialize_session_and_first_message(&pool,&id,"project","/synthetic","chatgpt","fixture","fixed","failed-post","test",1).await.unwrap();
        let control = crate::ChatRunControl::pending();
        let turn = admit_persisted_chat_turn_with_origin(&pool,&control,&id,Some("failed-post"),"test",crate::agent::objective::TurnOrigin::User).await.unwrap();
        let reason = crate::agent::model_transport::tests::fixture_dispatch_round(pool.clone(),&id,&turn.root_turn_id,false,true).await.unwrap_err();
        let state = crate::agent::thin_state::settle_error(&pool,&id,&turn.root_turn_id,&reason).await.unwrap();
        assert_eq!(state.state.as_str(),"ended");
        assert!(state.wake_source.is_none());
        crate::agent::thin_state::close_objective(&pool, &turn.objective.id, &state).await.unwrap();
        settle_chat_run_control(&pool, &control.run_instance_id).await.unwrap();
        let derived = crate::agent::thin_derive::refresh(&pool, &id).await.unwrap();
        assert_eq!(derived.state.as_str(), "ended");
        assert!(crate::agent::dispatch::load_delivery_receipt(&pool,&id,"failed-post","test").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn subscription_dispatch_timeout_probe() {
        use crate::agent::{thin_derive, thin_state};
        // A literal works in both PowerShell and POSIX shells. Keep it longer
        // than the stored error limit, without inline interpreter expressions.
        let command = format!("echo '{}'; exit 7", "x".repeat(4096));
        assert!(matches!(crate::tools::shell_policy::classify_command(&command),
            crate::tools::shell_policy::ShellCommandPolicy::Allow { .. }));
        for followup in [false, true] {
            for detail in
                ["模型 fixture 首次回复超时", "ChatGPT Responses SSE idle deadline exceeded; retry the same turn"]
            {
                for guard in [
                    "prefer",
                    "partial",
                    "other_endpoint",
                    "skipped",
                    "later_success",
                    "missing_receipt",
                    "product_exit",
                    "no_tools",
                    "only_exit",
                    "forged",
                    "foreground_mixed",
                    "unobserved_exit",
                    "not_exited",
                    "wrong_tool",
                    "high_risk",
                    "native_live_lease",
                    "foreground_alive",
                    "expired",
                    "live",
                    "side_effect",
                    "new_input",
                    "recovery",
                    "waiting",
                    "pending_tool",
                    "background",
                    "wake",
                    "takeover",
                    "other_failure",
                ] {
                    let live = guard == "live";
                    let pool = crate::storage::db::connect("sqlite::memory:").await.unwrap();
                    let id = uuid::Uuid::new_v4().to_string();
                    let first = if followup { "old" } else { "r" };
                    let product_dir =
                        matches!(guard, "product_exit" | "only_exit").then(|| tempfile::tempdir().unwrap());
                    let cwd = product_dir.as_ref().map(|dir| dir.path().to_str().unwrap()).unwrap_or("/synthetic");
                    crate::commands::session::materialize_session_and_first_message(
                        &pool, &id, "project", cwd, "chatgpt", "fixture", "fixed", first, "test", 1,
                    )
                    .await
                    .unwrap();
                    assert!(sqlx::query_scalar::<_,bool>("SELECT kind='project' AND delivery_mode='thin' AND endpoint_id='chatgpt' AND model_policy='fixed' FROM sessions WHERE id=?").bind(&id).fetch_one(&pool).await.unwrap());
                    if followup {
                        let prior = crate::ChatRunControl::pending();
                        let old = admit_persisted_chat_turn_with_origin(
                            &pool,
                            &prior,
                            &id,
                            Some(first),
                            "test",
                            crate::agent::objective::TurnOrigin::User,
                        )
                        .await
                        .unwrap();
                        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('previous',?,'assistant','old answer',2)").bind(&id).execute(&pool).await.unwrap();
                        let outcome = codefactory_agent_loop::run::RunOutcome {
                            final_message_id: Some("previous".into()),
                            final_text: "old answer".into(),
                            completion_evidence: Default::default(),
                            input_tokens: 0,
                            output_tokens: 0,
                            stop_reason: codefactory_agent_loop::run::StopReason::Finished,
                        };
                        apply_chat_objective_outcome(
                            &pool,
                            &old.objective.id,
                            old.objective.revision,
                            first,
                            &outcome,
                            None,
                        )
                        .await
                        .unwrap();
                        settle_chat_run_control(&pool, &prior.run_instance_id).await.unwrap();
                        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    }
                    let control = crate::ChatRunControl::pending();
                    let turn = admit_persisted_chat_turn_with_origin(
                        &pool,
                        &control,
                        &id,
                        Some("r"),
                        "test",
                        crate::agent::objective::TurnOrigin::User,
                    )
                    .await
                    .unwrap();
                    let now = Utc::now().timestamp_millis();
                    sqlx::query("INSERT OR REPLACE INTO session_liveness_leases(session_id,objective_id,root_turn_id,owner_kind,owner_id,process_instance,started_at,heartbeat_at,deadline_at,channel_alive,display_kind,display_summary,updated_at) VALUES (?,?,'r','model','fixture',?,?,?,?,1,'model','fixture',?)")
                    .bind(&id).bind(&turn.objective.id).bind(crate::agent::objective::current_process_instance()).bind(now-60000).bind(now-60000).bind(if live { now+60000 } else { now-1 }).bind(now).execute(&pool).await.unwrap();
                    assert_eq!(turn.root_turn_id, "r");
                    sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('tool-step',?,'assistant','',?)").bind(&id).bind(now).execute(&pool).await.unwrap();
                    sqlx::query("INSERT INTO tool_calls(id,message_id,tool_name,arguments,result,status,created_at) VALUES ('read','tool-step','read_file','{}','verified','done',?)").bind(now).execute(&pool).await.unwrap();
                    assert_eq!(thin_derive::refresh(&pool, &id).await.unwrap().state.as_str(), "running");
                    sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('receipt',?,'tool','verified',?)").bind(&id).bind(now).execute(&pool).await.unwrap();
                    if matches!(guard, "no_tools" | "only_exit") {
                        sqlx::query("DELETE FROM tool_calls WHERE id='read'").execute(&pool).await.unwrap();
                        sqlx::query("DELETE FROM messages WHERE id='receipt'").execute(&pool).await.unwrap();
                        if guard == "no_tools" {
                            sqlx::query("DELETE FROM messages WHERE id='tool-step'").execute(&pool).await.unwrap();
                        }
                    }
                    if let Some(dir) = product_dir.as_ref() {
                        crate::agent::execute_timeout_probe_tool(
                            &pool,
                            &id,
                            "r",
                            dir.path(),
                            "tool-step",
                            "product-bash",
                            &command,
                        )
                        .await;
                        let trace = crate::trajectory::trace_record_id(&id, "product-bash");
                        assert!(sqlx::query_scalar::<_, bool>("SELECT status='error' AND json_extract(metadata,'$.native_process_exit.trace_id')=id AND json_extract(metadata,'$.native_process_exit.code')=7 AND json_extract(metadata,'$.native_process_exit.risk')='low' FROM tool_calls WHERE id=?")
                        .bind(&trace).fetch_one(&pool).await.unwrap());
                    }
                    let reason = if guard == "prefer" && detail.starts_with("模型 ") {
                        sqlx::query("UPDATE sessions SET model_policy='prefer'").execute(&pool).await.unwrap();
                        crate::agent::model_transport::tests::exhausted_chatgpt_fixture(&pool, &id, "r").await
                    } else {
                        let reason = format!("provider_stream_interrupted_no_side_effect: {detail}");
                        sqlx::query("INSERT INTO model_route_attempts(id,root_turn_id,session_id,endpoint,model,policy,status,failure_code,failure_summary,created_at,completed_at) VALUES ('failed','r',?,'chatgpt','fixture','fixed','failed','PROVIDER_FATAL',?,datetime('now'),datetime('now'))").bind(&id).bind(&reason).execute(&pool).await.unwrap();
                        reason
                    };
                    let state = thin_state::settle_error(&pool, &id, "r", &reason).await.unwrap();
                    thin_state::close_objective(&pool, &turn.objective.id, &state).await.unwrap();
                    if matches!(
                        guard,
                        "foreground_mixed"
                            | "forged"
                            | "unobserved_exit"
                            | "not_exited"
                            | "wrong_tool"
                            | "high_risk"
                            | "native_live_lease"
                            | "foreground_alive"
                    ) {
                        sqlx::query(
                            "UPDATE objectives SET recovery_owner='chat-foreground',lease_expires_at=NULL WHERE id=?",
                        )
                        .bind(&turn.objective.id)
                        .execute(&pool)
                        .await
                        .unwrap();
                        for i in 1..=27 {
                            let failed = i >= 27;
                            if failed && guard != "forged" {
                                let call = format!("native-{i}");
                                let args = serde_json::json!({"command": &command});
                                let dir = tempfile::tempdir().unwrap();
                                let mut ctx = crate::tools::ExecCtx::new(dir.path().to_owned(), None);
                                let mut settings = crate::config::settings::Settings::default();
                                settings.sandbox_mode = crate::config::settings::SandboxMode::Off;
                                ctx.settings = Some(settings);
                                let out = if guard == "not_exited" {
                                    let args = if cfg!(windows) {
                                        serde_json::json!({"command": "Start-Sleep -Seconds 3"})
                                    } else {
                                        serde_json::json!({"command": "sleep 3"})
                                    };
                                    crate::tools::bash::execute_with_timeout(
                                        args,
                                        &ctx,
                                        std::time::Duration::from_millis(10),
                                    )
                                    .await
                                    .unwrap()
                                } else {
                                    crate::tools::bash::execute(args.clone(), &ctx).await.unwrap()
                                };
                                assert_eq!(out.return_code, (guard != "not_exited").then_some(7), "{}", out.content);
                                let mut metadata = out.metadata.unwrap();
                                if guard == "not_exited" {
                                    assert!(metadata.get("native_process_exit").is_none());
                                } else {
                                    assert_eq!(metadata["native_process_exit"]["risk"], "low");
                                }
                                if guard == "high_risk" {
                                    metadata["native_process_exit"]["risk"] = "high".into();
                                }
                                let tool = if guard == "wrong_tool" { "read_file" } else { "bash" };
                                crate::trajectory::record_tool_call_started(
                                    &pool,
                                    &id,
                                    "tool-step",
                                    &call,
                                    tool,
                                    &args,
                                )
                                .await
                                .unwrap();
                                crate::trajectory::record_terminal_tool_outcome(
                                    &pool,
                                    &id,
                                    &call,
                                    "error",
                                    None,
                                    Some(&out.content),
                                    300,
                                )
                                .await
                                .unwrap();
                                crate::trajectory::record_tool_call_metadata(&pool, &id, &call, &metadata)
                                    .await
                                    .unwrap();
                                let trace = crate::trajectory::trace_record_id(&id, &call);
                                let (error, bound): (String, Option<String>) = sqlx::query_as("SELECT error,json_extract(metadata,'$.native_process_exit.trace_id') FROM tool_calls WHERE id=?")
                                .bind(&trace).fetch_one(&pool).await.unwrap();
                                if guard != "not_exited" {
                                    assert!(error.len() < out.content.len() && !error.contains("shell-audit"));
                                }
                                assert_eq!(
                                    bound.as_deref(),
                                    (!matches!(guard, "wrong_tool" | "not_exited")).then_some(trace.as_str())
                                );
                                if guard != "unobserved_exit" {
                                    // Synthetic observation; the shell exit itself cannot reconcile an effect.
                                    sqlx::query("INSERT INTO side_effect_receipts(id,objective_id,revision,action_fingerprint,idempotency_key,status,created_at,observed_at) VALUES (?,?,?,?,?,'reconciled',?,?)")
                                    .bind(&call).bind(&turn.objective.id).bind(turn.objective.revision).bind(&call).bind(&call).bind(now).bind(now).execute(&pool).await.unwrap();
                                    sqlx::query("INSERT INTO tool_recovery_call_links(receipt_id,tool_call_id,created_at) VALUES (?,?,?)")
                                    .bind(&call).bind(&trace).bind(now).execute(&pool).await.unwrap();
                                }
                                continue;
                            }
                            sqlx::query("INSERT INTO tool_calls(id,message_id,tool_name,arguments,result,status,error,duration_ms,created_at) VALUES (?,'tool-step',?,'{}',?,?,?,?,?)")
                            .bind(format!("step-{i}")).bind(if failed {"bash"} else {"read_file"})
                            .bind((!failed).then_some("verified")).bind(if failed {"error"} else {"done"})
                            .bind(failed.then_some("test failed\n[shell-audit] cwd=/synthetic exit_code=101 risk=low"))
                            .bind(300).bind(now).execute(&pool).await.unwrap();
                        }
                    }
                    let setup = match guard {
                        "prefer" => "UPDATE sessions SET model_policy='prefer'; UPDATE model_route_attempts SET policy='prefer'",
                        "partial" => "UPDATE model_route_attempts SET output_started=1",
                        "skipped" => "INSERT INTO model_route_attempts(id,root_turn_id,session_id,endpoint,model,policy,status,created_at,completed_at) SELECT 'skip','r',id,'other','fixture','fixed','skipped',datetime('now'),datetime('now') FROM sessions",
                        "later_success" => "INSERT INTO model_route_attempts(id,root_turn_id,session_id,endpoint,model,policy,status,created_at,completed_at) SELECT 'ok','r',id,'chatgpt','fixture','fixed','succeeded',datetime('now'),datetime('now') FROM sessions",
                        "other_endpoint" => "UPDATE model_route_attempts SET endpoint='other'",
                        "missing_receipt" => "INSERT INTO side_effect_receipts(id,objective_id,revision,action_fingerprint,idempotency_key,status,created_at,observed_at) SELECT 'pending',id,revision,'pending','pending','unknown',1,1 FROM objectives WHERE status='active'",
                        "side_effect" => "UPDATE model_route_attempts SET side_effect_started=1",
                        "new_input" => "INSERT INTO messages(id,session_id,role,content,created_at) SELECT 'new',id,'user','next',9999999999999 FROM sessions",
                        "recovery" => "UPDATE objectives SET next_observation_at=9999999999999",
                        "waiting" => "UPDATE thin_session_state SET state='waiting_user',question='permission'",
                        "pending_tool" => "UPDATE tool_calls SET status='pending'",
                        "background" => "CREATE TABLE IF NOT EXISTS background_tasks(session_id TEXT,status TEXT,wake_state TEXT); INSERT INTO background_tasks(session_id,status,wake_state) SELECT id,'running','none' FROM sessions",
                        "takeover" | "native_live_lease" => "UPDATE objectives SET lease_owner='other',lease_expires_at=9999999999999",
                        "other_failure" => "UPDATE thin_session_state SET failure_signature='unrelated'",
                        _ => "SELECT 1",
                    };
                    sqlx::raw_sql(setup).execute(&pool).await.unwrap();
                    if guard == "wake" {
                        crate::agent::usage_windows::model_wait::record(
                            &pool, &id, "fixture model unavailable", Some(now + 60_000),
                        ).await.unwrap();
                    }
                    let registered = matches!(guard, "foreground_mixed" | "foreground_alive" | "product_exit");
                    if registered {
                        crate::register_session_executor(&id, &control);
                    }
                    settle_chat_run_control(&pool, &control.run_instance_id).await.unwrap();
                    if registered {
                        assert_ne!(thin_state::load(&pool, &id).await.unwrap().unwrap().state.as_str(), "ended");
                        if matches!(guard, "foreground_mixed" | "product_exit") {
                            crate::unregister_session_executor(&id, &control);
                        }
                    }
                    assert!(sqlx::query_scalar::<_,bool>("SELECT status='completed' AND settled_at IS NOT NULL FROM chat_run_controls WHERE run_instance_id=?").bind(&control.run_instance_id).fetch_one(&pool).await.unwrap());
                    let closed = matches!(
                        guard,
                        "prefer"
                            | "partial"
                            | "skipped"
                            | "product_exit"
                            | "only_exit"
                            | "no_tools"
                            | "expired"
                            | "foreground_mixed"
                    );
                    let event = released_timeout_event(&pool, &control.run_instance_id).await.unwrap();
                    assert_eq!(event.is_some(), closed, "{guard}");
                    if let Some(StreamEvent::TurnSettled { run_instance_id, root_turn_id, objective_id, status }) =
                        event
                    {
                        assert_eq!(run_instance_id, control.run_instance_id);
                        assert_eq!(root_turn_id.as_deref(), Some("r"));
                        assert_eq!(objective_id.as_ref(), Some(&turn.objective.id));
                        assert_eq!(status, "system_incident");
                        assert!(released_timeout_event(&pool, &control.run_instance_id).await.unwrap().is_none());
                    }
                    let saved = thin_state::load(&pool, &id).await.unwrap().unwrap();
                    if product_dir.is_some() {
                        let receipts: Vec<String> =
                            sqlx::query_scalar("SELECT status FROM side_effect_receipts WHERE objective_id=?")
                                .bind(&turn.objective.id)
                                .fetch_all(&pool)
                                .await
                                .unwrap();
                        let pending: i64 = sqlx::query_scalar(
                            "SELECT count(*) FROM permission_intents WHERE session_id=? AND status='pending'",
                        )
                        .bind(&id)
                        .fetch_one(&pool)
                        .await
                        .unwrap();
                        assert_eq!(pending, 0);
                        assert!(receipts.is_empty(), "unexpected product receipts: {receipts:?}");
                        use crate::agent::thin_restart::ResumeOrigin;
                        let after_grace = Utc::now().timestamp_millis() + 24 * 60 * 60 * 1_000;
                        for origin in [ResumeOrigin::Startup, ResumeOrigin::Heartbeat, ResumeOrigin::ModelAvailability]
                        {
                            let candidates = origin.candidates(&pool, after_grace, |_| false).await.unwrap();
                            assert!(!candidates.contains(&id), "{} admitted a stopped run", origin.label());
                        }
                        assert!(crate::agent::thin_restart::claim_restart(&pool, &id, "r").await.unwrap().is_none());
                        assert!(sqlx::query_scalar::<_, bool>("SELECT o.status='legacy_orphan' AND t.completed_at IS NOT NULL AND t.terminal_reason IS NOT NULL FROM objectives o JOIN chat_turn_state t ON t.objective_id=o.id WHERE o.id=? AND t.root_turn_id='r'")
                        .bind(&turn.objective.id).fetch_one(&pool).await.unwrap());
                        let observed = thin_derive::refresh(&pool, &id).await.unwrap();
                        assert_eq!(
                            observed.state.as_str(),
                            "ended",
                            "public projection must not show a stopped executor as running"
                        );
                    }
                    assert_eq!(saved.state.as_str() == "ended", closed, "{guard}");
                    assert_eq!(sqlx::query_scalar::<_,bool>("SELECT completed_at IS NOT NULL AND terminal_reason IS NOT NULL FROM chat_turn_state WHERE root_turn_id='r'").fetch_one(&pool).await.unwrap(),closed,"{guard}");
                    if !closed && !live {
                        continue;
                    }
                    let queried = thin_derive::refresh(&pool, &id).await.unwrap();
                    assert!(crate::agent::dispatch::load_delivery_receipt(&pool, &id, "r", "test")
                        .await
                        .unwrap()
                        .is_none());
                    if live {
                        assert_eq!(saved.state.as_str(), "running");
                        assert_eq!(queried.state.as_str(), "running");
                    }
                    if closed {
                        assert_eq!(saved.failure_signature.as_deref(), Some("provider_failed"));
                        assert_eq!(queried.state.as_str(), "ended");
                        assert!(queried.wake_source.is_none());
                        assert!(matches!(crate::agent::turn_view::read(&pool, &id).await.unwrap(),
                        crate::agent::turn_view::TurnView::Ended { reason } if reason.contains("超时")));
                        assert!(sqlx::query_scalar::<_, bool>(
                            "SELECT content LIKE '%超时%' FROM messages WHERE id='r:model-unavailable'"
                        )
                        .fetch_one(&pool)
                        .await
                        .unwrap());
                    }
                }
            }
        }
    }

    async fn dispatch_rounds(legacy: bool, reject: bool) {
        use crate::agent::{thin_state, model_transport::tests::fixture_dispatch_round};
        use crate::commands::session::{dispatch_identity, materialize_session_and_first_message};
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::storage::db::connect(&format!("sqlite://{}?mode=rwc", dir.path().join("rounds.db").display())).await.unwrap();
        let (id, first) = dispatch_identity("first-request");
        let session = if legacy { format!("{}{id}", crate::agent::dispatch_subscription_policy::SESSION_PREFIX) } else { id };
        let cwd = dir.path().to_str().unwrap();
        for text in ["test", "test", "conflict"] {
            let result = materialize_session_and_first_message(&pool, &session, "project", cwd, "chatgpt", "fixture", "fixed", &first, text, 1).await;
            assert_eq!(result.is_ok(), text == "test");
        }
        for (root, text) in [(first.as_str(), "test"), ("next-root", "continue")] {
            let control = crate::ChatRunControl::pending();
            let turn = admit_persisted_chat_turn_with_origin(&pool, &control, &session, Some(root), text, crate::agent::objective::TurnOrigin::User).await.unwrap();
            assert_eq!(turn.root_turn_id, root);
            let receipt = crate::agent::dispatch::load_delivery_receipt;
            assert!(receipt(&pool, &session, root, text).await.unwrap().is_some());
            let result = fixture_dispatch_round(pool.clone(), &session, root, reject, false).await;
            if reject {
                let reason = result.unwrap_err();
                assert!(reason.contains("invalid subscription route"));
                let failure = thin_state::settle_error(&pool, &session, root, &reason).await.unwrap();
                assert!(receipt(&pool, &session, root, text).await.unwrap().is_none());
                thin_state::close_objective(&pool, &turn.objective.id, &failure).await.unwrap();
            } else {
                let reply = result.unwrap();
                assert_eq!(reply, "verified-local-answer");
                sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES (?,?,'assistant',?,?)")
                    .bind(format!("answer-{root}")).bind(&session).bind(&reply).bind(Utc::now().timestamp_millis()).execute(&pool).await.unwrap();
                let outcome = codefactory_agent_loop::run::RunOutcome {
                    final_message_id: Some(format!("answer-{root}")), final_text: reply,
                    completion_evidence: Default::default(), input_tokens: 0, output_tokens: 0,
                    stop_reason: codefactory_agent_loop::run::StopReason::Finished,
                };
                apply_chat_objective_outcome(&pool, &turn.objective.id, turn.objective.revision, root, &outcome, None).await.unwrap();
            }
            settle_chat_run_control(&pool, &control.run_instance_id).await.unwrap();
            assert_eq!(receipt(&pool, &session, root, text).await.unwrap().is_some(), !reject);
            assert_eq!(receipt(&pool, &session, &first, "test").await.unwrap().is_some(), !reject);
            assert!(receipt(&pool, &session, root, "wrong").await.unwrap().is_none());
            let state = thin_state::load(&pool, &session).await.unwrap().unwrap();
            assert_eq!(state.state.as_str(), "ended");
            assert_eq!(state.failure_signature.is_some(), reject);
            let active: i64 = sqlx::query_scalar("SELECT count(*) FROM chat_run_controls WHERE session_id=? AND status='active'").bind(&session).fetch_one(&pool).await.unwrap();
            assert_eq!(active, 0);
            if reject { break; }
        }
    }

    #[tokio::test]
    async fn subscription_dispatch_manual_and_followup() { dispatch_rounds(false, false).await; }

    #[tokio::test]
    async fn subscription_dispatch_legacy_and_followup() { dispatch_rounds(true, false).await; }

    #[tokio::test]
    async fn subscription_dispatch_invalid_route_settles() { dispatch_rounds(true, true).await; }

    #[tokio::test]
    async fn subscription_dispatch_denial_is_terminal() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::storage::db::connect(&format!("sqlite://{}?mode=rwc", dir.path().join("dispatch.db").display())).await.unwrap();
        let session = format!("{}{}", crate::agent::dispatch_subscription_policy::SESSION_PREFIX, uuid::Uuid::new_v4());
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,endpoint_id,model_policy,created_at,updated_at,delivery_mode) VALUES (?,'synthetic',?,'fixture','chatgpt','fixed',1,1,'thin')")
            .bind(&session).bind(dir.path().to_string_lossy().as_ref()).execute(&pool).await.unwrap();
        let control = crate::ChatRunControl::pending();
        let turn = admit_persisted_chat_turn_with_origin(&pool, &control, &session, Some("denied-root"), "test", crate::agent::objective::TurnOrigin::User).await.unwrap();
        let failure = crate::agent::thin_state::settle_error(&pool, &session, &turn.root_turn_id, "CF-DOT-001: durable provider ownership required").await.unwrap();
        crate::agent::thin_state::close_objective(&pool, &turn.objective.id, &failure).await.unwrap();
        settle_chat_run_control(&pool, &control.run_instance_id).await.unwrap();
        let saved = crate::agent::thin_state::load(&pool, &session).await.unwrap().unwrap();
        assert_eq!(saved.state.as_str(), "ended");
        assert!(saved.failure_signature.is_some());
        assert!(saved.wake_source.is_none());
        let open: i64 = sqlx::query_scalar("SELECT count(*) FROM chat_turn_state WHERE session_id=? AND completed_at IS NULL").bind(&session).fetch_one(&pool).await.unwrap();
        assert_eq!(open, 0);
    }

    #[tokio::test]
    async fn m304b_real_background_task_uses_millisecond_deadline_and_expires() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("m304b.db").display());
        let pool = crate::storage::db::connect(&url).await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('m304b','synthetic',?,'model',1,1,'thin')")
            .bind(dir.path().to_string_lossy().as_ref()).execute(&pool).await.unwrap();
        let original = crate::ChatRunControl::pending();
        let first = admit_persisted_chat_turn_with_origin(
            &pool,
            &original,
            "m304b",
            Some("m304b-root"),
            "等待后台任务",
            crate::agent::objective::TurnOrigin::User,
        ).await.unwrap();
        settle_chat_run_control(&pool, &original.run_instance_id).await.unwrap();
        let objective = first.objective;
        #[cfg(unix)]
        let command = "sleep 60";
        #[cfg(windows)]
        let command = "Start-Sleep -Seconds 60";
        let started = crate::agent::background_tasks::start(
            &pool,
            crate::agent::background_tasks::StartRequest {
                session_id: "m304b".into(), root_turn_id: Some("m304b-root".into()),
                cwd: dir.path().to_path_buf(), output_dir: dir.path().join("logs"),
                command: command.into(), source: crate::agent::background_tasks::TaskSource::AgentDecided,
                timeout_sec: Some(120),
            },
        ).await.unwrap();
        let task = crate::agent::background_tasks::get(&pool, &started.id).await.unwrap().unwrap();
        assert!(task.created_at > 1_000_000_000_000, "real start must persist epoch milliseconds");

        crate::commands::liveness_store::project_unfinished_objectives(&pool, task.created_at).await.unwrap();
        let deadline: i64 = sqlx::query_scalar(
            "SELECT deadline_at FROM session_liveness_leases WHERE session_id='m304b'",
        ).fetch_one(&pool).await.unwrap();
        assert_eq!(deadline, task.created_at + 120_000);
        assert!(crate::commands::liveness_store::scan_liveness_violations(&pool, deadline).await.unwrap().is_empty());
        let recovered = crate::commands::liveness_store::scan_liveness_violations(&pool, deadline + 1).await.unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].objective_id.as_deref(), Some(objective.id.as_str()));
        let event: (String, String) = sqlx::query_as(
            "SELECT violation_kind,detail_code FROM session_liveness_events WHERE session_id='m304b'",
        ).fetch_one(&pool).await.unwrap();
        assert_eq!(event, ("deadline_exceeded".into(), "liveness_deadline_exceeded".into()));
        crate::agent::background_tasks::stop(&pool, "m304b", &started.id).await.unwrap();
        pool.close().await;
    }

    #[tokio::test]
    async fn m304b_restart_wake_admission_starts_a_new_turn() {
        let pool = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('m304b-wake','synthetic','/synthetic','model',1,1,'thin')")
            .execute(&pool).await.unwrap();
        let original = crate::ChatRunControl::pending();
        let first = admit_persisted_chat_turn_with_origin(
            &pool,
            &original,
            "m304b-wake",
            None,
            "等待外部条件",
            crate::agent::objective::TurnOrigin::User,
        ).await.unwrap();
        settle_chat_run_control(&pool, &original.run_instance_id).await.unwrap();
        sqlx::query("UPDATE chat_turn_state SET phase='waiting',status='waiting',completed_at=NULL WHERE root_turn_id=?")
            .bind(&first.root_turn_id).execute(&pool).await.unwrap();
        sqlx::query("CREATE TABLE IF NOT EXISTS thin_external_observations(session_id TEXT PRIMARY KEY,pr_number INTEGER NOT NULL,ceiling TEXT NOT NULL,observed_at INTEGER NOT NULL DEFAULT 0,completed_reason TEXT,closeout_queued INTEGER NOT NULL DEFAULT 0,merged_at INTEGER)")
            .execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO thin_external_observations(session_id,pr_number,ceiling) VALUES ('m304b-wake',1133,'ThroughMerge')")
            .execute(&pool).await.unwrap();
        crate::agent::thin_state::save(
            &pool,
            "m304b-wake",
            &crate::agent::thin_state::ThinState {
                state: crate::agent::thin_state::SessionState::WaitingWake,
                waiting_for: Some("后台任务".into()),
                wake_source: Some("系统 PR 监视订阅 PR#1133".into()),
                ..crate::agent::thin_state::ThinState::running()
            },
        ).await.unwrap();

        let resumed = crate::ChatRunControl::pending();
        let receipt = admit_persisted_chat_turn_with_origin(
            &pool,
            &resumed,
            "m304b-wake",
            None,
            "后台任务因应用重启中断，请核对事实后继续",
            crate::agent::objective::TurnOrigin::SystemWake,
        ).await.unwrap();
        assert_ne!(receipt.root_turn_id, first.root_turn_id);
        let turn: (String, String, Option<i64>) = sqlx::query_as(
            "SELECT phase,status,completed_at FROM chat_turn_state WHERE root_turn_id=?",
        ).bind(&receipt.root_turn_id).fetch_one(&pool).await.unwrap();
        assert_eq!(turn, ("planning".into(), "active".into(), None));
        let run_status: String = sqlx::query_scalar(
            "SELECT status FROM chat_run_controls WHERE run_instance_id=? AND root_turn_id=?",
        ).bind(&resumed.run_instance_id).bind(&receipt.root_turn_id).fetch_one(&pool).await.unwrap();
        assert_eq!(run_status, "active");
        assert_eq!(crate::agent::thin_state::load(&pool, "m304b-wake").await.unwrap().unwrap().state,
            crate::agent::thin_state::SessionState::Running);
    }

    #[tokio::test]
    async fn dot046_local_schedule_is_settled_without_model_or_worker() {
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        let pm = crate::commands::pm_runtime::ensure_project_pm(&db, "/synthetic", "offline", "standard", 2).await.unwrap();
        let control = crate::ChatRunControl::pending();
        let admission = admit_persisted_chat_turn_with_origin(
            &db, &control, &pm.session_id, None, "每个工作日早上9点发一份周报",
            crate::agent::objective::TurnOrigin::User
        ).await.unwrap();
        assert!(admission.already_settled, "scheduling must not enter the model or dispatch a worker");
        assert_eq!(admission.objective.status, crate::agent::objective::ObjectiveStatus::Completed);
        let (plans, workers, replies): (i64,i64,i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM pm_report_plans WHERE frequency='weekdays' AND enabled=1 AND next_at>0),
                    (SELECT count(*) FROM pm_work_items),
                    (SELECT count(*) FROM messages WHERE role='assistant' AND content = '已安排好。每个工作日 09:00 我会把周报发到这个对话里。')"
        ).fetch_one(&db).await.unwrap();
        assert_eq!((plans, workers, replies), (1, 0, 1));
        settle_chat_run_control(&db, &control.run_instance_id).await.unwrap();
        let edit = crate::ChatRunControl::pending();
        let follow_up = admit_persisted_chat_turn_with_origin(
            &db, &edit, &pm.session_id, None, "每周一 08:30 发周报",
            crate::agent::objective::TurnOrigin::Orchestrator
        ).await.unwrap();
        assert!(follow_up.already_settled);
        let saved: (String, String, String) = sqlx::query_as(
            "SELECT p.frequency,p.time,m.role FROM pm_report_plans p JOIN messages m ON m.id=p.ack_message_id WHERE p.session_id=?"
        ).bind(&pm.session_id).fetch_one(&db).await.unwrap();
        assert_eq!(saved, ("monday".into(), "08:30".into(), "assistant".into()));
        settle_chat_run_control(&db, &edit.run_instance_id).await.unwrap();
        let wake = crate::ChatRunControl::pending();
        let ignored = admit_persisted_chat_turn_with_origin(
            &db, &wake, &pm.session_id, None, "每天上午10点发周报",
            crate::agent::objective::TurnOrigin::SystemWake
        ).await;
        assert!(matches!(ignored,Err(AppError::Other(msg)) if msg.contains("no unfinished objective")));
        let count:i64=sqlx::query_scalar("SELECT count(*) FROM pm_report_plans WHERE frequency='monday'").fetch_one(&db).await.unwrap();
        assert_eq!(count,1);
    }

    #[tokio::test]
    async fn dot032b_wait_with_allocated_workspace() {
        use crate::util::no_window::NoWindow;
        use crate::commands::pm_runtime as pm;
        for case in ["closed", "closed_effect", "clean", "dirty", "lease", "effect", "task", "approval", "background", "revoked", "conflict"] {
            let repo = tempfile::tempdir().unwrap();
            let git = |args: &[&str]| {
                let out = std::process::Command::new("git").no_window().current_dir(repo.path()).args(args).output().unwrap();
                assert!(out.status.success(), "{:?}", out.stderr);
                String::from_utf8(out.stdout).unwrap().trim().to_owned()
            };
            git(&["init", "-b", "fixture"]);
            git(&["-c","user.name=fixture","-c","user.email=test@example.invalid","commit","--allow-empty","-m","base"]);
            let base = git(&["rev-parse", "HEAD"]);
            let path = repo.path().to_str().unwrap();
            let pool = crate::storage::db::connect("sqlite::memory:").await.unwrap();
            let id = pm::ensure_project_pm(&pool, path, "model", "standard", 2).await.unwrap().session_id;
            sqlx::query("UPDATE sessions SET delivery_mode='legacy'").execute(&pool).await.unwrap();
            let control = crate::ChatRunControl::pending();
            let old = admit_persisted_chat_turn_with_origin(&pool, &control, &id, None, "fixture", crate::agent::objective::TurnOrigin::Orchestrator).await.unwrap();
            settle_chat_run_control(&pool, &control.run_instance_id).await.unwrap();
            assert!(crate::agent::execution_workspace::untouched_router_workspace(repo.path(), "fixture", &base));
            sqlx::query("UPDATE objectives SET status='waiting_system',decision_type='waiting',failure_code='completion_blocker_not_recorded',kind='local_mutation',request_key=NULL,recovery_owner=NULL,remediation_id=NULL,next_observation_at=NULL,lease_owner=NULL,requires_user_action=0,output_started=1,side_effect_started=?,autonomous_completion=1").bind(case=="effect").execute(&pool).await.unwrap();
            sqlx::query("INSERT INTO execution_workspaces(id,objective_id,session_id,repo_identity,repo_root,git_common_dir,worktree_path,worktree_identity,branch_name,base_ref,base_sha,head_sha,state,lease_owner,lease_expires_at,created_at,updated_at) VALUES ('ws',?,?,'repo',?,?,?,'ws','fixture','HEAD',?,?,'active','old',?,1,1)")
                .bind(&old.objective.id).bind(&id).bind(path).bind(repo.path().join(".git").to_string_lossy().as_ref()).bind(path).bind(&base).bind(&base).bind(if case=="lease" {i64::MAX} else {1}).execute(&pool).await.unwrap();
            let item = pm::create_work_item(&pool,&id,path,"history","fixture",Some("fixture"),None,1).await.unwrap();
            if case!="task" { sqlx::query("UPDATE pm_work_items SET status='failed' WHERE id=?").bind(item.id).execute(&pool).await.unwrap(); }
            match case {
                "revoked" => { sqlx::query("INSERT INTO delivery_stop_fences(session_id,reason,stopped_at_ms) VALUES (?,'revoked',1)").bind(&id).execute(&pool).await.unwrap(); },
                "conflict" => { sqlx::raw_sql("CREATE TRIGGER stale_router BEFORE UPDATE OF status ON objectives WHEN NEW.status='legacy_orphan' BEGIN SELECT RAISE(IGNORE); END").execute(&pool).await.unwrap(); },
                "dirty" => std::fs::write(repo.path().join("untracked"),"change").unwrap(),
                "approval" => { sqlx::query("UPDATE objectives SET status='waiting_authorization',decision_type='authorization_required',request_key='fixture',requires_user_action=1").execute(&pool).await.unwrap(); },
                "background" => { sqlx::raw_sql("CREATE TABLE IF NOT EXISTS background_tasks(session_id TEXT,status TEXT); INSERT INTO background_tasks(session_id,status) SELECT id,'running' FROM sessions").execute(&pool).await.unwrap(); },
                _ => {}
            }
            if case=="clean" {
                let facts: (String,String,String,i64,i64,i64) = sqlx::query_as("SELECT s.delivery_mode,p.project_identity,c.status,c.settled_at IS NOT NULL,(SELECT count(*) FROM pm_decisions WHERE status='pending'),(SELECT count(*) FROM side_effect_receipts) FROM sessions s JOIN project_pm_sessions p ON s.id=p.session_id JOIN chat_run_controls c ON c.session_id=s.id").fetch_one(&pool).await.unwrap();
                assert_eq!(facts,("legacy".into(),"local-router".into(),"completed".into(),1,0,0));
            }
            if case.starts_with("closed") {
                sqlx::query("UPDATE execution_workspaces SET state='closed',lease_owner=NULL,lease_expires_at=NULL").execute(&pool).await.unwrap();
                sqlx::query("UPDATE objectives SET side_effect_started=?").bind(case=="closed_effect").execute(&pool).await.unwrap();
                assert!(admit_persisted_chat_turn(&pool,&crate::ChatRunControl::pending(),&id,Some(&old.root_turn_id),"fixture").await.is_err());
            }
            let fresh = crate::ChatRunControl::pending();
            let result = admit_persisted_chat_turn(&pool,&fresh,&id,None,"咨询").await;
            if case=="closed_effect" {
                assert!(result.unwrap_err().to_string().contains("MANAGED_WORKSPACE_ARCHIVED"));
                continue;
            }
            if case == "conflict" {
                assert!(result.err().unwrap().to_string().contains("revision conflict"));
                assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM chat_turn_state").fetch_one(&pool).await.unwrap(),1);
                assert_eq!(sqlx::query_scalar::<_,String>("SELECT status FROM objectives").fetch_one(&pool).await.unwrap(),"waiting_system");
                continue;
            }
            let new = result.unwrap();
            let safe_chat = matches!(case,"clean"|"closed");
            assert_eq!(old.objective.id != new.objective.id, safe_chat, "{case}");
            if safe_chat {
                assert_eq!(new.objective.kind,crate::agent::objective::ObjectiveKind::Informational);
                let reason: String = sqlx::query_scalar("SELECT terminal_reason FROM chat_turn_state WHERE root_turn_id=? AND objective_revision=(SELECT revision FROM objectives WHERE id=?)")
                    .bind(&old.root_turn_id).bind(&old.objective.id).fetch_one(&pool).await.unwrap();
                assert_eq!(reason, "superseded_by_user_reprompt");
                use codefactory_agent_loop::run::{RunOutcome, StopReason};
                let answer = RunOutcome { final_text:"fixture".into(), final_message_id:None, completion_evidence:Default::default(), input_tokens:0, output_tokens:0, stop_reason:StopReason::Finished };
                sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('reply',?,'assistant','fixture',?)").bind(&id).bind(Utc::now().timestamp_millis()).execute(&pool).await.unwrap();
                apply_chat_objective_outcome(&pool,&new.objective.id,new.objective.revision,&new.root_turn_id,&answer,None).await.unwrap();
                settle_chat_run_control(&pool,&fresh.run_instance_id).await.unwrap();
                let next = admit_persisted_chat_turn(&pool,&crate::ChatRunControl::pending(),&id,None,"下一条").await.unwrap();
                assert_ne!(next.objective.id,old.objective.id);
                assert_ne!(next.objective.id,new.objective.id);
                assert_eq!(next.objective.kind,crate::agent::objective::ObjectiveKind::Informational);
                assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM objective_events WHERE objective_id=? AND event_type='status_transition' AND status='legacy_orphan' AND json_extract(detail_json,'$.previous_status')='waiting_system'").bind(&old.objective.id).fetch_one(&pool).await.unwrap(),1);
                assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM chat_run_controls WHERE objective_id=?").bind(&old.objective.id).fetch_one(&pool).await.unwrap(),1);
            }
            assert_eq!(sqlx::query_scalar::<_,String>("SELECT objective_id FROM execution_workspaces").fetch_one(&pool).await.unwrap(),old.objective.id);
        }
    }

    #[tokio::test]
    async fn dot032b_router_chat_admission() {
        use crate::commands::pm_runtime as pm;
        for legacy in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let pool = crate::storage::db::connect(&format!("sqlite://{}?mode=rwc", dir.path().join("fixture.db").display())).await.unwrap();
            pm::ensure_schema(&pool).await.unwrap();
            if legacy {
                sqlx::raw_sql("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,kind,delivery_mode) VALUES ('old','fixture','/synthetic','model',1,1,'project_pm','legacy');
                    INSERT INTO project_pm_sessions(project_identity,project_path,session_id,permission_mode,created_at,updated_at) VALUES ('fixture','/synthetic','old','standard',1,1);").execute(&pool).await.unwrap();
                pm::migrate_local_router(&pool).await.unwrap();
            }
            let id = pm::ensure_project_pm(&pool, dir.path().to_str().unwrap(), "model", "standard", 2).await.unwrap().session_id;
            if legacy { assert_eq!(id, "old"); }
            let control = crate::ChatRunControl::pending();
            let turn = admit_persisted_chat_turn(&pool, &control, &id, None, "你好").await.unwrap();
            assert_eq!(turn.objective.kind, crate::agent::objective::ObjectiveKind::Informational);
            use codefactory_agent_loop::run::{RunOutcome, StopReason};
            let outcome = RunOutcome {
                final_text: "你好！".into(), final_message_id: None,
                completion_evidence: Default::default(), input_tokens: 0, output_tokens: 0,
                stop_reason: StopReason::Finished,
            };
            sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('answer',?,'assistant',?,?)").bind(&id).bind(&outcome.final_text).bind(Utc::now().timestamp_millis()).execute(&pool).await.unwrap();
            let settled = apply_chat_objective_outcome(&pool, &turn.objective.id, turn.objective.revision, &turn.root_turn_id, &outcome, None).await.unwrap();
            settle_chat_run_control(&pool, &control.run_instance_id).await.unwrap();
            assert_eq!(settled.failure_code, None);
            let state = crate::agent::thin_derive::refresh(&pool, &id).await.unwrap();
            assert_eq!(state.state, crate::agent::thin_state::SessionState::Ended);
            assert!(state.wake_source.is_none() && state.question.is_none());
            let next = admit_persisted_chat_turn(&pool, &crate::ChatRunControl::pending(), &id, None, "项目数字人能做什么？").await.unwrap();
            assert_ne!(turn.objective.id, next.objective.id);
        }
    }

    #[tokio::test]
    async fn m252_busy_setup_preserves_message_without_a_timer() {
        use crate::agent::thin_state;
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("workspace.db").display());
        let pool = crate::storage::db::connect(&url).await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('m252','synthetic','/synthetic','model',1,1,'thin')").execute(&pool).await.unwrap();
        let control = crate::ChatRunControl::pending();
        let admission = admit_persisted_chat_turn_with_origin(&pool, &control, "m252", None, "synthetic retained request", crate::agent::objective::TurnOrigin::User).await.unwrap();
        let error = setup_failure_reason(&AppError::Other("MANAGED_WORKSPACE_UNAVAILABLE: repository workspace allocation is owned by another live process".into()));
        converge_aborted_chat_setup(&pool, &control, "m252", Some(&error)).await.unwrap();
        let state = thin_state::load(&pool, "m252").await.unwrap().unwrap();
        assert_eq!(state.state, thin_state::SessionState::Ended);
        assert!(state.question.is_none());
        let reason = state.reason.as_deref().unwrap();
        assert!(reason.contains("工作区分配锁") && !reason.contains("凭据"));
        let messages: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE session_id='m252' AND role='user' AND content='synthetic retained request'").fetch_one(&pool).await.unwrap();
        assert_eq!(messages, 1);
        assert_eq!(crate::agent::retired_schedule_fixture::pending_count(&pool, "m252").await, 0);
        for attempt in 2..=3 {
            let next = crate::ChatRunControl::pending();
            admit_persisted_chat_turn_with_origin(&pool, &next, "m252", None, "请重试工作区分配", crate::agent::objective::TurnOrigin::User).await.unwrap();
            converge_aborted_chat_setup(&pool, &next, "m252", Some(&error)).await.unwrap();
            let state = thin_state::load(&pool, "m252").await.unwrap().unwrap();
            assert_eq!(state.consecutive_failures, attempt);
            assert_eq!(state.state, thin_state::SessionState::Ended);
            assert!(state.question.is_none());
            assert!(state.reason.as_deref().unwrap().contains("工作区分配锁"));
        }
        let completed: Option<i64> = sqlx::query_scalar("SELECT completed_at FROM chat_turn_state WHERE session_id='m252' ORDER BY updated_at DESC LIMIT 1").fetch_one(&pool).await.unwrap();
        assert!(completed.is_some(), "bounded workspace failure must terminalize its turn receipt");
        let state = crate::agent::thin_derive::refresh(&pool, "m252").await.unwrap();
        assert_eq!(state.state, thin_state::SessionState::Ended);
        assert!(!admission.root_turn_id.is_empty());
    }


    #[tokio::test]
    async fn m173_missing_credentials_is_visible_user_wait_not_orphan() {
        let pool = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('m173-auth','synthetic','/synthetic','model',1,1,'thin')").execute(&pool).await.unwrap();
        let control = crate::ChatRunControl::pending();
        let admission = admit_persisted_chat_turn_with_origin(&pool, &control, "m173-auth", None, "开始修复", crate::agent::objective::TurnOrigin::User).await.unwrap();
        let reason = "所有可用模型端点均不可用：没有配置任何模型端点，请配置凭据";
        let settled = converge_aborted_chat_setup(&pool, &control, "m173-auth", Some(reason)).await.unwrap().unwrap();
        assert_eq!(settled.objective.status.as_str(), "active");
        let state = crate::agent::thin_derive::refresh(&pool, "m173-auth").await.unwrap();
        assert_eq!(state.state, crate::agent::thin_state::SessionState::Ended);
        assert!(state.question.is_none());
        assert!(state.reason.as_deref().unwrap().contains("凭据"));
        let turn: (String, Option<i64>) = sqlx::query_as("SELECT status,completed_at FROM chat_turn_state WHERE root_turn_id=?").bind(&admission.root_turn_id).fetch_one(&pool).await.unwrap();
        assert_eq!(turn.0, "finalizing");
        assert!(turn.1.is_some());
        let status: String = sqlx::query_scalar("SELECT status FROM chat_run_controls WHERE run_instance_id=?").bind(&control.run_instance_id).fetch_one(&pool).await.unwrap();
        assert_eq!(status, "completed");
    }

    fn dot018b_drain_observed(settled: bool, child_joined: bool) -> bool {
        settled && child_joined
    }

    #[tokio::test]
    async fn dot018b_exit_before_owner_transfer() {
        let runs: crate::ChatCancelMap = Default::default();
        let reserved = std::sync::atomic::AtomicBool::new(false);
        let old = Arc::new(crate::ChatRunControl::pending());
        let next = Arc::new(crate::ChatRunControl::pending());
        let dir = tempfile::tempdir_in(".").unwrap();
        let mut seq = 0;
        let mut observe = |phase: &str| {
            seq += 1;
            println!("dot018b fixture=single_child seq={seq} phase={phase}");
        };
        let session = "synthetic-dot018b-owner";
        admit_chat_run(&runs, &reserved, session, old.clone()).await.unwrap();
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        register_chat_run_control(&db, &old, session).await.unwrap();
        let (release, hold) = tokio::sync::oneshot::channel::<()>();
        observe("old_owned");
        let (started, ready) = tokio::sync::oneshot::channel::<()>();
        let marker = dir.path().join("active");
        let held = marker.clone();
        let owner = old.clone();
        let child = supervise_chat_task(async move {
            Ok::<_, AppError>(tokio::spawn(async move {
                std::fs::write(&held, []).unwrap();
                started.send(()).unwrap();
                hold.await.unwrap();
                std::fs::remove_file(held).unwrap();
                owner
            }))
        }).await.unwrap();
        observe("parent_joined");
        ready.await.unwrap();
        assert!(marker.try_exists().unwrap());
        settle_chat_run_control(&db, &old.run_instance_id).await.unwrap();
        let settled: bool = sqlx::query_scalar(
            "SELECT status='completed' AND settled_at IS NOT NULL FROM chat_run_controls WHERE run_instance_id=?",
        ).bind(&old.run_instance_id).fetch_one(&db).await.unwrap();
        assert!(settled && !child.is_finished());
        assert!(!dot018b_drain_observed(settled, false), "settled while child still held");
        assert!(admit_chat_run(&runs, &reserved, session, next.clone()).await.is_err());
        observe("settled_child_live_admission_rejected");
        release.send(()).unwrap();
        let joined = child.await.unwrap();
        assert!(!marker.try_exists().unwrap());
        assert!(Arc::ptr_eq(&old, &joined));
        assert!(dot018b_drain_observed(settled, Arc::ptr_eq(&old, &joined)));
        assert!(Arc::ptr_eq(&runs.lock().await[session], &old));
        observe("old_child_joined");
        clear_chat_running_if_current(&runs, session, &old).await;
        assert!(!runs.lock().await.contains_key(session));
        observe("old_released");
        admit_chat_run(&runs, &reserved, session, next.clone()).await.unwrap();
        clear_chat_running_if_current(&runs, session, &old).await;
        assert!(Arc::ptr_eq(&runs.lock().await[session], &next));
        observe("new_owned_after_late_cleanup");
        clear_chat_running_if_current(&runs, session, &next).await;
        db.close().await;
    }

    #[tokio::test]
    async fn live_executor_without_durable_registration_survives_three_ticks() {
        let pool = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('live-no-row','synthetic','/synthetic','model',1,1,'thin')")
            .execute(&pool).await.unwrap();
        let runs: crate::ChatCancelMap = Default::default();
        let reserved = std::sync::atomic::AtomicBool::new(false);
        let control = Arc::new(crate::ChatRunControl::pending());
        admit_chat_run(&runs, &reserved, "live-no-row", control.clone()).await.unwrap();
        for _phase in ["admission", "model_wait", "tool_wait"] {
            let state = crate::agent::thin_derive::refresh(&pool, "live-no-row").await.unwrap();
            assert_eq!(state.state, crate::agent::thin_state::SessionState::Running);
            assert!(!control.cancel.load(Ordering::SeqCst));
            let candidates = crate::agent::thin_restart::running_without_executor(
                &pool, Utc::now().timestamp_millis(), 0,
                |id| runs.try_lock().unwrap().contains_key(id),
            ).await.unwrap();
            assert!(candidates.is_empty());
        }
        sqlx::query("INSERT INTO chat_session_cancel_intents(session_id,status,requested_at,updated_at) VALUES ('live-no-row','requested',?,?)")
            .bind(Utc::now().timestamp_millis()).bind(Utc::now().timestamp_millis())
            .execute(&pool).await.unwrap();
        assert_eq!(crate::agent::thin_derive::refresh(&pool, "live-no-row").await.unwrap().state,
            crate::agent::thin_state::SessionState::Ended,
            "a live task unwinding after stop must not reopen the session");
        clear_chat_running_if_current(&runs, "live-no-row", &control).await;
        drop(control);
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('live-answer','live-no-row','assistant','Synthetic answer',?)")
            .bind(Utc::now().timestamp_millis()).execute(&pool).await.unwrap();
        let state = crate::agent::thin_derive::refresh(&pool, "live-no-row").await.unwrap();
        assert_eq!(state.state, crate::agent::thin_state::SessionState::Ended);
        assert!(state.reason.as_deref().unwrap().starts_with("cancelled"));
    }


    #[tokio::test]
    async fn dot048c_active_objective_cannot_reopen_exhausted_model_output() {
        use crate::agent::thin_state;
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        let session = "synthetic-projection";
        let root = "old-root";
        crate::commands::session::materialize_session_and_first_message(
            &db, session, "project", "/synthetic", "chatgpt", "fixture", "fixed", root,
            "export", 1,
        ).await.unwrap();
        let run = crate::ChatRunControl::pending();
        let turn = admit_persisted_chat_turn_with_origin(
            &db, &run, session, Some(root), "export", crate::agent::objective::TurnOrigin::User,
        ).await.unwrap();
        assert!(crate::agent::thin::is_thin(&db, session).await);
        let active = &turn.objective;
        let event = persist_chat_objective_projection(&db, root, active).await.unwrap();
        assert!(matches!(event, Some(StreamEvent::TurnActivityUpdated { ref phase, .. }) if phase == "working"));
        sqlx::query(
            "UPDATE chat_turn_state SET status='failed_internal', phase='finalizing',
             recent_activity_kind='model_output_incomplete', terminal_reason='model_output_incomplete',
             completed_at=42 WHERE root_turn_id=?",
        ).bind(root).execute(&db).await.unwrap();
        let stopped = thin_state::settle_outcome(
            &db, session, root, false, false, "", "FailedInternal", None,
        ).await.unwrap();
        thin_state::close_objective(&db, &active.id, &stopped).await.unwrap();
        for _ in 0..2 {
            let event = persist_chat_objective_projection(&db, root, active).await.unwrap();
            let fact: (String, Option<String>, Option<i64>) = sqlx::query_as(
                "SELECT status,terminal_reason,completed_at FROM chat_turn_state WHERE root_turn_id=?",
            ).bind(root).fetch_one(&db).await.unwrap();
            assert_eq!(fact, ("failed_internal".into(), Some("model_output_incomplete".into()), Some(42)));
            assert!(event.is_none());
        }
        settle_chat_run_control(&db, &run.run_instance_id).await.unwrap();
        let next = admit_persisted_chat_turn(
            &db, &crate::ChatRunControl::pending(), session, None, "next request",
        ).await.unwrap();
        assert_ne!(next.root_turn_id, root);
        assert!(persist_chat_objective_projection(&db, &next.root_turn_id, &next.objective).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn dot048c_projection_keeps_a_stopped_turn_and_allows_new_work() {
        use crate::agent::{thin_derive, thin_state};
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        let session = "synthetic-projection";
        let root = "old-root";
        crate::commands::session::materialize_session_and_first_message(
            &db, session, "project", "/synthetic", "chatgpt", "fixture", "fixed", root,
            "export", 1,
        ).await.unwrap();
        let run = crate::ChatRunControl::pending();
        let turn = admit_persisted_chat_turn_with_origin(
            &db, &run, session, Some(root), "export", crate::agent::objective::TurnOrigin::User,
        ).await.unwrap();
        assert!(crate::agent::thin::is_thin(&db, session).await);
        let active = &turn.objective;
        let event = persist_chat_objective_projection(&db, root, active).await.unwrap();
        assert!(matches!(event, Some(StreamEvent::TurnActivityUpdated { ref phase, .. }) if phase == "working"));
        let stopped = thin_derive::unfinished_session_state(&db, session, "uncommitted fixture").await.unwrap();
        assert_eq!(stopped.failure_signature.as_deref(), Some("round_stopped"));
        thin_state::save(&db, session, &stopped).await.unwrap();
        thin_state::project_turn(&db, root, &stopped).await.unwrap();
        thin_state::close_objective(&db, &active.id, &stopped).await.unwrap();
        let snapshot = || sqlx::query_as::<_, (i64, String, String, Option<i64>, Option<String>)>(
            "SELECT revision, status, recent_activity_kind, completed_at, terminal_reason
             FROM chat_turn_state WHERE root_turn_id='old-root'",
        ).fetch_one(&db);
        let before = snapshot().await.unwrap();
        assert_eq!(before.1, "finalizing");
        assert_eq!(before.2, "thin_ended");
        assert!(before.3.is_some());
        assert_eq!(before.4.as_deref(), Some("uncommitted fixture"));
        for _ in 0..2 {
            let event = persist_chat_objective_projection(&db, root, active).await.unwrap();
            assert_eq!(snapshot().await.unwrap(), before, "active objective erased completed turn");
            assert!(event.is_none(), "stale running event");
        }
        settle_chat_run_control(&db, &run.run_instance_id).await.unwrap();
        let fresh = crate::ChatRunControl::pending();
        let next = admit_persisted_chat_turn(
            &db, &fresh, session, None, "start another task",
        ).await.unwrap();
        assert_ne!(next.root_turn_id, root);
        let event = persist_chat_objective_projection(&db, &next.root_turn_id, &next.objective).await.unwrap();
        assert!(matches!(event, Some(StreamEvent::TurnActivityUpdated { ref phase, .. }) if phase == "working"));
        // A real new request may retire the old Objective, without changing
        // the time at which the old turn stopped or bringing that row back.
        let retired = snapshot().await.unwrap();
        assert!(retired.0 > before.0);
        assert_eq!(retired.1, "completed");
        assert_eq!(retired.2, "superseded");
        assert_eq!(retired.3, before.3);
        assert_eq!(retired.4.as_deref(), Some("superseded_by_user_reprompt"));
        assert!(persist_chat_objective_projection(&db, root, active).await.unwrap().is_none());
        assert_eq!(snapshot().await.unwrap(), retired);
    }

    #[tokio::test]
    async fn thin_settlement_ignores_legacy_timer_and_ends() {
        use crate::agent::objective::{CreateObjective, ObjectiveKind, ObjectiveStatus, ObjectiveStore, RecoveryDomain};
        use codefactory_agent_loop::run::{RunOutcome, StopReason};
        for (kind, waiting) in [
            (ObjectiveKind::LocalMutation, false), (ObjectiveKind::LocalMutation, true),
            (ObjectiveKind::Delivery, false), (ObjectiveKind::Live, false),
        ] {
            let pool = crate::storage::db::connect("sqlite::memory:").await.unwrap();
            sqlx::query("INSERT INTO sessions (id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('synthetic-settle','synthetic','/synthetic','model',1,1,'thin')")
                .execute(&pool).await.unwrap();
            let store = ObjectiveStore::new(pool.clone());
            let current = store.create(CreateObjective {
                id: "synthetic-settle-objective".into(), kind,
                session_id: Some("synthetic-settle".into()), root_turn_id: Some("synthetic-root".into()),
                domain: RecoveryDomain::Chat, requested_acceptance: "answer".into(), created_surface: "synthetic-test".into(),
            }).await.unwrap();
            crate::agent::background_tasks::wake_source_cover(&pool, "synthetic-settle").await;
            if waiting {
                crate::agent::retired_schedule_fixture::legacy_wake_query!("{legacy_wake_row} (id,session_id,prompt,source,every_sec,next_at,status,created_at) VALUES ('synthetic-watch','synthetic-settle','check PR','agent_decided',180,9999999999999,'pending',1)")
                    .execute(&pool).await.unwrap();
            }
            let outcome = RunOutcome {
                final_text: "读取浏览器标题后已关闭会话".into(), final_message_id: None,
                completion_evidence: Default::default(), input_tokens: 0, output_tokens: 0,
                stop_reason: StopReason::Finished,
            };
            let settled = apply_chat_objective_outcome(&pool, &current.id, current.revision, "synthetic-root", &outcome, None).await.unwrap();
            let thin = crate::agent::thin_state::load(&pool, "synthetic-settle").await.unwrap().unwrap();
            assert_eq!(thin.state, crate::agent::thin_state::SessionState::Ended);
            assert!(thin.wake_source.is_none());
            assert!(thin.question.is_none());
            assert_eq!(store.get(&current.id).await.unwrap().unwrap().status, ObjectiveStatus::LegacyOrphan);
            assert!(settled.failure_code.is_none());
            pool.close().await;
        }
    }

    /// Without a recorded PR or task, prose must not create a timer.
    #[tokio::test]
    async fn thin_unwatched_external_wait_ends_without_a_timer() {
        use crate::agent::objective::{CreateObjective, ObjectiveKind, ObjectiveStore, RecoveryDomain};
        use codefactory_agent_loop::run::{RunOutcome, StopReason};
        let pool = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::query("INSERT INTO sessions (id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('unwatched','synthetic','/synthetic','model',1,1,'thin')")
            .execute(&pool).await.unwrap();
        let store = ObjectiveStore::new(pool.clone());
        let current = store.create(CreateObjective {
            id: "unwatched-objective".into(), kind: ObjectiveKind::Delivery,
            session_id: Some("unwatched".into()), root_turn_id: Some("unwatched-root".into()),
            domain: RecoveryDomain::Chat, requested_acceptance: "answer".into(), created_surface: "synthetic-test".into(),
        }).await.unwrap();
        crate::agent::thin::record_unwatched_wait(&pool, "unwatched", "交付 PR / CI").await.unwrap();
        let outcome = RunOutcome {
            final_text: "PR 已开，等 CI".into(), final_message_id: None,
            completion_evidence: Default::default(), input_tokens: 0, output_tokens: 0, stop_reason: StopReason::Finished,
        };
        let settled = apply_chat_objective_outcome(&pool, &current.id, current.revision, "unwatched-root", &outcome, None).await.unwrap();
        let thin = crate::agent::thin_state::load(&pool, "unwatched").await.unwrap().unwrap();
        assert_eq!(thin.state, crate::agent::thin_state::SessionState::Ended);
        assert!(thin.question.is_none());
        assert!(thin.reason.as_deref().is_some_and(|s| s.contains("尚未确认结果")));
        assert!(thin.wake_source.is_none());
        assert_eq!(crate::agent::retired_schedule_fixture::pending_count(&pool, "unwatched").await, 0);
        assert!(settled.failure_code.is_none());
        assert!(settled.remediation_id.is_none());
    }

    /// Wait metadata alone cannot authorize a framework-authored question.
    #[tokio::test]
    async fn thin_person_wait_without_a_stored_question_ends_without_asking() {
        use crate::agent::objective::{CreateObjective, ObjectiveKind, ObjectiveStore, RecoveryDomain};
        use codefactory_agent_loop::run::{RunOutcome, StopReason};
        let pool = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::query("INSERT INTO sessions (id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('person','synthetic','/synthetic','model',1,1,'thin')")
            .execute(&pool).await.unwrap();
        let store = ObjectiveStore::new(pool.clone());
        let current = store.create(CreateObjective {
            id: "person-objective".into(), kind: ObjectiveKind::Delivery,
            session_id: Some("person".into()), root_turn_id: Some("person-root".into()),
            domain: RecoveryDomain::Chat, requested_acceptance: "answer".into(), created_surface: "synthetic-test".into(),
        }).await.unwrap();
        crate::agent::thin::record_unwatched_wait(&pool, "person", "等你确认用哪个文件夹").await.unwrap();
        let outcome = RunOutcome {
            final_text: "需要你选一个目录".into(), final_message_id: None,
            completion_evidence: Default::default(), input_tokens: 0, output_tokens: 0, stop_reason: StopReason::Finished,
        };
        let settled = apply_chat_objective_outcome(&pool, &current.id, current.revision, "person-root", &outcome, None).await.unwrap();
        let thin = crate::agent::thin_state::load(&pool, "person").await.unwrap().unwrap();
        assert_eq!(thin.state, crate::agent::thin_state::SessionState::Ended);
        assert!(thin.question.is_none());
        assert!(thin.reason.as_deref().unwrap().contains("等你确认用哪个文件夹"));
        assert!(settled.failure_code.is_none());
        assert!(settled.remediation_id.is_none());
    }

    #[tokio::test]
    async fn m84_close_objective_is_guarded_audited_and_idempotent() {
        let pool = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::query("INSERT INTO sessions (id,title,cwd,model_id,created_at,updated_at) VALUES ('synthetic-close','synthetic','/synthetic','synthetic',1,1)").execute(&pool).await.unwrap();
        let store = crate::agent::objective::ObjectiveStore::new(pool.clone());
        store.create(crate::agent::objective::CreateObjective {
            id: "synthetic-close-objective".into(), kind: crate::agent::objective::ObjectiveKind::Live,
            session_id: Some("synthetic-close".into()), root_turn_id: Some("synthetic-root".into()),
            domain: crate::agent::objective::RecoveryDomain::Delivery,
            requested_acceptance: "live_verification".into(), created_surface: "synthetic-test".into(),
        }).await.unwrap();
        assert!(close_objective_in_pool(&pool, "synthetic-close", "accepted", None).await.is_err());
        sqlx::query("UPDATE objectives SET status='waiting_system',decision_type='waiting',reached_acceptance='merged'").execute(&pool).await.unwrap();
        let closed = close_objective_in_pool(&pool, "synthetic-close", "accepted", None).await.unwrap();
        assert_eq!(closed.status, crate::agent::objective::ObjectiveStatus::Completed);
        let repeated = close_objective_in_pool(&pool, "synthetic-close", "accepted", None).await.unwrap();
        assert_eq!(repeated.revision, closed.revision);
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM objective_events WHERE event_type='acceptance_confirmed'").fetch_one(&pool).await.unwrap();
        assert_eq!(count, 1);
        assert!(close_objective_in_pool(&pool, "synthetic-close", "unknown", None).await.is_err());
    }

    /// M112-1 (真机 2026-10-18): `fd8fe429` 的 PR 已合并，objective 停在
    /// `waiting_system` + `reached_acceptance='merged'`，但会话里还挂着一次
    /// chat 控制块，于是 `close_objective` 直接回「task is currently running」，
    /// 编排方只能改用 stop 收尾。已完成的尝试必须能从正门结案。
    #[tokio::test]
    async fn m112_merged_objective_is_closable_while_a_chat_control_lingers() {
        let pool = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::query("INSERT INTO sessions (id,title,cwd,model_id,created_at,updated_at) VALUES ('synthetic-m112','synthetic','/synthetic','synthetic',1,1)").execute(&pool).await.unwrap();
        let store = crate::agent::objective::ObjectiveStore::new(pool.clone());
        store
            .create(crate::agent::objective::CreateObjective {
                id: "synthetic-m112-merged".into(),
                kind: crate::agent::objective::ObjectiveKind::Live,
                session_id: Some("synthetic-m112".into()),
                root_turn_id: Some("synthetic-m112-root".into()),
                domain: crate::agent::objective::RecoveryDomain::Delivery,
                requested_acceptance: "live_verification".into(),
                created_surface: "synthetic-test".into(),
            })
            .await
            .unwrap();
        sqlx::query("UPDATE objectives SET status='waiting_system',decision_type='waiting',reached_acceptance='merged' WHERE id='synthetic-m112-merged'").execute(&pool).await.unwrap();

        let closed = close_objective_in_pool_with_live_run(
            &pool,
            "synthetic-m112",
            "accepted",
            Some("synthetic-m112-merged"),
            true,
        )
        .await
        .expect("a merged task must be closable even while a control block lingers");
        assert_eq!(
            closed.status,
            crate::agent::objective::ObjectiveStatus::Completed
        );
    }

    /// M112: the relaxation above is scoped to finished attempts. An objective
    /// that has not reached the merged gate keeps the original strict refusal,
    /// so acceptance can never be confirmed while a run may still be writing.
    #[tokio::test]
    async fn m112_unfinished_objective_still_refuses_a_live_chat_run() {
        let pool = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::query("INSERT INTO sessions (id,title,cwd,model_id,created_at,updated_at) VALUES ('synthetic-m112-open','synthetic','/synthetic','synthetic',1,1)").execute(&pool).await.unwrap();
        let store = crate::agent::objective::ObjectiveStore::new(pool.clone());
        store
            .create(crate::agent::objective::CreateObjective {
                id: "synthetic-m112-open-objective".into(),
                kind: crate::agent::objective::ObjectiveKind::Live,
                session_id: Some("synthetic-m112-open".into()),
                root_turn_id: Some("synthetic-m112-open-root".into()),
                domain: crate::agent::objective::RecoveryDomain::Delivery,
                requested_acceptance: "live_verification".into(),
                created_surface: "synthetic-test".into(),
            })
            .await
            .unwrap();
        sqlx::query("UPDATE objectives SET status='waiting_system',decision_type='waiting',failure_code='run_blocked' WHERE id='synthetic-m112-open-objective'").execute(&pool).await.unwrap();

        let error = close_objective_in_pool_with_live_run(
            &pool,
            "synthetic-m112-open",
            "accepted",
            Some("synthetic-m112-open-objective"),
            true,
        )
        .await
        .expect_err("an unfinished attempt must not be closed while a run is live");
        // The merged-gate refusal fires first for a record that never reached
        // `reached_acceptance='merged'`; either way acceptance can never be
        // confirmed while the work is unfinished, which is the behaviour under
        // test. The M112 relaxation above only ever applies to a merged row.
        assert!(
            error.to_string().contains("merged task awaiting acceptance"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn m90_close_objective_selects_the_merged_awaiting_acceptance_objective() {
        let pool = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::query("INSERT INTO sessions (id,title,cwd,model_id,created_at,updated_at) VALUES ('synthetic-multi','synthetic','/synthetic','synthetic',1,1)").execute(&pool).await.unwrap();
        let store = crate::agent::objective::ObjectiveStore::new(pool.clone());
        for (id, root_turn_id, created_at) in [
            ("synthetic-multi-merged", "synthetic-root-merged", 100_i64),
            ("synthetic-multi-failed", "synthetic-root-failed", 200_i64),
        ] {
            store
                .create(crate::agent::objective::CreateObjective {
                    id: id.into(),
                    kind: crate::agent::objective::ObjectiveKind::Live,
                    session_id: Some("synthetic-multi".into()),
                    root_turn_id: Some(root_turn_id.into()),
                    domain: crate::agent::objective::RecoveryDomain::Delivery,
                    requested_acceptance: "live_verification".into(),
                    created_surface: "synthetic-test".into(),
                })
                .await
                .unwrap();
            sqlx::query("UPDATE objectives SET created_at=? WHERE id=?")
                .bind(created_at)
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
        }
        sqlx::query("UPDATE objectives SET status='waiting_system',decision_type='waiting',reached_acceptance='merged',failure_code='delivered_awaiting_ci' WHERE id='synthetic-multi-merged'").execute(&pool).await.unwrap();
        sqlx::query("UPDATE objectives SET status='failed',decision_type='failed_internal',failure_code='technical_recovery_exhausted' WHERE id='synthetic-multi-failed'").execute(&pool).await.unwrap();

        let closed = close_objective_in_pool(&pool, "synthetic-multi", "accepted", None)
            .await
            .unwrap();
        assert_eq!(closed.id, "synthetic-multi-merged");
        assert_eq!(
            closed.status,
            crate::agent::objective::ObjectiveStatus::Completed
        );
        let failed: (String, Option<String>) =
            sqlx::query_as("SELECT status,failure_code FROM objectives WHERE id='synthetic-multi-failed'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(failed.0, "failed");
        assert_eq!(failed.1.as_deref(), Some("technical_recovery_exhausted"));
    }

    async fn seed_multi_objective(
        pool: &sqlx::SqlitePool,
        session_id: &str,
        id: &str,
        root_turn_id: &str,
        created_at: i64,
        status: &str,
        decision_type: &str,
        reached_acceptance: Option<&str>,
        failure_code: Option<&str>,
    ) {
        crate::agent::objective::ObjectiveStore::new(pool.clone())
            .create(crate::agent::objective::CreateObjective {
                id: id.into(),
                kind: crate::agent::objective::ObjectiveKind::Live,
                session_id: Some(session_id.into()),
                root_turn_id: Some(root_turn_id.into()),
                domain: crate::agent::objective::RecoveryDomain::Delivery,
                requested_acceptance: "live_verification".into(),
                created_surface: "synthetic-test".into(),
            })
            .await
            .unwrap();
        sqlx::query("UPDATE objectives SET created_at=?,status=?,decision_type=?,reached_acceptance=?,failure_code=? WHERE id=?")
            .bind(created_at)
            .bind(status)
            .bind(decision_type)
            .bind(reached_acceptance)
            .bind(failure_code)
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn m90_close_objective_requires_an_explicit_id_when_several_await_acceptance() {
        let pool = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        for session in ["synthetic-ambiguous", "synthetic-elsewhere"] {
            sqlx::query("INSERT INTO sessions (id,title,cwd,model_id,created_at,updated_at) VALUES (?,?,?,?,1,1)")
                .bind(session)
                .bind(session)
                .bind("/synthetic")
                .bind("synthetic")
                .execute(&pool)
                .await
                .unwrap();
        }
        seed_multi_objective(
            &pool, "synthetic-ambiguous", "synthetic-await-1", "root-await-1", 100,
            "waiting_system", "waiting", Some("merged"), Some("delivered_awaiting_ci"),
        )
        .await;
        seed_multi_objective(
            &pool, "synthetic-ambiguous", "synthetic-await-2", "root-await-2", 200,
            "waiting_system", "waiting", Some("merged"), Some("delivered_awaiting_ci"),
        )
        .await;
        seed_multi_objective(
            &pool, "synthetic-elsewhere", "synthetic-elsewhere-await", "root-elsewhere", 300,
            "waiting_system", "waiting", Some("merged"), Some("delivered_awaiting_ci"),
        )
        .await;

        let error = close_objective_in_pool(&pool, "synthetic-ambiguous", "accepted", None)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("objective_id"), "{error}");
        assert!(error.contains("synthetic-await-1"), "{error}");
        assert!(error.contains("synthetic-await-2"), "{error}");
        let untouched: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM objectives WHERE session_id='synthetic-ambiguous' AND status='waiting_system'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(untouched, 2);

        let cross = close_objective_in_pool(
            &pool,
            "synthetic-ambiguous",
            "accepted",
            Some("synthetic-elsewhere-await"),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(cross.contains("does not belong"), "{cross}");

        let closed = close_objective_in_pool(
            &pool,
            "synthetic-ambiguous",
            "accepted",
            Some("synthetic-await-1"),
        )
        .await
        .unwrap();
        assert_eq!(closed.id, "synthetic-await-1");
        assert_eq!(
            closed.status,
            crate::agent::objective::ObjectiveStatus::Completed
        );

        // The remaining candidate is now unique, so the session-scoped call
        // resolves it without an explicit id.
        let second = close_objective_in_pool(&pool, "synthetic-ambiguous", "accepted", None)
            .await
            .unwrap();
        assert_eq!(second.id, "synthetic-await-2");

        let repeated = close_objective_in_pool(&pool, "synthetic-ambiguous", "accepted", None)
            .await
            .unwrap();
        assert_eq!(repeated.id, "synthetic-await-2");
        assert_eq!(repeated.revision, second.revision);
        let events: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM objective_events WHERE objective_id='synthetic-await-2' AND event_type='acceptance_confirmed'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(events, 1);
    }

    #[test]
    fn m84_merged_authorization_does_not_infer_live_from_delivery_or_template() {
        use crate::agent::{TurnCapability, objective::ObjectiveKind};
        for text in [
            "授权交付（ceiling: merged）：按 truthful-delivery-state.md 修复。",
            "授权交付（ceiling: merged）；模板说生产发版后由用户真机验证，不在本任务做。",
            "授权交付（ceiling: merged）。fix live defect; delivery receipt",
        ] {
            assert_eq!(chat_objective_kind(TurnCapability::Deliver, text), ObjectiveKind::Delivery);
        }
        assert_eq!(chat_objective_kind(TurnCapability::Deliver,
            "授权交付（ceiling: merged），本任务要求真机验收"), ObjectiveKind::Live);
    }

    /// U21 (2026-10-07). The provider episode fence reaches the chat runner
    /// wrapped by the transport ("open provider episode: …"). It must be
    /// classified as its own failure code so the failed terminal can explain
    /// it, instead of folding into the generic `agent_loop_error`.
    #[test]
    fn provider_episode_fence_is_classified_by_its_marker() {
        let wrapped = format!(
            "open provider episode: {}: prior provider episode is not proven replay-safe; \
             observe/reconcile before a new Objective revision",
            crate::agent::provider_recovery::PROVIDER_EPISODE_FENCE_MARKER
        );
        assert_eq!(
            chat_failure_code_for_error(&wrapped),
            crate::agent::objective::PROVIDER_EPISODE_UNRECONCILED
        );
        assert_eq!(
            chat_failure_code_for_error(
                "PROVIDER_DURABLE_IDENTITY_MISMATCH: remediation session/root changed"
            ),
            crate::agent::objective::CHAT_IDENTITY_UNRECONCILABLE
        );
        assert_eq!(
            chat_failure_code_for_error(
                "PROVIDER_DURABLE_IDENTITY_MISSING: remediation binding disappeared"
            ),
            crate::agent::objective::CHAT_IDENTITY_UNRECONCILABLE,
            "a missing durable binding must settle instead of scheduling repeated recovery"
        );
        assert_eq!(
            chat_failure_code_for_error(
                "PROVIDER_DURABLE_IDENTITY_MISSING: expected one active chat binding, found 0"
            ),
            crate::agent::objective::CHAT_IDENTITY_UNRECONCILABLE
        );
        assert_eq!(
            chat_failure_code_for_error(
                "PROVIDER_DURABLE_IDENTITY_MISSING: remediation binding disappeared"
            ),
            crate::agent::objective::CHAT_IDENTITY_UNRECONCILABLE,
            "a missing persisted recovery binding must not enter transient retries"
        );
        assert_eq!(
            chat_failure_code_for_error("something unrelated broke"),
            "agent_loop_error"
        );
    }

    /// U23 (R4). A SQLite write-lock collision that survives the in-place retry
    /// is a local storage condition, not an agent failure. Reporting it as
    /// `agent_loop_error` put it on the recovery ladder and burned recovery
    /// budget — and marking the first turn failed is what made auto-naming give
    /// up permanently.
    #[test]
    fn sqlite_write_lock_collisions_are_local_contention_not_loop_errors() {
        for text in [
            "provider output checkpoint failed: error returned from database: (code: 5) database is locked",
            "provider failure receipt failed: error returned from database: (code: 517) database is locked",
            "persist mutation tool attribution: database is locked",
            "prepare provider attempt: SQLITE_BUSY",
        ] {
            assert_eq!(
                chat_failure_code_for_error(text),
                crate::storage::db::LOCAL_STORE_CONTENDED,
                "{text}"
            );
        }
        assert_ne!(
            chat_failure_code_for_error("something unrelated broke"),
            crate::storage::db::LOCAL_STORE_CONTENDED
        );
    }
    use crate::config::settings::{ApiStyle, Endpoint};
    use sqlx::sqlite::SqlitePoolOptions;
    use std::time::Duration;

    fn projection_objective(
        status: crate::agent::objective::ObjectiveStatus,
        decision_type: crate::agent::objective::DecisionType,
        failure_code: Option<&str>,
    ) -> crate::agent::objective::ObjectiveSnapshot {
        use crate::agent::objective::{ObjectiveKind, ObjectiveSnapshot, RecoveryDomain};
        let mut objective = ObjectiveSnapshot::new(
            "objective-projection",
            ObjectiveKind::Informational,
            RecoveryDomain::Chat,
            "informational_answer",
        );
        objective.status = status;
        objective.decision_type = decision_type;
        objective.failure_code = failure_code.map(str::to_string);
        objective
    }

    /// A bounded-out recovery must settle the transport turn as a real failure
    /// terminal. Leaving it `recovering` with no terminal reason is exactly what
    /// showed the user an endless "系统仍在恢复" spinner while nothing was left
    /// to observe.
    #[test]
    fn exhausted_recovery_settles_the_turn_instead_of_spinning() {
        use crate::agent::objective::{
            DecisionType, ObjectiveStatus, TECHNICAL_RECOVERY_EXHAUSTED,
        };
        let projection = chat_turn_projection(&projection_objective(
            ObjectiveStatus::Failed,
            DecisionType::FailedInternal,
            Some(TECHNICAL_RECOVERY_EXHAUSTED),
        ));
        assert_eq!(projection.phase, "finalizing");
        assert_eq!(projection.activity_kind, "objective_failed");
        assert_eq!(
            projection.terminal_reason.as_deref(),
            Some("objective_failed"),
            "the settled turn must name why the system stopped"
        );
        assert!(
            projection.activity_label.contains("这件事没做成"),
            "the user must be told the task did not work out"
        );
    }

    #[tokio::test]
    async fn committed_terminal_projection_rejects_an_advanced_objective() {
        use crate::agent::objective::{
            DecisionType, ObjectiveStatus, TECHNICAL_RECOVERY_EXHAUSTED,
        };
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE objectives (
               id TEXT PRIMARY KEY, revision INTEGER NOT NULL, status TEXT NOT NULL
             )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE chat_turn_state (
               root_turn_id TEXT PRIMARY KEY, objective_id TEXT,
               terminal_revision INTEGER
             )",
        )
        .execute(&pool)
        .await
        .unwrap();
        let objective = projection_objective(
            ObjectiveStatus::WaitingSystem,
            DecisionType::FailedInternal,
            Some(TECHNICAL_RECOVERY_EXHAUSTED),
        );
        sqlx::query("INSERT INTO objectives(id, revision, status) VALUES (?, ?, ?)")
            .bind(&objective.id)
            .bind(objective.revision)
            .bind(objective.status.as_str())
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO chat_turn_state(root_turn_id, objective_id, terminal_revision)
             VALUES ('root-projection', ?, ?)",
        )
        .bind(&objective.id)
        .bind(objective.revision)
        .execute(&pool)
        .await
        .unwrap();

        assert!(
            committed_chat_projection_is_current(&pool, "root-projection", &objective,)
                .await
                .unwrap()
        );
        sqlx::query("UPDATE objectives SET revision=revision+1, status='active' WHERE id=?")
            .bind(&objective.id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            !committed_chat_projection_is_current(&pool, "root-projection", &objective,)
                .await
                .unwrap()
        );
    }

    /// Recovery that still has budget stays system-owned and unsettled: the
    /// ceiling must not turn ordinary retries into handbacks.
    #[test]
    fn recovery_with_budget_left_stays_system_owned() {
        use crate::agent::objective::{DecisionType, ObjectiveStatus};
        let projection = chat_turn_projection(&projection_objective(
            ObjectiveStatus::WaitingSystem,
            DecisionType::Waiting,
            Some("completion_evidence_incomplete"),
        ));
        assert_eq!(projection.phase, "recovering");
        assert_eq!(projection.terminal_reason, None);
    }

    /// An ordinary core-input handoff is a different thing and keeps its own
    /// live presentation.
    #[test]
    fn ordinary_core_input_is_not_reported_as_exhausted_recovery() {
        use crate::agent::objective::{DecisionType, ObjectiveStatus};
        let projection = chat_turn_projection(&projection_objective(
            ObjectiveStatus::WaitingCoreInput,
            DecisionType::CoreInputRequired,
            Some("browser_pairing_required"),
        ));
        assert_eq!(projection.activity_kind, "core_input_required");
        assert_eq!(projection.terminal_reason, None);
    }

    /// M169 (P0, user-reported, v1.91.30 session feb07c3a): a follow-up message
    /// in a session whose authorized delivery is still open must continue the
    /// SAME Objective — the turn settled to `legacy_orphan` while PR #861 was
    /// still open, and the next message started a second Objective in a second
    /// worktree, so the delivery that "continued" ran on a branch nobody had
    /// edited.
    #[tokio::test]
    async fn followup_message_with_an_open_delivery_continues_the_same_objective() {
        let dir = std::env::temp_dir().join(format!("cf-chat-m169-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::storage::db::connect(dir.join("chat.sqlite").to_str().unwrap())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO sessions (id, title, cwd, model_id, created_at, updated_at)
             VALUES ('m169-session', 'title', '/tmp', 'model', 1, 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        for (id, role, content) in [
            ("m169-prior-root", "user", "修复 M168，授权交付"),
            ("m169-prior-answer", "assistant", "PR #861 已开，CI 在跑"),
        ] {
            sqlx::query(
                "INSERT INTO messages (id, session_id, role, content, created_at)
                 VALUES (?, 'm169-session', ?, ?, 1)",
            )
            .bind(id)
            .bind(role)
            .bind(content)
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO chat_task_segments
             (id, session_id, ordinal, title, status, goal_root_turn_id, created_at, updated_at)
             VALUES ('m169-prior-segment', 'm169-session', 1, '上一轮', 'completed',
                     'm169-prior-root', 1, 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO objectives
             (id, kind, session_id, root_turn_id, status, decision_type, domain,
              requested_acceptance, reached_acceptance, evidence_ref, created_at, updated_at,
              completed_at, requires_user_action)
             VALUES ('m169-prior-objective', 'delivery', 'm169-session',
                     'm169-prior-root', 'legacy_orphan', 'platform_incident', 'delivery',
                     '授权交付', 'PR #861 已开', 'evidence:m169', 1, 1, 1, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO chat_turn_state
             (root_turn_id, session_id, task_segment_id, objective_id, phase, status,
              started_at, updated_at)
             VALUES ('m169-prior-root', 'm169-session', 'm169-prior-segment',
                     'm169-prior-objective', 'delivery', 'completed', 1, 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        // The state fact the rule reads: PR #861 is open, nothing merged yet.
        sqlx::query(
            "INSERT INTO delivery_runs
             (id, run_kind, session_id, root_turn_id, objective_id, canonical_pr_number,
              canonical_pr_url, requested_ceiling, reached_ceiling, stage, status,
              last_observed_at, last_progress_at, app_version, app_build, process_instance,
              created_at, updated_at)
             VALUES ('m169-delivery', 'chat', 'm169-session', 'm169-prior-root',
                     'm169-prior-objective', 861, 'https://example.invalid/pr/861',
                     'through_merge', 'pr_opened', 'ci_wait', 'waiting',
                     1, 1, '1.91.30', 'test', 'synthetic-test', 1, 1)",
        )
        .execute(&pool)
        .await
        .unwrap();

        let control = crate::ChatRunControl::pending();
        let receipt = admit_persisted_chat_turn(
            &pool,
            &control,
            "m169-session",
            None,
            "CI 红了，继续修它",
        )
        .await
        .expect("a follow-up message in a session with an open delivery must be admitted");

        assert_eq!(
            receipt.objective.id, "m169-prior-objective",
            "the follow-up must continue the Objective that still owns the open PR"
        );
        assert_eq!(
            receipt.continuation_driver.as_deref(),
            Some("open_delivery_continued")
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM objectives WHERE session_id='m169-session'"
            )
            .fetch_one(&pool)
            .await
            .unwrap(),
            1,
            "the session must not gain a second Objective for the same task"
        );
        assert_eq!(
            sqlx::query_scalar::<_, String>(
                "SELECT status FROM objectives WHERE id='m169-prior-objective'"
            )
            .fetch_one(&pool)
            .await
            .unwrap(),
            "active",
            "continuing the task revives the settled record instead of orphaning it"
        );
        let events: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM objective_events
             WHERE objective_id='m169-prior-objective' AND event_type='open_delivery_continued'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(events, 1, "the continuation must be auditable");

        // R4: the next ordinary message, admitted through a *separate*
        // connection (the cross-process shape used by a second app instance),
        // still continues the same Objective and adds no second one.
        let pool2 = crate::storage::db::connect(dir.join("chat.sqlite").to_str().unwrap())
            .await
            .unwrap();
        // The previous turn settles before the next message arrives: its control
        // row is `completed` (the liveness index only holds live rows) and its
        // turn state is closed. Model that persisted shape before message two.
        sqlx::query(
            "UPDATE chat_run_controls
             SET status='completed', settled_at=1, objective_id=NULL, objective_revision=NULL
             WHERE session_id='m169-session'",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE chat_turn_state SET status='completed' WHERE session_id='m169-session'",
        )
        .execute(&pool)
        .await
        .unwrap();
        // A second message is a second turn: it arrives with its own pending run
        // control, exactly like the second app instance's fresh admission.
        let control2 = crate::ChatRunControl::pending();
        let receipt2 = admit_persisted_chat_turn(
            &pool2,
            &control2,
            "m169-session",
            None,
            "CI 还没过，继续等并修",
        )
        .await
        .expect("the second follow-up must be admitted from another connection");
        assert_eq!(
            receipt2.objective.id, "m169-prior-objective",
            "a second follow-up must stay on the same Objective across processes"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM objectives WHERE session_id='m169-session'"
            )
            .fetch_one(&pool2)
            .await
            .unwrap(),
            1,
            "two ordinary follow-ups still mean one Objective"
        );
        pool2.close().await;
        pool.close().await;
    }

    /// The state fact is a merge, not a PR number: once the delivery reached a
    /// merge the same session's next message is genuinely new work and must get
    /// its own Objective.
    #[tokio::test]
    async fn followup_after_a_merged_delivery_starts_a_new_objective() {
        let dir = std::env::temp_dir().join(format!("cf-chat-m169m-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::storage::db::connect(dir.join("chat.sqlite").to_str().unwrap())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO sessions (id, title, cwd, model_id, created_at, updated_at)
             VALUES ('m169m-session', 'title', '/tmp', 'model', 1, 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO messages (id, session_id, role, content, created_at)
             VALUES ('m169m-prior-root', 'm169m-session', 'user', '修复 M168', 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO chat_task_segments
             (id, session_id, ordinal, title, status, goal_root_turn_id, created_at, updated_at)
             VALUES ('m169m-prior-segment', 'm169m-session', 1, '上一轮', 'completed',
                     'm169m-prior-root', 1, 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO objectives
             (id, kind, session_id, root_turn_id, status, decision_type, domain,
              requested_acceptance, reached_acceptance, evidence_ref, created_at, updated_at,
              completed_at)
             VALUES ('m169m-prior-objective', 'delivery', 'm169m-session',
                     'm169m-prior-root', 'completed', 'complete', 'delivery', '授权交付',
                     '已合并', 'evidence:m169m', 1, 1, 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO chat_turn_state
             (root_turn_id, session_id, task_segment_id, objective_id, phase, status,
              started_at, updated_at)
             VALUES ('m169m-prior-root', 'm169m-session', 'm169m-prior-segment',
                     'm169m-prior-objective', 'delivery', 'completed', 1, 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO delivery_runs
             (id, run_kind, session_id, root_turn_id, objective_id, canonical_pr_number,
              canonical_pr_url, requested_ceiling, reached_ceiling, stage, status,
              last_observed_at, last_progress_at, app_version, app_build, process_instance,
              created_at, updated_at)
             VALUES ('m169m-delivery', 'chat', 'm169m-session', 'm169m-prior-root',
                     'm169m-prior-objective', 861, 'https://example.invalid/pr/861',
                     'through_merge', 'merged', 'merged', 'merged',
                     1, 1, '1.91.30', 'test', 'synthetic-test', 1, 1)",
        )
        .execute(&pool)
        .await
        .unwrap();

        let control = crate::ChatRunControl::pending();
        let receipt = admit_persisted_chat_turn(
            &pool,
            &control,
            "m169m-session",
            None,
            "下一件事：整理发布说明",
        )
        .await
        .expect("a message after a merged delivery must be admitted");

        assert_ne!(
            receipt.objective.id, "m169m-prior-objective",
            "a merged delivery finished the task; the next message is new work"
        );
        pool.close().await;
    }

    /// M129 (P0, user-reported): 「全部都执行」 sent right after the previous
    /// turn ended used to be refused with an identity error the user could never
    /// get past. The contextual approval must start a new turn and keep history.
    #[tokio::test]
    async fn contextual_approval_after_an_ended_turn_starts_a_new_turn() {
        let dir = std::env::temp_dir().join(format!("cf-chat-m129-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::storage::db::connect(dir.join("chat.sqlite").to_str().unwrap())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO sessions (id, title, cwd, model_id, created_at, updated_at)
             VALUES ('m129-session', 'title', '/tmp', 'model', 1, 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO messages (id, session_id, role, content, created_at)
             VALUES ('m129-prior-root', 'm129-session', 'user', '实现上面这 5 项', 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO chat_task_segments
             (id, session_id, ordinal, title, status, goal_root_turn_id, created_at, updated_at)
             VALUES ('m129-prior-segment', 'm129-session', 1, '上一轮', 'completed',
                     'm129-prior-root', 1, 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO objectives
             (id, kind, session_id, root_turn_id, status, decision_type, domain,
              requested_acceptance, reached_acceptance, evidence_ref, created_at, updated_at,
              completed_at)
             VALUES ('m129-prior-objective', 'local_mutation', 'm129-session',
                     'm129-prior-root', 'completed', 'complete', 'code', '测试通过',
                     '测试通过', 'evidence:m129', 1, 1, 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO chat_turn_state
             (root_turn_id, session_id, task_segment_id, objective_id, phase, status,
              started_at, updated_at)
             VALUES ('m129-prior-root', 'm129-session', 'm129-prior-segment',
                     'm129-prior-objective', 'delivery', 'completed', 1, 1)",
        )
        .execute(&pool)
        .await
        .unwrap();

        let control = crate::ChatRunControl::pending();
        let receipt = admit_persisted_chat_turn(
            &pool,
            &control,
            "m129-session",
            None,
            "把上面 5 项都执行了",
        )
        .await
        .expect("a contextual approval after an ended turn must be admitted");

        assert_ne!(
            receipt.objective.id, "m129-prior-objective",
            "the approval must own a new objective instead of reopening the settled one"
        );
        assert_eq!(receipt.objective.session_id.as_deref(), Some("m129-session"));
        let (status, decision): (String, String) =
            sqlx::query_as("SELECT status, decision_type FROM objectives WHERE id='m129-prior-objective'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            (status.as_str(), decision.as_str()),
            ("completed", "complete"),
            "the settled prior objective must stay untouched"
        );
        let history: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM messages WHERE session_id='m129-session' AND role='user'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(history, 2, "the new turn must carry the earlier user message");
        pool.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }


    #[tokio::test]
    async fn dot048b_stale_renderer_must_not_admit_the_reclaimed_turn() {
        use super::super::queued_delivery as queue;
        use crate::agent::objective::TurnOrigin;
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite:{}", dir.path().join("stale.db").display());
        let db = crate::storage::db::connect_startup(&url).await.unwrap();
        let session = "synthetic-stale";
        sqlx::query(
            "INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode)
            VALUES (?,'synthetic','/synthetic','model',1,1,'thin')",
        )
        .bind(session)
        .execute(&db)
        .await
        .unwrap();
        queue::enqueue(&db, session, "only once", "client", Some("root"))
            .await
            .unwrap();
        let old = queue::claim_next(&db, session).await.unwrap().unwrap();
        let worker = crate::storage::db::connect_startup(&url).await.unwrap();
        sqlx::query("UPDATE queued_dispatch_messages SET updated_at=0 WHERE id=?")
            .bind(&old.id)
            .execute(&worker)
            .await
            .unwrap();
        let current = queue::claim_next_background(&worker, session)
            .await
            .unwrap()
            .unwrap();
        let late = Box::pin(admit_turn_with_queue_claim(
            &db,
            &crate::ChatRunControl::pending(),
            session,
            Some(&old.root_turn_id),
            &old.content,
            TurnOrigin::User,
            None,
        ))
        .await;
        let n: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE session_id=? AND role='user'")
                .bind(session)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(n, 0, "stale renderer wrote before the current owner");
        assert!(late.is_err());
        let stale = Box::pin(admit_turn_with_queue_claim(
            &db,
            &crate::ChatRunControl::pending(),
            session,
            Some(&old.root_turn_id),
            &old.content,
            TurnOrigin::User,
            Some((&old.id, old.attempts)),
        )).await;
        assert!(stale.is_err());
        let ok = crate::ChatRunControl::pending();
        Box::pin(admit_turn_with_queue_claim(
            &worker,
            &ok,
            session,
            Some(&current.root_turn_id),
            &current.content,
            TurnOrigin::User,
            Some((&current.id, current.attempts)),
        ))
        .await
        .unwrap();
        let n: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE session_id=? AND role='user'")
                .bind(session)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(n, 1);
        let row = queue::status_of(&db, session, &old.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!((row.status.as_str(), row.attempts), ("delivered", 2));
    }

    #[tokio::test]
    async fn dot048b_repeated_root_does_not_block_the_next_message() {
        use super::super::queued_delivery as queue;
        use crate::agent::objective::TurnOrigin;
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite:{}", dir.path().join("queue.db").display());
        let db = crate::storage::db::connect_startup(&url).await.unwrap();
        let session = "synthetic-repeat";
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode)
            VALUES (?,'synthetic','/synthetic','model',1,1,'thin')")
            .bind(session).execute(&db).await.unwrap();
        let first = queue::enqueue(&db, session, "one", "a", Some("root-a")).await.unwrap();
        let retry = queue::enqueue(&db, session, "one", "b", Some("root-a")).await.unwrap();
        let next = queue::enqueue(&db, session, "two", "c", Some("root-b")).await.unwrap();
        for expected in [&first, &next] {
            let row = queue::claim_next_background(&db, session).await.unwrap().unwrap();
            assert_eq!(row.root_turn_id, expected.root_turn_id, "a duplicate stalled the queue");
            let control = crate::ChatRunControl::pending();
            Box::pin(admit_turn_with_queue_claim(&db, &control, session, Some(&row.root_turn_id),
                &row.content, TurnOrigin::User, Some((&row.id, row.attempts)))).await.unwrap();
            settle_chat_run_control(&db, &control.run_instance_id).await.unwrap();
        }
        assert_eq!(queue::status_of(&db, session, &retry.id).await.unwrap().unwrap().status, "delivered");
        assert!(queue::claim_next_background(&db, session).await.unwrap().is_none());
        let turns: i64 = sqlx::query_scalar("SELECT count(*) FROM chat_turn_state WHERE session_id=?")
            .bind(session).fetch_one(&db).await.unwrap();
        assert_eq!(turns, 2);
    }

    #[tokio::test]
    async fn dot048b_background_claim_cannot_move_between_workers_or_attempts() {
        use super::super::{pm_runtime as pm, queued_delivery as queue};
        use crate::agent::objective::TurnOrigin;

        async fn admit(db: &sqlx::SqlitePool, worker: &str, row: &queue::QueuedDispatchMessage) -> Result<String, AppError> {
            let control = crate::ChatRunControl::pending();
            Box::pin(admit_turn_with_queue_claim(db, &control, worker, Some(&row.root_turn_id),
                &row.content, TurnOrigin::User, Some((&row.id, row.attempts)))).await?;
            Ok(control.run_instance_id.clone())
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        let db = crate::storage::db::connect_startup(&format!("sqlite:{path}/pm.db")).await.unwrap();
        let session = pm::ensure_project_pm(&db, path, "model", "safe", 2).await.unwrap().session_id;
        for key in ["a", "b"] {
            pm::create_work_item(&db, &session, path, key, "job", Some("fixture"), None, 1).await.unwrap();
        }
        let workers = pm::schedule_next(&db, &session).await.unwrap();
        let a = &workers[0].worker_session_id;
        let b = &workers[1].worker_session_id;
        let old = queue::claim_next_background(&db, a).await.unwrap().unwrap();
        queue::release_claim(&db, &old).await.unwrap();
        let current = queue::claim_next_background(&db, a).await.unwrap().unwrap();
        assert_eq!(current.attempts, old.attempts + 1);
        assert!(admit(&db, a, &old).await.is_err(), "superseded claim admitted");
        assert!(admit(&db, b, &current).await.is_err(), "cross-worker claim admitted");
        let mut fake = current.clone();
        fake.id = uuid::Uuid::new_v4().to_string();
        assert!(admit(&db, a, &fake).await.is_err(), "unknown claim admitted");
        let mut changed = current.clone();
        changed.content.push('!');
        assert!(admit(&db, a, &changed).await.is_err(), "different body admitted");
        let deleted = queue::claim_next_background(&db, b).await.unwrap().unwrap();
        sqlx::query("DELETE FROM queued_dispatch_messages WHERE id=?")
            .bind(&deleted.id).execute(&db).await.unwrap();
        assert!(admit(&db, b, &deleted).await.is_err(), "deleted claim admitted");
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_turn_state WHERE session_id IN (?,?)")
            .bind(a).bind(b).fetch_one(&db).await.unwrap();
        assert_eq!(count, 0);
        let run = admit(&db, a, &current).await.unwrap();
        assert_eq!(queue::status_of(&db, a, &current.id).await.unwrap().unwrap().status, "delivered");
        let item = &workers[0].work_item_id;
        pm::message_worker(&db, &session, item, "continue", "ordinary follow-up").await.unwrap();
        pm::worker_transition(&db, a, "done", Some("accepted")).await.unwrap();
        settle_chat_run_control(&db, &run).await.unwrap();
        let follow = queue::claim_next_background(&db, a).await.unwrap().unwrap();
        admit(&db, a, &follow).await.unwrap();
        assert_eq!(queue::status_of(&db, a, &follow.id).await.unwrap().unwrap().status, "delivered");
        Box::pin(admit_persisted_chat_turn_with_origin(&db, &crate::ChatRunControl::pending(),
            b, None, "new user request", TurnOrigin::User)).await.unwrap();
    }

    #[tokio::test]
    async fn dot048b_stop_fences_a_worker_claimed_before_admission() {
        check_stopped_worker_claim(false).await;
        check_stopped_worker_claim(true).await;
    }

    async fn check_stopped_worker_claim(follow: bool) {
        use super::super::{pm_runtime as pm, queued_delivery as queue};
        use crate::agent::objective::TurnOrigin;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        let db = crate::storage::db::connect_startup(&format!("sqlite:{path}/pm.db")).await.unwrap();
        let session = pm::ensure_project_pm(&db, path, "model", "safe", 2).await.unwrap().session_id;
        let item = pm::create_work_item(&db, &session, path, "job", "job", Some("fixture"), None, 1).await.unwrap();
        let worker = pm::start_worker(&db, &session, &item.id, "start", None).await.unwrap().worker_session_id;
        if follow {
            let start = queue::claim_next_background(&db, &worker).await.unwrap().unwrap();
            Box::pin(admit_turn_with_queue_claim(&db, &crate::ChatRunControl::pending(),
                &worker, Some(&start.root_turn_id), &start.content, TurnOrigin::User,
                Some((&start.id, start.attempts)))).await.unwrap();
            pm::message_worker(&db, &session, &item.id, "follow", "follow-up").await.unwrap();
            pm::worker_transition(&db, &worker, "done", Some("accepted")).await.unwrap();
        }
        let claim = queue::claim_next_background(&db, &worker).await.unwrap().unwrap();
        assert_eq!(claim.client_message_id, if follow { "pm-message:follow" } else { "pm-start:start" });
        let stopped = crate::tools::pm_runtime::execute("pm_stop_worker",
            serde_json::json!({"work_item_id":item.id,"reason":"operator stop"}),
            &crate::tools::ExecCtx {
                cwd: dir.path().into(), db: Some(db.clone()), session_id: Some(session.clone()),
                root_turn_id: None, task_id: None, outer_receipt_id: None, mutation_permit: None,
                knowledge_library_ids: None, settings: None,
            }).await.unwrap();
        assert!(!stopped.is_error, "{}", stopped.content);
        assert_eq!(queue::status_of(&db, &worker, &claim.id).await.unwrap().unwrap().status, "failed");

        // The queue consumer still has the row in memory. The stop won the race.
        let late = Box::pin(admit_persisted_chat_turn_with_origin(&db, &crate::ChatRunControl::pending(),
            &worker, Some(&claim.root_turn_id), &claim.content, TurnOrigin::User)).await;
        let counts: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM messages WHERE id=?1),
                    (SELECT COUNT(*) FROM chat_turn_state WHERE root_turn_id=?1),
                    (SELECT COUNT(*) FROM chat_run_controls WHERE root_turn_id=?1)")
            .bind(&claim.root_turn_id).fetch_one(&db).await.unwrap();
        assert_eq!(counts, (0, 0, 0), "stopped dispatch must not admit a turn");
        assert!(matches!(late, Err(err) if err.to_string().contains("stopped worker dispatch")));
        let terminal = pm::worker_status(&db, &session, &item.id).await.unwrap().work_item;
        let expected = if follow { ("done", Some("accepted")) } else { ("blocked", Some("operator stop")) };
        assert_eq!((terminal.status.as_str(), terminal.acceptance_evidence.as_deref()), expected);
    }

    #[tokio::test]
    async fn dot048b_pm_sixth_result_survives_claim_and_ack_interruptions_once() {
        use super::super::{pm_runtime as pm, queued_delivery as queue};
        use crate::agent::objective::TurnOrigin;
        use crate::storage::db::connect_startup;
        use crate::util::no_window::NoWindow;
        const CHILD: &str = "CF_DOT048B_CRASH_WORKER";
        if let Ok(worker) = std::env::var(CHILD) {
            assert_eq!(std::fs::read_to_string("worker.fixture").unwrap(), worker);
            let db = connect_startup("sqlite:pm.db").await.unwrap();
            pm::worker_transition(&db, &worker, "done", Some("accepted")).await.unwrap();
            // Process exit skips pool shutdown and Rust destructors after the receipt commit.
            std::process::exit(71);
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        let url = format!("sqlite:{path}/pm.db");
        let db = connect_startup(&url).await.unwrap();
        let session = pm::ensure_project_pm(&db, path, "model", "safe", 2).await.unwrap().session_id;
        let item = pm::create_work_item(&db, &session, path, "job", "job", Some("fixture"), None, 1).await.unwrap();
        let worker = pm::start_worker(&db, &session, &item.id, "start", None).await.unwrap().worker_session_id;
        let start = queue::claim_next_background(&db, &worker).await.unwrap().unwrap();
        Box::pin(admit_turn_with_queue_claim(&db, &crate::ChatRunControl::pending(),
            &worker, Some(&start.root_turn_id), &start.content, TurnOrigin::User,
            Some((&start.id, start.attempts)))).await.unwrap();
        for i in 0..5 {
            queue::enqueue(&db, &session, "ordinary", &format!("ordinary:{i}"), None).await.unwrap();
        }
        db.close().await;
        std::fs::write(dir.path().join("worker.fixture"), &worker).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap()).no_window()
            .current_dir(dir.path()).env(CHILD, &worker)
            .args(["--exact", "commands::chat::tests::dot048b_pm_sixth_result_survives_claim_and_ack_interruptions_once", "--nocapture"])
            .status().unwrap();
        assert_eq!(status.code(), Some(71));

        let db = connect_startup(&url).await.unwrap();
        pm::reconcile_runtime(&db).await.unwrap();
        let result = pm::worker_status(&db, &session, &item.id).await.unwrap().work_item;
        assert_eq!(result.status, "done");
        assert_eq!(result.acceptance_evidence.as_deref(), Some("accepted"));
        // Retire only the five fixture messages. Never acknowledge the PM result by hand.
        let old = queue::fail_pending(&db, &session, "fixture retired").await.unwrap();
        assert_eq!(old.len(), 5);
        assert!(old.iter().all(|row| row.content == "ordinary"));
        let peer = connect_startup(&url).await.unwrap();
        let (a, b) = tokio::join!(pm::retry_worker_wakeups(&db), pm::retry_worker_wakeups(&peer));
        a.unwrap();
        b.unwrap();
        peer.close().await;
        let claim = queue::claim_next_background(&db, &session).await.unwrap().unwrap();
        assert_eq!(claim.client_message_id, format!("pm-transition:{}:done", item.id));
        assert_eq!(serde_json::from_str::<serde_json::Value>(&claim.content).unwrap()["detail"], "accepted");
        db.close().await;

        let db = connect_startup(&url).await.unwrap();
        queue::restore_interrupted_claims(&db).await.unwrap();
        // An interrupted acknowledgement must roll back the incoming message and turn together.
        sqlx::query("CREATE TRIGGER interrupt_ack BEFORE UPDATE OF status ON queued_dispatch_messages
                     WHEN NEW.status='delivered' BEGIN SELECT RAISE(ABORT, 'synthetic ack fault'); END")
            .execute(&db).await.unwrap();
        let consume = || consume_queued_head(&db, &session, false, |row| {
            let db = &db;
            let session = &session;
            async move {
                Box::pin(admit_turn_with_queue_claim(db, &crate::ChatRunControl::pending(),
                    session, Some(&row.root_turn_id), &row.content, TurnOrigin::User, Some((&row.id, row.attempts)))).await?;
                Err(AppError::Other("synthetic lost reply after commit".into()))
            }
        });
        let counts = "SELECT (SELECT COUNT(*) FROM messages WHERE session_id=?1 AND role='user'),
                             (SELECT COUNT(*) FROM chat_turn_state WHERE session_id=?1)";
        assert!(consume().await.unwrap_err().to_string().contains("synthetic ack fault"));
        assert_eq!(sqlx::query_as::<_, (i64, i64)>(counts).bind(&session).fetch_one(&db).await.unwrap(), (0, 0));
        sqlx::query("DROP TRIGGER interrupt_ack").execute(&db).await.unwrap();
        let (a, b) = tokio::join!(consume(), consume());
        let failures: Vec<_> = [a, b].into_iter().filter_map(Result::err).collect();
        assert_eq!(failures.len(), 1);
        assert!(failures[0].to_string().contains("synthetic lost reply after commit"));
        db.close().await;

        let db = connect_startup(&url).await.unwrap();
        pm::reconcile_runtime(&db).await.unwrap();
        queue::restore_interrupted_claims(&db).await.unwrap();
        let replay = Box::pin(admit_persisted_chat_turn_with_origin(&db, &crate::ChatRunControl::pending(),
            &session, Some(&claim.root_turn_id), &claim.content, TurnOrigin::User)).await;
        assert!(matches!(replay, Err(error) if error.to_string().contains("already delivered")));
        let receipt = queue::status_of(&db, &session, &claim.id).await.unwrap().unwrap();
        assert_eq!(receipt.status, "delivered");
        assert_eq!(receipt.attempts, 3);
        assert!(queue::pending(&db, &session).await.unwrap().is_empty());
        assert!(queue::pending(&db, &worker).await.unwrap().is_empty());
        assert_eq!(sqlx::query_as::<_, (i64, i64)>(counts).bind(&session).fetch_one(&db).await.unwrap(), (1, 1));
        assert_eq!(sqlx::query_as::<_, (i64, i64)>(counts).bind(&worker).fetch_one(&db).await.unwrap(), (1, 1));
        let body: String = sqlx::query_scalar("SELECT m.content FROM messages m JOIN chat_turn_state t
            ON t.session_id=m.session_id AND t.root_turn_id=m.id WHERE m.session_id=? AND m.id=?")
            .bind(&session).bind(&claim.root_turn_id).fetch_one(&db).await.unwrap();
        assert_eq!(body, claim.content);
    }

    #[tokio::test]
    async fn m312_startup_queue_precedes_wake_and_survives_interrupted_claim() {
        use super::super::queued_delivery as queue;
        use crate::agent::objective::TurnOrigin;
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite:{}", dir.path().join("queue.db").display());
        let pool = crate::storage::db::connect_startup(&url).await.unwrap();
        let session = "synthetic-m312";
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES (?,'synthetic','/synthetic','model',1,1,'thin')").bind(session).execute(&pool).await.unwrap();
        crate::agent::retired_schedule_fixture::legacy_wake_query!("{legacy_wake_row}(id,session_id,prompt,source,next_at,status,created_at) VALUES ('thin-source-repair-synthetic',?,'synthetic wake','agent_decided',1,'pending',1)").bind(session).execute(&pool).await.unwrap();
        let waiting = crate::agent::thin_state::ThinState {
            state: crate::agent::thin_state::SessionState::WaitingWake,
            waiting_for: Some("synthetic repair".into()),
            wake_source: Some("pending wakeup：thin-source-repair-synthetic".into()),
            ..crate::agent::thin_state::ThinState::running()
        };
        crate::agent::thin_state::save(&pool, session, &waiting).await.unwrap();
        let row = queue::enqueue(&pool, session, "synthetic queued request", "client", Some("synthetic-root")).await.unwrap();
        let wake = admit_persisted_chat_turn_with_origin(&pool, &crate::ChatRunControl::pending(), session, None, "synthetic wake", TurnOrigin::SystemWake).await;
        assert!(matches!(wake, Err(error) if error.to_string().contains("queued user message takes precedence")));
        assert_eq!(queue::claim_next(&pool, session).await.unwrap().unwrap().id, row.id);
        pool.close().await;
        let pool = crate::storage::db::connect_startup(&url).await.unwrap();
        queue::restore_interrupted_claims(&pool).await.unwrap();
        let busy = true;
        consume_queued_head(&pool, session, busy, |_| async { panic!("an active turn must retain the queue head") }).await.unwrap();
        assert_eq!(queue::status_of(&pool, session, &row.id).await.unwrap().unwrap().attempts, 1);
        tokio::time::timeout(std::time::Duration::from_secs(30), consume_queued_head(&pool, session, false, |row| {
            let pool = &pool;
            async move {
                admit_turn_with_queue_claim(pool, &crate::ChatRunControl::pending(), session,
                    Some(&row.root_turn_id), &row.content, TurnOrigin::User, Some((&row.id, row.attempts))).await?;
                Ok(())
            }
        })).await.unwrap().unwrap();
        assert_eq!(queue::status_of(&pool, session, &row.id).await.unwrap().unwrap().status, "delivered");
        let messages: Vec<String> = sqlx::query_scalar("SELECT content FROM messages WHERE session_id=? AND role='user'").bind(session).fetch_all(&pool).await.unwrap();
        assert_eq!(messages, [row.content]);
    }

    #[tokio::test]
    async fn m310b_system_wake_text_cannot_revoke_a_persisted_delivery_grant() {
        use crate::agent::objective::TurnOrigin;
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite:{}", dir.path().join("incident.db").display());
        let pool = crate::storage::db::connect_startup(&url).await.unwrap();
        let message = "核对合成交付任务。";
        let (session, root) = super::super::session::m310b_materialize_authorized_dispatch(&pool, message).await;
        let first = admit_persisted_chat_turn_with_origin(&pool, &crate::ChatRunControl::pending(), &session, Some(&root), message, TurnOrigin::User).await.unwrap();
        sqlx::query("UPDATE chat_turn_state SET status='completed',terminal_reason='completed',completed_at=updated_at WHERE root_turn_id=?").bind(&first.root_turn_id).execute(&pool).await.unwrap();
        sqlx::query("UPDATE chat_run_controls SET status='completed',settled_at=updated_at WHERE root_turn_id=?").bind(&first.root_turn_id).execute(&pool).await.unwrap();
        pool.close().await;
        let pool = crate::storage::db::connect_startup(&url).await.unwrap();
        let wake = admit_persisted_chat_turn_with_origin(&pool, &crate::ChatRunControl::pending(), &session, None, "不要推送旧提交；系统恢复后核对当前交付。", TurnOrigin::SystemWake).await.unwrap();
        assert_eq!(wake.contract.capability, crate::agent::TurnCapability::Deliver);
        assert!(crate::agent::fetch_session_delivery_authorized(&pool, &session).await);
        crate::agent::permission_gateway::DesktopPermissionGateway::m310b_ready_permission(pool, &session, &wake.root_turn_id).await;
    }

    #[tokio::test]
    async fn archived_workspace_new_request() {
        use crate::util::no_window::NoWindow;
        use crate::agent::execution_workspace::{allocate_or_attach, ExecutionWorkspaceRequest};
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().canonicalize().unwrap().join("project");
        std::fs::create_dir(&repo).unwrap();
        for args in [vec!["init", "-b", "main"], vec!["-c", "user.name=test", "-c", "user.email=test@example.org", "commit", "--allow-empty", "-m", "fixture"]] {
            assert!(std::process::Command::new("git").no_window().current_dir(&repo).args(args).status().unwrap().success());
        }
        let url = format!("sqlite://{}?mode=rwc",tmp.path().join("db.sqlite").display());
        let db = crate::storage::db::connect(&url).await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('s','fixture',?,'model',1,1,'thin')").bind(repo.to_str().unwrap()).execute(&db).await.unwrap();
        let request = |objective_id| ExecutionWorkspaceRequest { objective_id, session_id:Some("s".into()), source_cwd:repo.clone(), workspace_container:tmp.path().join("isolated"), process_instance:crate::agent::objective::current_process_instance() };
        let old = admit_persisted_chat_turn(&db,&crate::ChatRunControl::pending(),"s",Some("old"),"修改模块 A").await.unwrap();
        let prior = allocate_or_attach(&db,request(old.objective.id.clone())).await.unwrap();
        sqlx::raw_sql("UPDATE execution_workspaces SET state='closed',lease_owner=NULL,lease_expires_at=NULL; UPDATE chat_turn_state SET status='completed',terminal_reason='completed',completed_at=updated_at; UPDATE chat_run_controls SET status='completed',settled_at=updated_at;").execute(&db).await.unwrap();
        db.close().await;
        let db = crate::storage::db::connect_startup(&url).await.unwrap();
        sqlx::raw_sql("UPDATE sessions SET delivery_authorized=1; INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('log','s','assistant','old answer',2); INSERT INTO tool_calls(id,message_id,tool_name,arguments,result,status,created_at) VALUES ('read','log','read_file','{}','ok','done',2);").execute(&db).await.unwrap();
        let admit = || async { admit_persisted_chat_turn(&db,&crate::ChatRunControl::pending(),"s",Some("next"),"修改模块 B").await };
        for (set,reset) in [
            ("UPDATE objectives SET side_effect_started=1", "UPDATE objectives SET side_effect_started=0"),
            ("UPDATE tool_calls SET status='pending'", "UPDATE tool_calls SET status='done'"),
            ("UPDATE chat_turn_state SET completed_at=NULL", "UPDATE chat_turn_state SET completed_at=updated_at"),
        ] {
            sqlx::query(set).execute(&db).await.unwrap();
            assert!(admit().await.unwrap_err().to_string().contains("MANAGED_WORKSPACE_ARCHIVED"));
            sqlx::query(reset).execute(&db).await.unwrap();
        }
        sqlx::raw_sql("INSERT INTO tool_calls(id,message_id,tool_name,arguments,status,created_at) VALUES ('err','log','bash','{}','error',3),('deny','log','bash','{}','denied',4),('blocked','log','deliver_changes','{}','blocked',5);
            CREATE TABLE IF NOT EXISTS background_tasks(session_id TEXT,status TEXT,wake_state TEXT);
            INSERT INTO background_tasks(session_id,status,wake_state) VALUES ('s','exited','none'),('s','failed','none'),('s','timed_out','none');
            INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('past','s','user','first',1),('older','s','user','second',2);
            UPDATE chat_task_segments SET ordinal=3;
            INSERT INTO chat_task_segments(id,session_id,ordinal,title,status,goal_root_turn_id,created_at,updated_at) VALUES ('past','s',1,'past','completed','past',1,2),('older','s',2,'older','completed','older',1,2);
            INSERT INTO chat_turn_state(root_turn_id,session_id,task_segment_id,revision,phase,status,started_at,updated_at,completed_at,terminal_reason)
            VALUES ('past','s','past',1,'finalizing','interrupted',1,2,2,'restart'),('older','s','older',1,'finalizing','cancelled',1,2,2,'superseded_by_new_input');
            UPDATE chat_turn_state SET status='finalizing',terminal_reason='failed_setup' WHERE root_turn_id='old';").execute(&db).await.unwrap();
        let owner = crate::ChatRunControl::pending();
        sqlx::query("INSERT INTO session_liveness_leases(session_id,root_turn_id,owner_kind,owner_id,process_instance,started_at,heartbeat_at,deadline_at,channel_alive,display_kind,display_summary,updated_at) VALUES ('s','next','model',?,?,1,1,9999999999999,1,'model','test',1)").bind(&owner.run_instance_id).bind(crate::agent::objective::current_process_instance()).execute(&db).await.unwrap();
        let (a,b) = tokio::join!(admit_persisted_chat_turn(&db,&owner,"s",Some("next"),"修改模块 B"),admit());
        assert_ne!(a.is_ok(),b.is_ok(),"{a:?} {b:?}");
        let next = a.or(b).unwrap();
        assert!(!crate::agent::fetch_session_delivery_authorized(&db,"s").await);
        assert!(resolve_chat_execution_cwd(||panic!(),&db,&next.objective.id,"s",tmp.path().to_str().unwrap(),crate::agent::TurnCapability::Implement).await.unwrap_err().to_string().contains("未回退"));
        let fresh = allocate_or_attach(&db,request(next.objective.id.clone())).await.unwrap();
        assert_ne!(next.objective.id,old.objective.id);
        assert_ne!(fresh.worktree_path,prior.worktree_path);
        assert_ne!(fresh.worktree_path,repo);
        assert_eq!(sqlx::query_scalar::<_,i64>("SELECT COUNT(*) FROM messages WHERE session_id='s'").fetch_one(&db).await.unwrap(),5);
        assert_eq!(sqlx::query_scalar::<_,String>("SELECT state FROM execution_workspaces WHERE objective_id=?").bind(&old.objective.id).fetch_one(&db).await.unwrap(),"closed");
        assert_eq!(crate::agent::model_transport::tests::fixture_dispatch_round(db.clone(),"s","next",false,false).await.unwrap(),"verified-local-answer");
        sqlx::query("UPDATE chat_run_controls SET status='completed',settled_at=updated_at WHERE root_turn_id='next'").execute(&db).await.unwrap();
        assert!(admit().await.is_err());
    }

    #[tokio::test]
    async fn review_cross_turn_orphan_interruption_is_not_a_source_checkout() {
        let pool = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode)
            VALUES ('s','fixture','/synthetic/unrelated','model',1,1,'thin');
            CREATE TABLE IF NOT EXISTS thin_restart_interruptions(root_turn_id TEXT PRIMARY KEY,session_id TEXT NOT NULL,process_instance TEXT NOT NULL);
            INSERT INTO objectives(id,kind,session_id,root_turn_id,status,decision_type,domain,requested_acceptance,created_at,updated_at,completed_at,evidence_ref,reached_acceptance)
            VALUES ('a','local_mutation','s','ra','legacy_orphan','continue','chat','validated_change',1,1,NULL,NULL,NULL),
                   ('b','local_mutation','s','rb','completed','complete','chat','validated_change',2,2,2,'fixture','validated_change');
            INSERT INTO chat_task_segments(id,session_id,ordinal,title,status,goal_root_turn_id,created_at,updated_at)
            VALUES ('sa','s',1,'a','active','ra',1,1),('sb','s',2,'b','completed','rb',2,2);
            INSERT INTO chat_turn_state(root_turn_id,session_id,objective_id,task_segment_id,revision,phase,status,started_at,updated_at,completed_at,terminal_reason)
            VALUES ('ra','s','a','sa',1,'working','active',1,1,NULL,NULL),
                   ('rb','s','b','sb',1,'finalizing','completed',2,2,2,'completed');
            INSERT INTO execution_workspaces(id,objective_id,session_id,repo_identity,repo_root,git_common_dir,worktree_path,worktree_identity,branch_name,base_ref,base_sha,state,created_at,updated_at)
            SELECT id,id,'s','repo','/synthetic','/synthetic/.git','/synthetic/'||id,id,id,'HEAD','base','cleanup_pending',1,1 FROM objectives;
            INSERT INTO task_runs(id,session_id,title,description,status,cwd,sub_session_id,created_at,read_only)
            VALUES ('review','parent','fixture','fixture','running','/synthetic/unrelated','s','1',1);
            INSERT INTO thin_restart_interruptions VALUES ('ra','s','old-process');")
            .execute(&pool).await.unwrap();
        let turn = admit_persisted_chat_turn(&pool, &crate::ChatRunControl::pending(), "s", Some("rc"), "hello").await.unwrap();
        assert_eq!(turn.objective.kind, crate::agent::objective::ObjectiveKind::Informational);
        let read = || resolve_chat_execution_cwd(
            || panic!("no attach"), &pool, &turn.objective.id, "s", "/synthetic/unrelated", turn.contract.capability,
        );
        let error = read().await.expect_err("unsettled A must prevent silent fallback for C");
        assert_eq!(setup_failure_reason(&error), REVIEW_UNVERIFIED);
        sqlx::query("UPDATE chat_turn_state SET completed_at=4,terminal_reason='completed' WHERE root_turn_id='ra'")
            .execute(&pool).await.unwrap();
        assert_eq!(read().await.unwrap(), std::path::Path::new("/synthetic/unrelated"));
    }

    #[tokio::test]
    async fn review_restart_unbound_must_not_launch_in_another_checkout() {
        let pool = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('restart','fixture','/synthetic/unrelated','model',1,1,'thin')")
            .execute(&pool).await.unwrap();
        for prior in ["a", "b"] {
            sqlx::query("INSERT INTO objectives(id,kind,session_id,status,decision_type,domain,requested_acceptance,created_at,updated_at,evidence_ref,reached_acceptance,completed_at) VALUES (?,'local_mutation','restart','completed','complete','chat','validated_change',1,1,'fixture','validated_change',1)")
                .bind(prior).execute(&pool).await.unwrap();
            sqlx::query("INSERT INTO execution_workspaces(id,objective_id,session_id,repo_identity,repo_root,git_common_dir,worktree_path,worktree_identity,branch_name,base_ref,base_sha,state,created_at,updated_at) VALUES (?,?,'restart','fixture','/synthetic','/synthetic/.git',?,?,?,'HEAD','base','cleanup_pending',1,1)")
                .bind(prior).bind(prior).bind(format!("/synthetic/{prior}")).bind(prior).bind(prior).execute(&pool).await.unwrap();
        }
        let turn = admit_persisted_chat_turn(&pool, &crate::ChatRunControl::pending(), "restart", None, "hello").await.unwrap();
        let resolve = || resolve_chat_execution_cwd(
            || panic!("no attach"), &pool, &turn.objective.id, "restart",
            "/synthetic/unrelated", crate::agent::TurnCapability::ReviewOnly,
        );
        assert_eq!(resolve().await.unwrap(), std::path::Path::new("/synthetic/unrelated"));
        sqlx::query("CREATE TABLE IF NOT EXISTS thin_restart_interruptions(root_turn_id TEXT PRIMARY KEY, session_id TEXT NOT NULL, process_instance TEXT NOT NULL)").execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO thin_restart_interruptions VALUES (?,'restart','previous')")
            .bind(&turn.root_turn_id).execute(&pool).await.unwrap();
        let error = resolve().await.expect_err("restart must stop before shell launch");
        assert!(setup_failure_reason(&error).contains("复查目标不可验证"));
    }

    #[tokio::test]
    async fn review_only_admitted_workspace_observes_without_claiming() {
        use crate::agent::execution_workspace::{allocate_or_attach, ExecutionWorkspaceRequest};
        use crate::util::no_window::NoWindow;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        for args in [vec!["init", "-b", "main"], vec!["-c", "user.name=Fixture", "-c", "user.email=test@example.invalid", "commit", "--allow-empty", "-m", "base"]] {
            assert!(std::process::Command::new("git").no_window().current_dir(&root).args(args).output().unwrap().status.success());
        }
        let pool = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('observe','fixture',?,'model',1,1,'thin')")
            .bind(root.to_str().unwrap()).execute(&pool).await.unwrap();
        let admitted = admit_persisted_chat_turn(&pool, &crate::ChatRunControl::pending(), "observe", None, "fixture").await.unwrap();
        let id = &admitted.objective.id;
        let workspace = allocate_or_attach(&pool, ExecutionWorkspaceRequest {
            objective_id: id.clone(), session_id: Some("observe".into()), source_cwd: root.clone(),
            workspace_container: tmp.path().join("managed"), process_instance: "fixture-owner".into(),
        }).await.unwrap();
        std::fs::write(workspace.worktree_path.join("draft"), "pending").unwrap();
        let read = || resolve_chat_execution_cwd(
            || panic!("must not attach"), &pool, id, "observe", root.to_str().unwrap(),
            crate::agent::TurnCapability::ReviewOnly,
        );
        let observed = read().await.unwrap();
        assert_eq!(observed, workspace.worktree_path);
        assert_eq!(std::fs::read_to_string(observed.join("draft")).unwrap(), "pending");
        sqlx::query("UPDATE execution_workspaces SET branch_name='stale' WHERE objective_id=?")
            .bind(id).execute(&pool).await.unwrap();
        assert!(read().await.is_err());
        let owner: String = sqlx::query_scalar("SELECT lease_owner FROM execution_workspaces WHERE objective_id=?")
            .bind(id).fetch_one(&pool).await.unwrap();
        assert_eq!(owner, "fixture-owner");
    }

    #[tokio::test]
    async fn review_only_admitted_workspace_must_not_fall_back_after_identity_loss() {
        let pool = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('review','fixture','/synthetic','model',1,1,'thin')")
            .execute(&pool).await.unwrap();
        let admitted = admit_persisted_chat_turn(
            &pool, &crate::ChatRunControl::pending(), "review", Some("review-root"), "hello",
        ).await.unwrap();
        let id = &admitted.objective.id;
        let resolve = || resolve_chat_execution_cwd(
            || panic!("review must not use the application workspace allocator"),
            &pool, id, "review", "/synthetic", crate::agent::TurnCapability::ReviewOnly,
        );
        assert_eq!(resolve().await.unwrap(), std::path::Path::new("/synthetic"));
        // The admitted task still remembers its worktree, but its registration is gone.
        let changed = sqlx::query("UPDATE objectives SET repo_identity='fake-repo',worktree_identity='fake-tree' WHERE id=?")
            .bind(id).execute(&pool).await.unwrap();
        assert_eq!(changed.rows_affected(), 1);
        assert!(resolve().await.is_err(), "lost registration silently selected source");
    }

    #[tokio::test]
    async fn m209_system_wake_admits_a_fresh_turn_after_settlement() {
        use crate::agent::objective::TurnOrigin;
        let pool = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('synthetic-wake','fixture','/synthetic','model',1,1,'thin')").execute(&pool).await.unwrap();
        let first = admit_persisted_chat_turn_with_origin(&pool, &crate::ChatRunControl::pending(), "synthetic-wake", Some("old-wake-root"), "original task", TurnOrigin::User).await.unwrap();
        sqlx::query("UPDATE chat_turn_state SET status='completed',terminal_reason='completed',completed_at=1 WHERE root_turn_id=?").bind(&first.root_turn_id).execute(&pool).await.unwrap();
        sqlx::query("UPDATE objectives SET status='completed',decision_type='complete',evidence_ref='synthetic-receipt',reached_acceptance=requested_acceptance,completed_at=1,recovery_owner=NULL,remediation_id=NULL,lease_owner=NULL,lease_expires_at=NULL WHERE id=?").bind(&first.objective.id).execute(&pool).await.unwrap();
        sqlx::query("UPDATE chat_run_controls SET status='completed',settled_at=1,updated_at=1 WHERE session_id='synthetic-wake'").execute(&pool).await.unwrap();
        let second = admit_persisted_chat_turn_with_origin(&pool, &crate::ChatRunControl::pending(), "synthetic-wake", None, "resume", TurnOrigin::SystemWake).await.unwrap();
        assert_ne!(second.root_turn_id, first.root_turn_id);
        assert_eq!(second.objective.id, first.objective.id, "recovery must not allocate an unrelated task/worktree");
        assert!(!second.already_settled, "old settled root must not suppress this wake");
        let status: String = sqlx::query_scalar("SELECT status FROM chat_turn_state WHERE root_turn_id=?").bind(&second.root_turn_id).fetch_one(&pool).await.unwrap();
        assert_eq!(status, "active");
        let tagged: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM thin_system_wake_roots WHERE root_turn_id=?").bind(&second.root_turn_id).fetch_one(&pool).await.unwrap();
        assert_eq!(tagged, 1);
    }

    #[tokio::test]
    async fn dot048_first_turn_enters_liveness_scan_before_any_refresh() {
        use crate::agent::{thin_restart::ResumeOrigin, thin_state};
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        let session = "synthetic-first-turn";
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode)
                     VALUES (?, 'fixture', '/synthetic', 'model', 1, 1, 'thin')")
            .bind(session).execute(&db).await.unwrap();
        let receipt = admit_persisted_chat_turn(
            &db, &crate::ChatRunControl::pending(), session, Some("first-root"), "first task",
        ).await.unwrap();
        assert!(!receipt.already_settled);
        let now = crate::agent::turn_view::now();
        let stale = now + 3_600_000;
        let heartbeat = ResumeOrigin::Heartbeat;
        // The original process still owns this turn, even without a local callback.
        assert!(heartbeat.candidates(&db, stale, |_| false).await.unwrap().is_empty());
        sqlx::query("UPDATE chat_run_controls SET created_process_instance='2147483647:unknown-process-start'
                     WHERE root_turn_id=? AND status='active'")
            .bind(&receipt.root_turn_id).execute(&db).await.unwrap();
        assert!(heartbeat.candidates(&db, now, |_| false).await.unwrap().is_empty());
        assert!(heartbeat.candidates(&db, stale, |id| id == session).await.unwrap().is_empty());
        assert_eq!(heartbeat.candidates(&db, stale, |_| false).await.unwrap(), vec![session]);
        assert!(thin_state::load(&db, session).await.unwrap().is_none(), "a scan must not create a running projection");

        // A missing projection alone cannot authorize recovery.
        for (block, restore) in [
            ("UPDATE chat_run_controls SET status='cancel_requested', cancel_requested_at=1",
             "UPDATE chat_run_controls SET status='active', cancel_requested_at=NULL"),
            ("UPDATE messages SET role='assistant' WHERE id='first-root'",
             "UPDATE messages SET role='user' WHERE id='first-root'"),
            ("UPDATE chat_turn_state SET status='waiting'",
             "UPDATE chat_turn_state SET status='active'"),
            ("INSERT INTO thin_session_state(session_id,state,updated_at) VALUES ('synthetic-first-turn','waiting_user',1)",
             "DELETE FROM thin_session_state WHERE session_id='synthetic-first-turn'"),
            ("INSERT INTO thin_session_state(session_id,state,updated_at) VALUES ('synthetic-first-turn','ended',1)",
             "DELETE FROM thin_session_state WHERE session_id='synthetic-first-turn'"),
        ] {
            assert_eq!(sqlx::query(block).execute(&db).await.unwrap().rows_affected(), 1);
            assert!(heartbeat.candidates(&db, stale, |_| false).await.unwrap().is_empty(), "{block}");
            sqlx::query(restore).execute(&db).await.unwrap();
            assert_eq!(heartbeat.candidates(&db, stale, |_| false).await.unwrap(), vec![session]);
        }
        sqlx::query("UPDATE chat_run_controls SET status='cancelled', settled_at=? WHERE root_turn_id=?")
            .bind(now).bind(&receipt.root_turn_id).execute(&db).await.unwrap();
        assert!(heartbeat.candidates(&db, stale, |_| false).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn dot048_first_turn_does_not_create_a_thin_state_for_legacy() {
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        let session = "synthetic-legacy-turn";
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode)
                     VALUES (?, 'fixture', '/synthetic', 'model', 1, 1, 'legacy')")
            .bind(session).execute(&db).await.unwrap();
        admit_persisted_chat_turn(
            &db, &crate::ChatRunControl::pending(), session, Some("legacy-root"), "legacy task",
        ).await.unwrap();
        let mode: String = sqlx::query_scalar("SELECT delivery_mode FROM sessions WHERE id=?")
            .bind(session).fetch_one(&db).await.unwrap();
        assert_eq!(mode, "legacy");
        assert!(crate::agent::thin_state::load(&db, session).await.unwrap().is_none());
    }

    /// M206: a fresh human admission reopens any ended projection atomically.
    #[tokio::test]
    async fn m206_ended_session_admission_reopens_and_records_exact_started_root() {
        let pool = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('m206-admit','synthetic','/synthetic','model',1,1,'thin')").execute(&pool).await.unwrap();
        crate::agent::thin_state::save(&pool,"m206-admit", &crate::agent::thin_state::ThinState::ended("PR #917 已合并", "synthetic")).await.unwrap();
        let receipt = admit_persisted_chat_turn(&pool,&crate::ChatRunControl::pending(),"m206-admit",Some("m206-new-root"),"synthetic next task").await.unwrap();
        assert_eq!(receipt.root_turn_id,"m206-new-root");
        assert!(!receipt.already_settled);
        assert_eq!(crate::agent::thin_state::load(&pool,"m206-admit").await.unwrap().unwrap().state,crate::agent::thin_state::SessionState::Running);
        let durable = crate::agent::dispatch::load_delivery_receipt(&pool,"m206-admit","m206-new-root","synthetic next task").await.unwrap().unwrap();
        assert_eq!(durable.status,"started");
        assert!(durable.turn_exists);
    }

    /// M129 R3: two open candidates is a bookkeeping ambiguity, not a refusal.
    /// The message still starts a turn and both prior objectives stay intact.
    #[tokio::test]
    async fn ambiguous_objective_identity_never_refuses_the_message() {
        let dir = std::env::temp_dir().join(format!("cf-chat-m129-amb-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = crate::storage::db::connect(dir.join("chat.sqlite").to_str().unwrap())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO sessions (id, title, cwd, model_id, created_at, updated_at)
             VALUES ('m129-amb', 'title', '/tmp', 'model', 1, 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        for (index, objective) in ["m129-amb-a", "m129-amb-b"].iter().enumerate() {
            let ordinal = (index + 1) as i64;
            sqlx::query(
                "INSERT INTO messages (id, session_id, role, content, created_at)
                 VALUES (?, 'm129-amb', 'user', '实现一项', 1)",
            )
            .bind(objective)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO chat_task_segments
                 (id, session_id, ordinal, title, status, goal_root_turn_id, created_at, updated_at)
                 VALUES (?, 'm129-amb', ?, '一轮', 'active', ?, 1, 1)",
            )
            .bind(format!("{objective}-segment"))
            .bind(ordinal)
            .bind(objective)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO objectives
                 (id, kind, session_id, root_turn_id, status, decision_type, domain,
                  requested_acceptance, created_at, updated_at)
                 VALUES (?, 'local_mutation', 'm129-amb', ?, 'active', 'continue',
                         'code', '测试通过', 1, 1)",
            )
            .bind(objective)
            .bind(objective)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO chat_turn_state
                 (root_turn_id, session_id, task_segment_id, objective_id, phase, status,
                  started_at, updated_at)
                 VALUES (?, 'm129-amb', ?, ?, 'planning', 'active', 1, 1)",
            )
            .bind(objective)
            .bind(format!("{objective}-segment"))
            .bind(objective)
            .execute(&pool)
            .await
            .unwrap();
        }

        let control = crate::ChatRunControl::pending();
        let receipt = admit_persisted_chat_turn(&pool, &control, "m129-amb", None, "继续")
            .await
            .expect("ambiguity must not refuse the user's message");
        assert!(
            receipt.objective.id != "m129-amb-a" && receipt.objective.id != "m129-amb-b",
            "the new turn must not silently overwrite either open objective"
        );
        let still_open: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM objectives WHERE status='active' AND id IN ('m129-amb-a','m129-amb-b')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(still_open, 2, "both candidates must stay for system reconciliation");
        pool.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn m144_admission_retries_a_real_concurrent_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chat.sqlite");
        let initialized = crate::storage::db::connect(path.to_str().unwrap()).await.unwrap();
        sqlx::query("INSERT INTO sessions (id,title,cwd,model_id,created_at,updated_at) VALUES ('m144','synthetic','/tmp','model',1,1)")
            .execute(&initialized).await.unwrap();
        initialized.close().await;
        // Contention belongs to the statements this test drives, not to the
        // connections' own handshake. Three connections opening at once with a
        // zero busy timeout lose the race to switch the file into WAL and fail
        // with code 5 on Windows before the admission retry under test ever
        // runs. Connection setup therefore keeps a real timeout, and every
        // established connection drops it back to zero so a contended
        // `BEGIN IMMEDIATE` still fails fast exactly as production would.
        let pool = SqlitePoolOptions::new().min_connections(3).max_connections(3)
            .after_connect(|connection: &mut sqlx::SqliteConnection, _meta: sqlx::pool::PoolConnectionMetadata| {
                Box::pin(async move {
                    sqlx::query("PRAGMA busy_timeout = 0").execute(&mut *connection).await?;
                    Ok(())
                })
            })
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&path)
                .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
                .busy_timeout(std::time::Duration::from_secs(5))).await.unwrap();
        let mut held = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        sqlx::query("UPDATE sessions SET updated_at=2 WHERE id='m144'").execute(&mut *held).await.unwrap();
        // Establish the precondition without relying on wall time: this
        // transaction really does own SQLite's write lock, and a second
        // connection cannot write through it (zero busy_timeout => code 5).
        let blocked = sqlx::query("UPDATE sessions SET updated_at=3 WHERE id='m144'")
            .execute(&pool)
            .await
            .expect_err("the held write lock must block an independent writer");
        assert_eq!(
            blocked.as_database_error().and_then(|error| error.code()).as_deref(),
            Some("5"),
            "the precondition must be SQLITE_BUSY, not an unrelated database error"
        );
        let contender = pool.clone();
        let admission_started = std::time::Instant::now();
        let admission = tokio::spawn(async move {
            admit_persisted_chat_turn(&contender, &crate::ChatRunControl::pending(), "m144", Some("m144-root"), "继续 synthetic").await
        });
        // The old deferred transaction fails immediately while this lock is held;
        // the shared bounded retry survives until the lock is released. Release
        // with ROLLBACK rather than COMMIT: the retry budget is only
        // CONTENTION_ATTEMPTS (50ms + 100ms backoff), so a WAL fsync plus a late
        // holder could outlast it and surface code 5 through the retry.
        //
        // The release must not ride this test's runtime. `#[tokio::test]` is a
        // current-thread runtime, so a `tokio::time::sleep` here competes with the
        // admission task's own retry timers on one worker: in a saturated
        // `--lib` run the holder's timer can be serviced only after the 150ms
        // budget has already elapsed, which fails the test without any product
        // defect. A dedicated OS thread keeps the property that matters (the lock
        // is held across at least one admission attempt) and takes runtime
        // scheduling out of the outcome.
        let release = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("helper runtime for the lock holder");
            std::thread::sleep(std::time::Duration::from_millis(5));
            runtime.block_on(async move { held.rollback().await.unwrap() });
        });
        let receipt = admission.await.unwrap().expect("send must recover lock contention in place");
        // Guard against a vacuous pass: a run that never met the held lock would
        // finish before the retry's first 50ms backoff could elapse.
        assert!(
            admission_started.elapsed() >= std::time::Duration::from_millis(45),
            "admission must have met the held write lock and retried instead of sailing through"
        );
        release.join().expect("the lock holder must release cleanly");
        assert_eq!(receipt.root_turn_id, "m144-root");
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE id='m144-root' AND content='继续 synthetic'")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(rows, 1);
        pool.close().await;
    }

    /// β fixture 7 — the wording-constraint audit must survive the REAL
    /// admission path, not just a direct call on an already-committed
    /// Objective. Admission creates the Objective inside its own transaction,
    /// so the audit write has to go where that row is visible AND where it does
    /// not contend with the transaction still holding SQLite's single write
    /// lock. The previous code called `record_turn_wording_constraint` through
    /// the pool while that transaction was open: the row did not exist for the
    /// other connection, the writer waited out `busy_timeout`, the insert
    /// failed, and the failure was only logged — so the event was silently lost
    /// and admission paid a lock wait for nothing.
    #[tokio::test]
    async fn admission_records_a_wording_constraint_without_waiting_on_the_write_lock() {
        let dir = std::env::temp_dir().join(format!(
            "cf-chat-admission-wording-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("chat.sqlite");
        let initialized = crate::storage::db::connect(db_path.to_str().unwrap())
            .await
            .unwrap();
        initialized.close().await;
        // Use a file-backed, two-connection pool: an independent writer must
        // really contend, rather than accidentally sharing the admission connection.
        let pool = SqlitePoolOptions::new()
            .min_connections(2)
            .max_connections(2)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(&db_path)
                    .create_if_missing(true)
                    .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal),
            )
            .await
            .unwrap();
        // Complete both handshakes before disabling lock waits: applying
        // connection pragmas can itself briefly need a SQLite lock.
        let mut first = pool.acquire().await.unwrap();
        let mut second = pool.acquire().await.unwrap();
        for connection in [&mut first, &mut second] {
            sqlx::query("PRAGMA busy_timeout=0")
                .execute(&mut **connection)
                .await
                .unwrap();
            let timeout: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
                .fetch_one(&mut **connection)
                .await
                .unwrap();
            assert_eq!(timeout, 0);
        }
        drop((first, second));
        sqlx::query(
            "INSERT INTO sessions (id, title, cwd, model_id, created_at, updated_at)
             VALUES ('session-wording', 'title', '/tmp', 'model', 1, 1)",
        )
        .execute(&pool)
        .await
        .unwrap();

        // Establish the observable precondition: this transaction owns SQLite's
        // write lock, and a second connection cannot write. Zero busy_timeout
        // turns a cross-connection regression into SQLITE_BUSY, not a timing race.
        let mut lock_owner = pool.begin().await.unwrap();
        sqlx::query("UPDATE sessions SET updated_at=2 WHERE id='session-wording'")
            .execute(&mut *lock_owner)
            .await
            .unwrap();
        let blocked = sqlx::query("UPDATE sessions SET updated_at=3 WHERE id='session-wording'")
            .execute(&pool)
            .await
            .expect_err("an independent writer must encounter the held SQLite write lock");
        assert_eq!(
            blocked.as_database_error().and_then(|error| error.code()).as_deref(),
            Some("5"),
            "the precondition must be SQLITE_BUSY, not an unrelated database error"
        );
        lock_owner.rollback().await.unwrap();

        let control = crate::ChatRunControl::pending();
        let receipt = admit_persisted_chat_turn(
            &pool,
            &control,
            "session-wording",
            None,
            "先分析一下，不要改代码",
        )
        .await
        .unwrap();

        // 1) The audit event exists for the Objective admission itself created,
        //    and it says explicitly that the constraint had no capability effect.
        let (event_type, detail): (String, String) = sqlx::query_as(
            "SELECT event_type, detail_json FROM objective_events
             WHERE objective_id=? AND event_type='turn_wording_constraint'",
        )
        .bind(&receipt.objective.id)
        .fetch_one(&pool)
        .await
        .expect("admission must durably audit the wording constraint it saw");
        assert_eq!(event_type, "turn_wording_constraint");
        let detail: serde_json::Value = serde_json::from_str(&detail).unwrap();
        assert_eq!(detail["capability_effect"], "none");

        // With the verified zero-wait policy, an audit through another pool
        // connection would fail with SQLITE_BUSY while admission owns the lock.
        // Its best-effort error handling would then drop the event, so the durable
        // assertions above reject that regression without measuring wall time.
        pool.close().await;
        // M93: on Windows the closed pool's WAL/SHM handles can outlive close()
        // for a moment (os error 32). Cleanup of a temp dir is not what this test
        // asserts, so it must never be the thing that fails it.
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn m47_explicit_new_delivery_authorization_clears_the_stop() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::storage::db::connect(dir.path().join("synthetic.sqlite").to_str().unwrap()).await.unwrap();
        sqlx::query("INSERT INTO sessions (id, title, cwd, model_id, created_at, updated_at) VALUES ('m47-session', 'synthetic', '/tmp', 'model', 1, 1)")
            .execute(&pool).await.unwrap();
        crate::agent::stop_fence::record_stop(&pool, "m47-session", "user_stop", None).await.unwrap();
        let receipt = admit_persisted_chat_turn(&pool, &crate::ChatRunControl::pending(), "m47-session", None,
            "开始实施修复，授权交付（ceiling: merged）").await.unwrap();
        assert_eq!(receipt.contract.capability, crate::agent::TurnCapability::Implement);
        assert!(crate::agent::stop_fence::stop_fence(&pool, "m47-session").await.unwrap().is_some(),
            "R1: wording cannot clear a delivery stop or grant remote authority");
        pool.close().await;
    }

    async fn reprompt_test_pool() -> sqlx::SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE sessions (
               id TEXT PRIMARY KEY
             )",
        )
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "CREATE TABLE chat_task_segments (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                ordinal INTEGER NOT NULL,
                goal_root_turn_id TEXT NOT NULL,
                previous_segment_id TEXT
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE chat_turn_state (
                root_turn_id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                task_segment_id TEXT,
                user_reprompt_driver TEXT,
                objective_id TEXT,
                started_at INTEGER NOT NULL DEFAULT 0,
                updated_at INTEGER NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE objectives (
                id TEXT PRIMARY KEY,
                status TEXT NOT NULL,
                session_id TEXT
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE delivery_runs (
                id TEXT PRIMARY KEY,
                objective_id TEXT,
                status TEXT NOT NULL,
                wait_class TEXT,
                canonical_pr_number INTEGER,
                reached_ceiling TEXT,
                updated_at INTEGER NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    async fn insert_reprompt_segment(
        pool: &sqlx::SqlitePool,
        id: &str,
        session_id: &str,
        ordinal: i64,
        root_turn_id: &str,
        previous_segment_id: Option<&str>,
    ) {
        sqlx::query(
            "INSERT INTO chat_task_segments
             (id, session_id, ordinal, goal_root_turn_id, previous_segment_id)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(session_id)
        .bind(ordinal)
        .bind(root_turn_id)
        .bind(previous_segment_id)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn insert_reprompt_turn(
        pool: &sqlx::SqlitePool,
        session_id: &str,
        root_turn_id: &str,
        segment_id: &str,
        objective_id: Option<&str>,
    ) {
        sqlx::query(
            "INSERT INTO chat_turn_state
             (root_turn_id, session_id, task_segment_id, user_reprompt_driver, objective_id, updated_at)
             VALUES (?, ?, ?, NULL, ?, 1)",
        )
        .bind(root_turn_id)
        .bind(session_id)
        .bind(segment_id)
        .bind(objective_id)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn insert_open_objective(
        pool: &sqlx::SqlitePool,
        id: &str,
        objective_id: &str,
        status: &str,
        wait_class: Option<&str>,
        updated_at: i64,
    ) {
        sqlx::query("INSERT INTO objectives(id, status) VALUES (?, ?)")
            .bind(objective_id)
            .bind(
                if matches!(
                    status,
                    "waiting" | "platform_incident" | "agent_action_required" | "failed_internal"
                ) {
                    "waiting_system"
                } else {
                    "active"
                },
            )
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO delivery_runs
             (id, objective_id, status, wait_class, updated_at)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(objective_id)
        .bind(status)
        .bind(wait_class)
        .bind(updated_at)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn arbitrary_real_user_message_links_the_unique_open_objective() {
        let pool = reprompt_test_pool().await;
        insert_reprompt_segment(&pool, "objective-a", "session", 1, "turn-a", None).await;
        insert_reprompt_segment(
            &pool,
            "continuation-a",
            "session",
            2,
            "turn-a2",
            Some("objective-a"),
        )
        .await;
        insert_reprompt_segment(&pool, "current", "session", 3, "turn-current", None).await;
        let objective_id = "objective-opaque-a";
        insert_reprompt_turn(
            &pool,
            "session",
            "turn-a",
            "objective-a",
            Some(objective_id),
        )
        .await;
        insert_reprompt_turn(
            &pool,
            "session",
            "turn-a2",
            "continuation-a",
            Some(objective_id),
        )
        .await;
        insert_reprompt_turn(&pool, "session", "turn-current", "current", None).await;
        insert_open_objective(
            &pool,
            "run-a",
            objective_id,
            "waiting",
            Some("external_state_uncertain"),
            10,
        )
        .await;

        let resolution =
            resolve_open_chat_objective_continuation(&pool, "session", "turn-current", 3)
                .await
                .unwrap();
        assert_eq!(
            resolution,
            ChatContinuationResolution::Unique {
                objective_id: objective_id.into(),
                continuation_root_turn_id: "turn-a2".into(),
                previous_segment_id: "continuation-a".into(),
                driver: "recoverable_waiting_open".into(),
            }
        );
        assert!(!objective_id.starts_with("chat:"));
    }

    #[tokio::test]
    async fn user_message_without_an_open_objective_is_not_attributed() {
        let pool = reprompt_test_pool().await;
        insert_reprompt_segment(&pool, "current", "session", 1, "turn-current", None).await;
        insert_reprompt_turn(&pool, "session", "turn-current", "current", None).await;

        let resolution =
            resolve_open_chat_objective_continuation(&pool, "session", "turn-current", 1)
                .await
                .unwrap();
        assert_eq!(resolution, ChatContinuationResolution::None);
    }

    #[tokio::test]
    async fn multiple_open_objectives_fail_closed_as_a_system_owned_incident() {
        let pool = reprompt_test_pool().await;
        insert_reprompt_segment(&pool, "objective-a", "session", 1, "turn-a", None).await;
        insert_reprompt_segment(&pool, "objective-b", "session", 2, "turn-b", None).await;
        insert_reprompt_segment(&pool, "current", "session", 3, "turn-current", None).await;
        insert_reprompt_turn(
            &pool,
            "session",
            "turn-a",
            "objective-a",
            Some("objective-opaque-a"),
        )
        .await;
        insert_reprompt_turn(
            &pool,
            "session",
            "turn-b",
            "objective-b",
            Some("objective-opaque-b"),
        )
        .await;
        insert_reprompt_turn(&pool, "session", "turn-current", "current", None).await;
        insert_open_objective(
            &pool,
            "run-a",
            "objective-opaque-a",
            "waiting",
            Some("wait_retryable"),
            10,
        )
        .await;
        insert_open_objective(
            &pool,
            "run-b",
            "objective-opaque-b",
            "agent_action_required",
            Some("agent_action_required"),
            11,
        )
        .await;

        let resolution =
            resolve_open_chat_objective_continuation(&pool, "session", "turn-current", 3)
                .await
                .unwrap();
        assert_eq!(resolution, ChatContinuationResolution::Ambiguous);
    }

    #[tokio::test]
    async fn already_bound_current_root_is_idempotent_and_cannot_self_link() {
        let pool = reprompt_test_pool().await;
        insert_reprompt_segment(&pool, "prior", "session", 1, "turn-prior", None).await;
        insert_reprompt_segment(&pool, "current", "session", 2, "turn-current", None).await;
        sqlx::query("INSERT INTO objectives(id, status) VALUES ('objective-opaque', 'active')")
            .execute(&pool)
            .await
            .unwrap();
        insert_reprompt_turn(
            &pool,
            "session",
            "turn-prior",
            "prior",
            Some("objective-opaque"),
        )
        .await;
        insert_reprompt_turn(
            &pool,
            "session",
            "turn-current",
            "current",
            Some("objective-opaque"),
        )
        .await;

        let resolution =
            resolve_open_chat_objective_continuation(&pool, "session", "turn-current", 2)
                .await
                .unwrap();
        assert_eq!(
            resolution,
            ChatContinuationResolution::AlreadyBound {
                objective_id: "objective-opaque".into()
            }
        );
    }

    #[tokio::test]
    async fn completed_chat_only_clears_its_own_running_flag() {
        let flags: crate::ChatCancelMap =
            Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
        let completed = Arc::new(crate::ChatRunControl::pending());
        let replacement = Arc::new(crate::ChatRunControl::pending());
        flags
            .lock()
            .await
            .insert("session".into(), replacement.clone());

        clear_chat_running_if_current(&flags, "session", &completed).await;
        assert!(Arc::ptr_eq(
            flags.lock().await.get("session").unwrap(),
            &replacement,
        ));

        clear_chat_running_if_current(&flags, "session", &replacement).await;
        assert!(!flags.lock().await.contains_key("session"));
    }

    #[tokio::test]
    async fn failed_setup_guard_clears_only_the_flag_it_registered() {
        let flags: crate::ChatCancelMap =
            Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
        let failed_setup = Arc::new(crate::ChatRunControl::pending());
        flags
            .lock()
            .await
            .insert("failed".into(), failed_setup.clone());

        {
            let _guard = ChatRunningSetupGuard::new(flags.clone(), "failed".into(), failed_setup);
        }
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while flags.lock().await.contains_key("failed") {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("setup cleanup should remove the failed run");

        let stale_setup = Arc::new(crate::ChatRunControl::pending());
        let replacement = Arc::new(crate::ChatRunControl::pending());
        flags
            .lock()
            .await
            .insert("replaced".into(), stale_setup.clone());
        {
            let _guard = ChatRunningSetupGuard::new(flags.clone(), "replaced".into(), stale_setup);
            flags
                .lock()
                .await
                .insert("replaced".into(), replacement.clone());
        }
        tokio::task::yield_now().await;
        assert!(Arc::ptr_eq(
            flags.lock().await.get("replaced").unwrap(),
            &replacement,
        ));
    }

    /// A chat setup that aborts keeps only `sha256:<hash>` of the error. On
    /// 2026-09-20 a session whose setup failed could not be explained from the
    /// database at all: the reason lived in one tracing line, and the signature
    /// cannot be read back. The abort must carry its own failure text into the
    /// durable diagnosis, the way `settle_chat_objective_from_error` already
    /// does for a settled turn.
    #[tokio::test]
    async fn aborted_setup_records_the_underlying_failure_text() {
        use crate::agent::objective::{
            CreateObjective, ObjectiveKind, ObjectiveStatus, ObjectiveStore, RecoveryDomain,
        };

        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        crate::agent::delivery_run::ensure_schema(&pool)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE chat_turn_state (
               root_turn_id TEXT PRIMARY KEY,
               session_id TEXT NOT NULL,
               objective_id TEXT
             )",
        )
        .execute(&pool)
        .await
        .unwrap();
        crate::agent::objective::ensure_schema(&pool).await.unwrap();
        let store = ObjectiveStore::new(pool.clone());
        let objective = store
            .create(CreateObjective {
                id: "objective-setup-detail".into(),
                kind: ObjectiveKind::LocalMutation,
                session_id: Some("session-setup-detail".into()),
                root_turn_id: Some("turn-setup-detail".into()),
                domain: RecoveryDomain::Chat,
                requested_acceptance: "validated_change".into(),
                created_surface: "test".into(),
            })
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO chat_turn_state(root_turn_id, session_id, objective_id)
             VALUES ('turn-setup-detail', 'session-setup-detail', ?)",
        )
        .bind(&objective.id)
        .execute(&pool)
        .await
        .unwrap();

        let flags: crate::ChatCancelMap =
            Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
        let control = Arc::new(crate::ChatRunControl::pending());
        flags
            .lock()
            .await
            .insert("session-setup-detail".into(), control.clone());
        register_chat_run_control(&pool, &control, "session-setup-detail")
            .await
            .unwrap();
        bind_chat_run_root(
            &pool,
            &control.run_instance_id,
            "session-setup-detail",
            "turn-setup-detail",
        )
        .await
        .unwrap();
        bind_chat_run_objective(
            &pool,
            &control.run_instance_id,
            "session-setup-detail",
            "turn-setup-detail",
            &objective.id,
            objective.revision,
        )
        .await
        .unwrap();

        let mut guard = ChatRunningSetupGuard::new(
            flags.clone(),
            "session-setup-detail".into(),
            control.clone(),
        );
        guard.attach_durable_db(pool.clone());
        guard
            .settle_now(Some("deepseek: HTTP 503 Service is too busy"))
            .await
            .expect("the explicit early-return seam must persist recovery");

        let recovered = store.get(&objective.id).await.unwrap().unwrap();
        assert_eq!(recovered.status, ObjectiveStatus::WaitingSystem);
        let detail: Option<String> = sqlx::query_scalar(
            "SELECT detail_json FROM objective_events
             WHERE objective_id=? AND event_type='technical_failure_detail'
               AND failure_code='chat_setup_aborted'
             ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(&objective.id)
        .fetch_optional(&pool)
        .await
        .unwrap();
        let detail = detail.expect(
            "an aborted chat setup must keep the failure text, not only its signature",
        );
        let detail: serde_json::Value = serde_json::from_str(&detail).unwrap();
        assert_eq!(
            detail["error_text"].as_str(),
            Some("deepseek: HTTP 503 Service is too busy"),
            "the durable diagnosis must carry the reason the setup actually failed"
        );
    }

    #[tokio::test]
    async fn admitted_setup_failure_moves_the_exact_objective_to_system_recovery() {
        use crate::agent::objective::{
            CreateObjective, ObjectiveKind, ObjectiveStatus, ObjectiveStore, RecoveryDomain,
        };

        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        crate::agent::delivery_run::ensure_schema(&pool)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE chat_turn_state (
               root_turn_id TEXT PRIMARY KEY,
               session_id TEXT NOT NULL,
               objective_id TEXT
             )",
        )
        .execute(&pool)
        .await
        .unwrap();
        crate::agent::objective::ensure_schema(&pool).await.unwrap();
        let store = ObjectiveStore::new(pool.clone());
        let objective = store
            .create(CreateObjective {
                id: "objective-setup-failure".into(),
                kind: ObjectiveKind::LocalMutation,
                session_id: Some("session-setup-failure".into()),
                root_turn_id: Some("turn-setup-failure".into()),
                domain: RecoveryDomain::Chat,
                requested_acceptance: "validated_change".into(),
                created_surface: "test".into(),
            })
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO chat_turn_state(root_turn_id, session_id, objective_id)
             VALUES ('turn-setup-failure', 'session-setup-failure', ?)",
        )
        .bind(&objective.id)
        .execute(&pool)
        .await
        .unwrap();

        let flags: crate::ChatCancelMap =
            Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
        let control = Arc::new(crate::ChatRunControl::pending());
        flags
            .lock()
            .await
            .insert("session-setup-failure".into(), control.clone());
        register_chat_run_control(&pool, &control, "session-setup-failure")
            .await
            .unwrap();
        bind_chat_run_root(
            &pool,
            &control.run_instance_id,
            "session-setup-failure",
            "turn-setup-failure",
        )
        .await
        .unwrap();
        bind_chat_run_objective(
            &pool,
            &control.run_instance_id,
            "session-setup-failure",
            "turn-setup-failure",
            &objective.id,
            objective.revision,
        )
        .await
        .unwrap();

        let mut guard = ChatRunningSetupGuard::new(
            flags.clone(),
            "session-setup-failure".into(),
            control.clone(),
        );
        guard.attach_durable_db(pool.clone());
        guard
            .settle_now(None)
            .await
            .expect("the explicit early-return seam must persist recovery");
        assert!(!flags.lock().await.contains_key("session-setup-failure"));

        let recovered = store.get(&objective.id).await.unwrap().unwrap();
        assert_eq!(recovered.status, ObjectiveStatus::WaitingSystem);
        assert_eq!(
            recovered.failure_code.as_deref(),
            Some("chat_setup_aborted")
        );
        assert_eq!(
            recovered.resume_cursor.as_deref(),
            Some("turn-setup-failure")
        );
        let open_remediations: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM objective_remediations
             WHERE objective_id=?
               AND status NOT IN ('completed','cancelled','superseded')",
        )
        .bind(&objective.id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(open_remediations, 1);
        let control_status: String =
            sqlx::query_scalar("SELECT status FROM chat_run_controls WHERE run_instance_id=?")
                .bind(&control.run_instance_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(control_status, "completed");

        let repeated = converge_aborted_chat_setup(&pool, &control, "session-setup-failure", None)
            .await
            .unwrap()
            .expect("the terminal control keeps its exact durable identity");
        assert_eq!(repeated.objective.id, objective.id);
        assert_eq!(repeated.objective.revision, recovered.revision);
        let still_one_remediation: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM objective_remediations
             WHERE objective_id=?
               AND status NOT IN ('completed','cancelled','superseded')",
        )
        .bind(&objective.id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(still_one_remediation, 1);

        let newer = store
            .create(CreateObjective {
                id: "objective-newer-setup-owner".into(),
                kind: ObjectiveKind::LocalMutation,
                session_id: Some("session-newer-setup-owner".into()),
                root_turn_id: Some("turn-newer-setup-owner".into()),
                domain: RecoveryDomain::Chat,
                requested_acceptance: "validated_change".into(),
                created_surface: "test".into(),
            })
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO chat_turn_state(root_turn_id, session_id, objective_id)
             VALUES ('turn-newer-setup-owner', 'session-newer-setup-owner', ?)",
        )
        .bind(&newer.id)
        .execute(&pool)
        .await
        .unwrap();
        let stale_control = crate::ChatRunControl::pending();
        register_chat_run_control(&pool, &stale_control, "session-newer-setup-owner")
            .await
            .unwrap();
        bind_chat_run_root(
            &pool,
            &stale_control.run_instance_id,
            "session-newer-setup-owner",
            "turn-newer-setup-owner",
        )
        .await
        .unwrap();
        bind_chat_run_objective(
            &pool,
            &stale_control.run_instance_id,
            "session-newer-setup-owner",
            "turn-newer-setup-owner",
            &newer.id,
            newer.revision,
        )
        .await
        .unwrap();
        sqlx::query("UPDATE objectives SET revision=revision+1 WHERE id=?")
            .bind(&newer.id)
            .execute(&pool)
            .await
            .unwrap();
        let projected =
            converge_aborted_chat_setup(&pool, &stale_control, "session-newer-setup-owner", None)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(projected.objective.status, ObjectiveStatus::Active);
        assert_eq!(projected.objective.revision, newer.revision + 1);
        assert!(projected.objective.failure_code.is_none());
    }

    #[tokio::test]
    async fn aborted_continuation_setup_accepts_the_durable_resume_cursor() {
        use crate::agent::objective::{
            CreateObjective, ObjectiveKind, ObjectiveStatus, ObjectiveStore, RecoveryDomain,
        };

        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        crate::agent::delivery_run::ensure_schema(&pool)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE chat_turn_state (
               root_turn_id TEXT PRIMARY KEY,
               session_id TEXT NOT NULL,
               objective_id TEXT
             )",
        )
        .execute(&pool)
        .await
        .unwrap();
        crate::agent::objective::ensure_schema(&pool).await.unwrap();
        let store = ObjectiveStore::new(pool.clone());
        let objective = store
            .create(CreateObjective {
                id: "objective-continuation-setup".into(),
                kind: ObjectiveKind::LocalMutation,
                session_id: Some("session-continuation-setup".into()),
                root_turn_id: Some("turn-original-root".into()),
                domain: RecoveryDomain::Chat,
                requested_acceptance: "validated_change".into(),
                created_surface: "test".into(),
            })
            .await
            .unwrap();
        sqlx::query(
            "UPDATE objectives
             SET status='waiting_system', decision_type='waiting',
                 resume_cursor='turn-continuation-root', revision=revision+1
             WHERE id=?",
        )
        .bind(&objective.id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO chat_turn_state(root_turn_id, session_id, objective_id)
             VALUES ('turn-continuation-root', 'session-continuation-setup', ?)",
        )
        .bind(&objective.id)
        .execute(&pool)
        .await
        .unwrap();
        let continued = store.get(&objective.id).await.unwrap().unwrap();
        assert_eq!(continued.status, ObjectiveStatus::WaitingSystem);
        assert_eq!(
            continued.root_turn_id.as_deref(),
            Some("turn-original-root")
        );
        assert_eq!(
            continued.resume_cursor.as_deref(),
            Some("turn-continuation-root")
        );

        let control = crate::ChatRunControl::pending();
        register_chat_run_control(&pool, &control, "session-continuation-setup")
            .await
            .unwrap();
        bind_chat_run_root(
            &pool,
            &control.run_instance_id,
            "session-continuation-setup",
            "turn-continuation-root",
        )
        .await
        .unwrap();
        bind_chat_run_objective(
            &pool,
            &control.run_instance_id,
            "session-continuation-setup",
            "turn-continuation-root",
            &continued.id,
            continued.revision,
        )
        .await
        .unwrap();

        let settled = converge_aborted_chat_setup(&pool, &control, "session-continuation-setup", None)
            .await
            .expect("the durable continuation identity should converge")
            .expect("the continuation keeps its Objective receipt");
        assert_eq!(settled.root_turn_id, "turn-continuation-root");
        assert_eq!(settled.objective.id, objective.id);
        assert_eq!(settled.objective.status, ObjectiveStatus::WaitingSystem);
        let control_status: String =
            sqlx::query_scalar("SELECT status FROM chat_run_controls WHERE run_instance_id=?")
                .bind(&control.run_instance_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(control_status, "completed");
    }

    /// M99 / R2: an internal settlement (incident controller, convergence,
    /// delivery supervisor) stops a live run through the *internal* signal.
    /// That must never be recorded as a durable user stop: no
    /// `chat_session_cancel_intents` row, no `explicit_cancel` provenance, and
    /// the Objective keeps its system attribution.
    #[tokio::test]
    async fn internal_settlement_stop_does_not_become_a_user_cancel() {
        use crate::agent::objective::{
            CreateObjective, ObjectiveKind, ObjectiveStatus, ObjectiveStore, RecoveryDomain,
        };

        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE sessions (id TEXT PRIMARY KEY)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO sessions VALUES ('session-internal-stop')")
            .execute(&pool)
            .await
            .unwrap();
        crate::agent::delivery_run::ensure_schema(&pool)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE chat_turn_state (
               root_turn_id TEXT PRIMARY KEY,
               session_id TEXT NOT NULL,
               objective_id TEXT
             )",
        )
        .execute(&pool)
        .await
        .unwrap();
        crate::agent::objective::ensure_schema(&pool).await.unwrap();
        let store = ObjectiveStore::new(pool.clone());
        let objective = store
            .create(CreateObjective {
                id: "objective-internal-stop".into(),
                kind: ObjectiveKind::LocalMutation,
                session_id: Some("session-internal-stop".into()),
                root_turn_id: Some("turn-internal-stop".into()),
                domain: RecoveryDomain::Chat,
                requested_acceptance: "validated_change".into(),
                created_surface: "test".into(),
            })
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO chat_turn_state(root_turn_id, session_id, objective_id)
             VALUES ('turn-internal-stop', 'session-internal-stop', ?)",
        )
        .bind(&objective.id)
        .execute(&pool)
        .await
        .unwrap();
        let control = crate::ChatRunControl::pending();
        register_chat_run_control(&pool, &control, "session-internal-stop")
            .await
            .unwrap();
        bind_chat_run_root(
            &pool,
            &control.run_instance_id,
            "session-internal-stop",
            "turn-internal-stop",
        )
        .await
        .unwrap();
        bind_chat_run_objective(
            &pool,
            &control.run_instance_id,
            "session-internal-stop",
            "turn-internal-stop",
            &objective.id,
            objective.revision,
        )
        .await
        .unwrap();

        // Exactly what a background settlement does: raise the run's stop flag
        // from an actor that is not the user.
        assert!(crate::request_chat_run_stop_internal(&control.run_instance_id));

        let _ = converge_aborted_chat_setup(&pool, &control, "session-internal-stop", None)
            .await
            .unwrap();

        let intents: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM chat_session_cancel_intents WHERE session_id=?",
        )
        .bind("session-internal-stop")
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            intents, 0,
            "internal settlement must not persist a user stop intent"
        );
        assert!(
            !store.has_durable_stop_request("session-internal-stop", 0).await,
            "internal settlement must not be observable as a durable user stop"
        );
        let settled = store.get(&objective.id).await.unwrap().unwrap();
        assert_ne!(
            settled.status,
            ObjectiveStatus::Cancelled,
            "internal settlement must not cancel the Objective under user attribution"
        );
        assert_ne!(
            settled.cancellation_provenance.as_deref(),
            Some("explicit_cancel")
        );
    }

    #[tokio::test]
    async fn admitted_setup_cancel_wins_over_technical_recovery() {
        use crate::agent::objective::{
            CreateObjective, ObjectiveKind, ObjectiveStatus, ObjectiveStore, RecoveryDomain,
        };

        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE sessions (id TEXT PRIMARY KEY)").execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO sessions VALUES ('session-setup-cancel')").execute(&pool).await.unwrap();
        crate::agent::delivery_run::ensure_schema(&pool)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE chat_turn_state (
               root_turn_id TEXT PRIMARY KEY,
               session_id TEXT NOT NULL,
               objective_id TEXT
             )",
        )
        .execute(&pool)
        .await
        .unwrap();
        crate::agent::objective::ensure_schema(&pool).await.unwrap();
        let store = ObjectiveStore::new(pool.clone());
        let objective = store
            .create(CreateObjective {
                id: "objective-setup-cancel".into(),
                kind: ObjectiveKind::LocalMutation,
                session_id: Some("session-setup-cancel".into()),
                root_turn_id: Some("turn-setup-cancel".into()),
                domain: RecoveryDomain::Chat,
                requested_acceptance: "validated_change".into(),
                created_surface: "test".into(),
            })
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO chat_turn_state(root_turn_id, session_id, objective_id)
             VALUES ('turn-setup-cancel', 'session-setup-cancel', ?)",
        )
        .bind(&objective.id)
        .execute(&pool)
        .await
        .unwrap();
        let control = crate::ChatRunControl::pending();
        register_chat_run_control(&pool, &control, "session-setup-cancel")
            .await
            .unwrap();
        bind_chat_run_root(
            &pool,
            &control.run_instance_id,
            "session-setup-cancel",
            "turn-setup-cancel",
        )
        .await
        .unwrap();
        bind_chat_run_objective(
            &pool,
            &control.run_instance_id,
            "session-setup-cancel",
            "turn-setup-cancel",
            &objective.id,
            objective.revision,
        )
        .await
        .unwrap();

        request_chat_run_cancel(&pool, &control.run_instance_id, "session-setup-cancel")
            .await
            .unwrap();
        let settled = converge_aborted_chat_setup(&pool, &control, "session-setup-cancel", None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(settled.root_turn_id, "turn-setup-cancel");
        assert_eq!(settled.objective.status, ObjectiveStatus::Cancelled);
        assert_eq!(
            settled.objective.cancellation_provenance.as_deref(),
            Some("explicit_cancel")
        );
        let control_status: String =
            sqlx::query_scalar("SELECT status FROM chat_run_controls WHERE run_instance_id=?")
                .bind(&control.run_instance_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(control_status, "cancelled");
        let active_remediations: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM objective_remediations
             WHERE objective_id=? AND status NOT IN ('completed','cancelled','superseded')",
        )
        .bind(&objective.id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(active_remediations, 0);
    }

    async fn durable_cancel_test_objective(
        test_id: &str,
    ) -> (sqlx::SqlitePool, crate::agent::objective::ObjectiveSnapshot) {
        use crate::agent::objective::{
            CreateObjective, DecisionRouter, ObjectiveKind, ObjectiveStore, RecoveryDomain,
            RouteSignal,
        };

        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE sessions (id TEXT PRIMARY KEY)")
            .execute(&pool)
            .await
            .unwrap();
        crate::agent::delivery_run::ensure_schema(&pool)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE chat_turn_state (
               root_turn_id TEXT PRIMARY KEY,
               session_id TEXT NOT NULL,
               objective_id TEXT
             )",
        )
        .execute(&pool)
        .await
        .unwrap();
        crate::agent::objective::ensure_schema(&pool).await.unwrap();
        sqlx::query("INSERT INTO sessions(id) VALUES (?)")
            .bind(format!("session-{test_id}"))
            .execute(&pool)
            .await
            .unwrap();
        let store = ObjectiveStore::new(pool.clone());
        let objective = store
            .create(CreateObjective {
                id: format!("objective-{test_id}"),
                kind: ObjectiveKind::LocalMutation,
                session_id: Some(format!("session-{test_id}")),
                root_turn_id: Some(format!("turn-{test_id}")),
                domain: RecoveryDomain::Chat,
                requested_acceptance: "validated_change".into(),
                created_surface: "test".into(),
            })
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO chat_turn_state(root_turn_id, session_id, objective_id)
             VALUES (?, ?, ?)",
        )
        .bind(objective.root_turn_id.as_deref().unwrap())
        .bind(objective.session_id.as_deref().unwrap())
        .bind(&objective.id)
        .execute(&pool)
        .await
        .unwrap();
        let waiting = DecisionRouter::route(
            &objective,
            RouteSignal::TechnicalFailure {
                domain: RecoveryDomain::Chat,
                failure_code: "panic".into(),
                failure_signature: format!("panic:{test_id}"),
                next_observation_at: chrono::Utc::now().timestamp_millis() - 1,
                resume_cursor: objective.root_turn_id.clone(),
            },
        )
        .unwrap();
        let waiting = store
            .apply_decision(objective.revision, waiting)
            .await
            .unwrap();
        (pool, waiting)
    }

    #[tokio::test]
    async fn m80_expired_wait_does_not_block_but_future_retry_and_claim_do() {
        let (pool, objective) = durable_cancel_test_objective("m80-stalled").await;
        let session_id = objective.session_id.as_deref().unwrap();
        assert!(!has_progressing_system_chat_run(&pool, session_id).await.unwrap());
        sqlx::query("UPDATE objectives SET next_observation_at=? WHERE id=?")
            .bind(Utc::now().timestamp_millis() + 60_000).bind(&objective.id)
            .execute(&pool).await.unwrap();
        assert!(has_progressing_system_chat_run(&pool, session_id).await.unwrap());
        sqlx::query("UPDATE objectives SET next_observation_at=0 WHERE id=?")
            .bind(&objective.id).execute(&pool).await.unwrap();
        sqlx::query("UPDATE objective_remediations SET status='claimed', lease_expires_at=? WHERE objective_id=?")
            .bind(Utc::now().timestamp_millis() + 60_000).bind(&objective.id)
            .execute(&pool).await.unwrap();
        assert!(has_progressing_system_chat_run(&pool, session_id).await.unwrap());
    }

    /// S2: a failed Objective is terminal, so it is not live work the composer
    /// has to queue behind. While it still counted as live, the user's next
    /// sentence waited for a turn that had already finished.
    #[tokio::test]
    async fn a_failed_objective_is_not_live_work_the_next_message_must_queue_behind() {
        let (pool, objective) = durable_cancel_test_objective("failed-not-live").await;
        let session_id = objective.session_id.clone().unwrap();
        assert_eq!(
            live_chat_objectives(&pool, &session_id).await.unwrap().len(),
            1,
            "the fixture starts with exactly one live objective"
        );
        sqlx::query(
            "UPDATE objectives SET status='failed', decision_type='failed_internal',
               requires_user_action=0, request_key=NULL, decision_key=NULL,
               attention_request_json=NULL, failure_code='technical_recovery_exhausted',
               recovery_owner='objective-incident-controller', remediation_id=NULL,
               next_observation_at=NULL, lease_owner=NULL, lease_expires_at=NULL,
               completed_at=?, updated_at=?
             WHERE id=?",
        )
        .bind(Utc::now().timestamp_millis())
        .bind(Utc::now().timestamp_millis())
        .bind(&objective.id)
        .execute(&pool)
        .await
        .unwrap();

        assert!(
            live_chat_objectives(&pool, &session_id)
                .await
                .unwrap()
                .is_empty(),
            "a failed Objective must not be work the next message queues behind"
        );
    }

    /// A user pressing stop must reach a turn that no run in this process owns.
    /// The in-memory cancel map is empty after a restart and never holds
    /// system-owned recovery, so `cancel_chat` returned `Ok` without doing
    /// anything and the turn resumed on every launch. Selection therefore needs
    /// to come from durable state, and it has to find *every* live Objective:
    /// the 2026-08-13 session grew a second Objective behind the one that had
    /// already been cancelled, which kept the turn unfinished and the user's
    /// queued message stuck behind it.
    #[tokio::test]
    async fn a_user_stop_reaches_every_live_objective_the_session_still_owns() {
        use crate::agent::objective::{
            CreateObjective, ObjectiveKind, ObjectiveStatus, ObjectiveStore, RecoveryDomain,
        };

        let (pool, waiting) = durable_cancel_test_objective("user-stop").await;
        let session_id = waiting.session_id.clone().unwrap();

        // A second Objective appears while the first is still being recovered.
        let second = ObjectiveStore::new(pool.clone())
            .create(CreateObjective {
                id: "objective-user-stop-2".into(),
                kind: ObjectiveKind::LocalMutation,
                session_id: Some(session_id.clone()),
                root_turn_id: Some("turn-user-stop-2".into()),
                domain: RecoveryDomain::Chat,
                requested_acceptance: "validated_change".into(),
                created_surface: "test".into(),
            })
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO chat_turn_state(root_turn_id, session_id, objective_id)
             VALUES (?, ?, ?)",
        )
        .bind("turn-user-stop-2")
        .bind(&session_id)
        .bind(&second.id)
        .execute(&pool)
        .await
        .unwrap();

        // A crash may persist the Objective before its chat_turn_state
        // projection. The session fence must still find this row by durable
        // ownership instead of relying on the presentation table.
        let unprojected = ObjectiveStore::new(pool.clone())
            .create(CreateObjective {
                id: "objective-user-stop-unprojected".into(),
                kind: ObjectiveKind::LocalMutation,
                session_id: Some(session_id.clone()),
                root_turn_id: Some("turn-user-stop-unprojected".into()),
                domain: RecoveryDomain::Chat,
                requested_acceptance: "validated_change".into(),
                created_surface: "test".into(),
            })
            .await
            .unwrap();

        let live = live_chat_objectives(&pool, &session_id).await.unwrap();
        assert_eq!(
            live.len(),
            2,
            "a stop must reach every live objective, not only the newest: {live:?}"
        );

        let store = ObjectiveStore::new(pool.clone());
        store
            .request_chat_session_cancel(&session_id)
            .await
            .unwrap();
        let cancelled = store
            .consume_chat_session_cancel(&session_id)
            .await
            .unwrap();
        assert_eq!(cancelled.len(), 3);
        for (_, _, cancelled) in cancelled {
            assert_eq!(cancelled.status, ObjectiveStatus::Cancelled);
            assert_eq!(
                cancelled.cancellation_provenance.as_deref(),
                Some("explicit_cancel"),
                "only an explicit user stop may abandon system-owned work"
            );
        }

        assert!(
            live_chat_objectives(&pool, &session_id)
                .await
                .unwrap()
                .is_empty(),
            "a stopped session must leave the supervisor nothing to resume"
        );
        let intent_status: String =
            sqlx::query_scalar("SELECT status FROM chat_session_cancel_intents WHERE session_id=?")
                .bind(&session_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(intent_status, "settled");
        assert_eq!(
            store.get(&unprojected.id).await.unwrap().unwrap().status,
            ObjectiveStatus::Cancelled,
            "an Objective must remain stoppable before turn projection exists"
        );
    }

    #[tokio::test]
    async fn observation_restart_binds_the_original_objective() {
        let (db, waiting) = durable_cancel_test_objective("resume-observation").await;
        let control = crate::ChatRunControl::pending();
        let session = waiting.session_id.as_deref().unwrap();
        let root = waiting.root_turn_id.as_deref().unwrap();
        assert!(bind_thin_restart(&db, &control, session, root, &waiting.id, waiting.revision).await.unwrap().is_none());
        let bound: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM chat_run_controls WHERE run_instance_id=?
             AND root_turn_id=? AND session_id=? AND objective_id=? AND objective_revision=? AND status='active')"
        ).bind(&control.run_instance_id).bind(root).bind(session).bind(&waiting.id)
            .bind(waiting.revision).fetch_one(&db).await.unwrap();
        assert!(bound, "restarted tool must have the same objective as the chat turn");
    }

    #[tokio::test]
    async fn m72_fenced_run_control_without_stop_intent_is_not_cancelled() {
        let (pool, waiting) = durable_cancel_test_objective("m72-fenced").await;
        let control = crate::ChatRunControl::pending();
        let session = waiting.session_id.as_deref().unwrap();
        let root = waiting.root_turn_id.as_deref().unwrap();
        register_chat_run_control(&pool, &control, session).await.unwrap();
        bind_chat_run_root(&pool, &control.run_instance_id, session, root).await.unwrap();
        bind_chat_run_objective(&pool, &control.run_instance_id, session, root, &waiting.id, waiting.revision).await.unwrap();
        sqlx::query("UPDATE chat_run_controls SET status='cancel_requested', cancel_requested_at=1 WHERE run_instance_id=?")
            .bind(&control.run_instance_id).execute(&pool).await.unwrap();
        assert!(consume_requested_chat_cancel(&pool, &control.run_instance_id).await.unwrap().is_none());
        let after = crate::agent::objective::ObjectiveStore::new(pool).get(&waiting.id).await.unwrap().unwrap();
        assert_eq!(after.status, crate::agent::objective::ObjectiveStatus::WaitingSystem);
        assert!(after.cancellation_provenance.is_none());
    }

    #[tokio::test]
    async fn crash_left_session_stop_fences_claim_and_is_consumed_on_restart() {
        use crate::agent::objective::{ObjectiveStatus, ObjectiveStore};

        let (pool, waiting) = durable_cancel_test_objective("session-fence-restart").await;
        let store = ObjectiveStore::new(pool.clone());
        let session_id = waiting.session_id.as_deref().unwrap();
        store.request_chat_session_cancel(session_id).await.unwrap();

        assert!(store
            .claim_due_remediations("stale-supervisor", 8, 60_000)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            store
                .consume_pending_chat_session_cancellations()
                .await
                .unwrap(),
            1
        );
        let stopped = store.get(&waiting.id).await.unwrap().unwrap();
        assert_eq!(stopped.status, ObjectiveStatus::Cancelled);
        assert_eq!(
            stopped.cancellation_provenance.as_deref(),
            Some("explicit_cancel")
        );
        assert!(store
            .claim_due_remediations("replacement-supervisor", 8, 60_000)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn durable_cancel_prevents_restart_claim_before_runtime_flag_is_polled() {
        use crate::agent::objective::{ObjectiveStatus, ObjectiveStore};

        let (pool, waiting) = durable_cancel_test_objective("durable-cancel").await;
        let cancelled = cancel_chat_objective_exact(
            &pool,
            waiting.session_id.as_deref().unwrap(),
            waiting.root_turn_id.as_deref().unwrap(),
            &waiting.id,
        )
        .await
        .unwrap();
        assert_eq!(cancelled.status, ObjectiveStatus::Cancelled);
        assert_eq!(
            cancelled.cancellation_provenance.as_deref(),
            Some("explicit_cancel")
        );

        let restart_claims = ObjectiveStore::new(pool.clone())
            .claim_due_remediations("replacement-process", 8, 60_000)
            .await
            .unwrap();
        assert!(restart_claims.is_empty());
        let active_remediations: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM objective_remediations
             WHERE objective_id=? AND status NOT IN ('completed','cancelled','superseded')",
        )
        .bind(&waiting.id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(active_remediations, 0);
    }

    #[tokio::test]
    async fn durable_cancel_refuses_session_root_objective_identity_mismatch() {
        use crate::agent::objective::{ObjectiveStatus, ObjectiveStore};

        let (pool, waiting) = durable_cancel_test_objective("cancel-identity").await;
        let error = cancel_chat_objective_exact(
            &pool,
            waiting.session_id.as_deref().unwrap(),
            "turn-from-another-run",
            &waiting.id,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("identity mismatch"), "{error}");
        let unchanged = ObjectiveStore::new(pool)
            .get(&waiting.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(unchanged.status, ObjectiveStatus::WaitingSystem);
        assert_eq!(unchanged.revision, waiting.revision);
    }

    #[tokio::test]
    async fn startup_consumes_crash_left_chat_cancel_before_recovery_claim() {
        use crate::agent::objective::{ObjectiveStatus, ObjectiveStore};

        let (pool, waiting) = durable_cancel_test_objective("startup-cancel").await;
        let now = chrono::Utc::now().timestamp_millis();
        sqlx::query(
            "INSERT INTO chat_run_controls
             (run_instance_id, session_id, root_turn_id, status,
              created_process_instance, cancel_requested_at, created_at, updated_at)
             VALUES ('run-startup-cancel', ?, ?, 'cancel_requested',
                     'dead-process', ?, ?, ?)",
        )
        .bind(waiting.session_id.as_deref().unwrap())
        .bind(waiting.root_turn_id.as_deref().unwrap())
        .bind(now)
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        // The durable intent the stop click writes before the crash; CF-TRUTH-R3
        // requires it before a crash-left control row counts as a user stop.
        sqlx::query(
            "INSERT INTO chat_session_cancel_intents
             (session_id, status, requested_at, settled_at, updated_at)
             VALUES (?, 'requested', ?, NULL, ?)",
        )
        .bind(waiting.session_id.as_deref().unwrap())
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();

        let store = ObjectiveStore::new(pool.clone());
        assert_eq!(store.consume_pending_chat_cancellations().await.unwrap(), 1);
        assert_eq!(store.consume_pending_chat_cancellations().await.unwrap(), 0);
        let cancelled = store.get(&waiting.id).await.unwrap().unwrap();
        assert_eq!(cancelled.status, ObjectiveStatus::Cancelled);
        assert_eq!(
            cancelled.cancellation_provenance.as_deref(),
            Some("explicit_cancel")
        );
        assert!(store
            .claim_due_remediations("replacement-process", 8, 60_000)
            .await
            .unwrap()
            .is_empty());
        let control_status: String = sqlx::query_scalar(
            "SELECT status FROM chat_run_controls WHERE run_instance_id='run-startup-cancel'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(control_status, "cancelled");
    }

    #[tokio::test]
    async fn cancel_before_setup_registration_is_not_lost_or_reassigned() {
        use crate::agent::objective::{ObjectiveStatus, ObjectiveStore};

        let (pool, waiting) = durable_cancel_test_objective("early-cancel").await;
        let control = crate::ChatRunControl::pending();
        let session_id = waiting.session_id.as_deref().unwrap();
        let root_turn_id = waiting.root_turn_id.as_deref().unwrap();

        assert!(
            request_chat_run_cancel(&pool, &control.run_instance_id, session_id)
                .await
                .unwrap()
                .is_none()
        );
        register_chat_run_control(&pool, &control, session_id)
            .await
            .unwrap();
        bind_chat_run_root(&pool, &control.run_instance_id, session_id, root_turn_id)
            .await
            .unwrap();
        let cancelled = bind_chat_run_objective(
            &pool,
            &control.run_instance_id,
            session_id,
            root_turn_id,
            &waiting.id,
            waiting.revision,
        )
        .await
        .unwrap()
        .expect("the pre-registration cancel must settle before model dispatch");
        assert_eq!(cancelled.status, ObjectiveStatus::Cancelled);
        let control_status: String =
            sqlx::query_scalar("SELECT status FROM chat_run_controls WHERE run_instance_id=?")
                .bind(&control.run_instance_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(control_status, "cancelled");
        assert!(ObjectiveStore::new(pool)
            .claim_due_remediations("replacement-process", 8, 60_000)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn setup_guard_consumes_cancel_after_objective_creation_before_control_binding() {
        use crate::agent::objective::{ObjectiveStatus, ObjectiveStore};

        let (pool, waiting) = durable_cancel_test_objective("guard-cancel-window").await;
        let flags: crate::ChatCancelMap =
            Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
        let control = Arc::new(crate::ChatRunControl::pending());
        let session_id = waiting.session_id.as_deref().unwrap();
        let root_turn_id = waiting.root_turn_id.as_deref().unwrap();
        flags
            .lock()
            .await
            .insert(session_id.to_string(), control.clone());
        register_chat_run_control(&pool, &control, session_id)
            .await
            .unwrap();
        bind_chat_run_root(&pool, &control.run_instance_id, session_id, root_turn_id)
            .await
            .unwrap();

        let identity = request_chat_run_cancel(&pool, &control.run_instance_id, session_id)
            .await
            .unwrap()
            .expect("chat_turn_state should recover the opaque Objective identity");
        assert_eq!(identity.objective_id, waiting.id);
        let persisted_objective_id: Option<String> = sqlx::query_scalar(
            "SELECT objective_id FROM chat_run_controls WHERE run_instance_id=?",
        )
        .bind(&control.run_instance_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(persisted_objective_id.is_none());

        {
            let mut guard =
                ChatRunningSetupGuard::new(flags.clone(), session_id.to_string(), control.clone());
            guard.attach_durable_db(pool.clone());
        }
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                let status: String = sqlx::query_scalar(
                    "SELECT status FROM chat_run_controls WHERE run_instance_id=?",
                )
                .bind(&control.run_instance_id)
                .fetch_one(&pool)
                .await
                .unwrap();
                if status == "cancelled" && !flags.lock().await.contains_key(session_id) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("setup guard must durably settle the crash-left cancel");

        let cancelled = ObjectiveStore::new(pool.clone())
            .get(&waiting.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cancelled.status, ObjectiveStatus::Cancelled);
        let bound_objective_id: String = sqlx::query_scalar(
            "SELECT objective_id FROM chat_run_controls WHERE run_instance_id=?",
        )
        .bind(&control.run_instance_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(bound_objective_id, waiting.id);
    }

    #[tokio::test]
    async fn m328_sticky_api_switches_only_when_monthly_cap_blocks() {
        let mut settings = Settings::default();
        let plan = resolve_route_plan_with_sticky(
            &settings, &settings.default_model, "prefer", false, Some(("openai", "gpt-5-mini")),
        ).await.unwrap().0;
        let state = ActiveRouteState::from_plan_with_health(plan, EndpointHealthRegistry::new(Duration::from_secs(1)));
        let live = Arc::new(tokio::sync::RwLock::new(settings.clone()));
        state.attach_usage_settings(live.clone());
        assert!(state.admit_model_availability(None, false, None).await.unwrap().is_none());
        assert_eq!(state.current().model_id, "gpt-5-mini");
        live.write().await.openai_api_monthly_cap_usd = 0.0;
        let change = state.admit_model_availability(None, false, None).await.unwrap().unwrap();
        assert_eq!(change.to_endpoint, "openrouter");
        assert!(change.reason.contains("本月预算"));
        live.write().await.openai_api_monthly_cap_usd = 100.0;
        assert!(state.admit_model_availability(None, false, None).await.unwrap().is_none());
        assert_eq!(state.current().endpoint_name, "openrouter");
        settings.endpoints.remove("openrouter");
    }

    #[test]
    fn chatgpt_endpoint_never_looks_up_an_endpoint_api_key() {
        assert!(!endpoint_requires_api_key(&ApiStyle::Chatgpt));
        assert!(endpoint_requires_api_key(&ApiStyle::Openai));
        assert!(endpoint_requires_api_key(&ApiStyle::Anthropic));
    }

    #[test]
    fn route_candidates_keep_primary_and_defer_credentials_to_transport() {
        let mut settings = crate::config::settings::Settings::default();
        settings.default_endpoint = "chatgpt".into();
        settings.default_model = "gpt-5.5".into();
        settings.endpoints.clear();
        settings.endpoints.insert(
            "chatgpt".into(),
            Endpoint {
                base_url: crate::codex_auth::CHATGPT_BASE_URL.into(),
                key_ref: None,
                api_style: ApiStyle::Chatgpt,
                custom_models: vec![],
                active_model: Some("gpt-5.5".into()),
            },
        );
        settings.endpoints.insert(
            "deepseek".into(),
            Endpoint {
                base_url: "https://api.deepseek.example/v1".into(),
                key_ref: Some("deepseek-secret".into()),
                api_style: ApiStyle::Openai,
                custom_models: vec![],
                active_model: Some("deepseek-v4-pro".into()),
            },
        );
        settings.endpoints.insert(
            "openrouter".into(),
            Endpoint {
                base_url: "https://openrouter.example/v1".into(),
                key_ref: Some("openrouter-secret".into()),
                api_style: ApiStyle::Openai,
                custom_models: vec![],
                active_model: Some("anthropic/claude-opus-4-7".into()),
            },
        );

        let resolution = resolve_route_candidates(&settings, "gpt-5.5");

        assert_eq!(
            resolution
                .candidates
                .iter()
                .map(|route| (route.endpoint_name.as_str(), route.model_id.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("chatgpt", "gpt-5.5"),
                ("deepseek", "deepseek-v4-pro"),
                ("openrouter", "anthropic/claude-opus-4-7")
            ]
        );
        assert_eq!(
            resolution.candidates[1].credential_ref.as_deref(),
            Some("deepseek-secret")
        );
        assert_eq!(
            resolution.candidates[2].credential_ref.as_deref(),
            Some("openrouter-secret")
        );
        assert!(resolution.excluded.is_empty());
    }

    #[test]
    fn endpoint_model_hint_errors_when_endpoint_lacks_the_model() {
        let mut settings = crate::config::settings::Settings::default();
        settings.default_endpoint = "chatgpt".into();
        settings.default_model = "chatgpt/gpt-6.1-sol".into();
        settings.endpoints.insert(
            "chatgpt".into(),
            Endpoint {
                base_url: crate::codex_auth::CHATGPT_BASE_URL.into(),
                key_ref: None,
                api_style: ApiStyle::Chatgpt,
                custom_models: vec![],
                active_model: Some("gpt-6.1-sol".into()),
            },
        );
        // DeepSeek endpoint exists but does NOT offer the hinted model id below.
        settings.endpoints.insert(
            "deepseek".into(),
            Endpoint {
                base_url: "https://api.deepseek.example/v1".into(),
                key_ref: Some("secret".into()),
                api_style: ApiStyle::Openai,
                custom_models: vec![],
                active_model: Some("deepseek-v4-pro".into()),
            },
        );
        let err = settings_for_session_route(&settings, None, "deepseek/gpt-6.1-sol", "prefer")
            .unwrap_err()
            .to_string();
        assert!(err.contains("ENDPOINT_MODEL_UNAVAILABLE"), "{err}");
    }

    #[test]
    fn owner_model_remains_for_openrouter_and_is_not_treated_as_endpoint_hint() {
        let mut settings = crate::config::settings::Settings::default();
        settings.default_endpoint = "openrouter".into();
        settings.default_model = "deepseek/deepseek-v4-pro".into();
        settings.endpoints.insert(
            "openrouter".into(),
            Endpoint {
                base_url: "https://openrouter.example/v1".into(),
                key_ref: Some("openrouter-secret".into()),
                api_style: ApiStyle::Openai,
                custom_models: vec![],
                active_model: Some("deepseek/deepseek-v4-pro".into()),
            },
        );
        let turn = settings_for_session_route(
            &settings,
            None,
            "deepseek/deepseek-v4-pro",
            "prefer",
        )
        .expect("owner/model must not be treated as endpoint hint");
        assert_eq!(turn.default_endpoint, "openrouter");
    }

    #[test]
    fn route_planning_does_not_read_any_endpoint_credential() {
        let mut settings = crate::config::settings::Settings::default();
        settings.default_endpoint = "chatgpt".into();
        settings.default_model = "gpt-5.5".into();
        settings.endpoints.insert(
            "deepseek".into(),
            Endpoint {
                base_url: "https://api.deepseek.example/v1".into(),
                key_ref: Some("must-not-read".into()),
                api_style: ApiStyle::Openai,
                custom_models: vec![],
                active_model: Some("deepseek-v4-pro".into()),
            },
        );

        let resolution = resolve_route_candidates(&settings, "gpt-5.5");

        assert!(!resolution.candidates.is_empty());
    }

    fn route_shape(plan: &RouteCandidatePlan) -> Vec<(String, String, Option<String>)> {
        plan.candidates()
            .iter()
            .map(|candidate| {
                (
                    candidate.endpoint_name.clone(),
                    candidate.model_id.clone(),
                    candidate.credential_ref.clone(),
                )
            })
            .collect()
    }

    fn source_body<'a>(source: &'a str, signature: &str) -> &'a str {
        let start = source
            .find(signature)
            .unwrap_or_else(|| panic!("{signature} is present"));
        let rest = &source[start..];
        let end = rest
            .find("\n}\n")
            .unwrap_or_else(|| panic!("{signature} has a body"));
        &rest[..end + 2]
    }

    /// M155 R1/R4：现场 fixture 的重启路由回归。
    ///
    /// 现场（v1.91.24，会话 db4a6…）：ChatGPT 已过留余量阈值，DeepSeek 在窗口外，
    /// OpenRouter 从来没有保存过凭据。续跑走了另一套选路切到 OpenRouter，传输层
    /// 立刻 AUTH_MISSING，而回合已经被准入，于是永远停在运行中。
    #[tokio::test]
    async fn restart_route_keeps_the_usable_endpoint_and_never_targets_a_credential_less_fallback() {
        let mut settings = Settings::default();
        settings.default_endpoint = "chatgpt".into();
        settings.default_model = "gpt-6.1-sol".into();
        settings.endpoints.clear();
        settings.endpoints.insert(
            "chatgpt".into(),
            Endpoint {
                base_url: crate::codex_auth::CHATGPT_BASE_URL.into(),
                key_ref: None,
                api_style: ApiStyle::Chatgpt,
                custom_models: vec![],
                active_model: Some("gpt-6.1-sol".into()),
            },
        );
        settings.endpoints.insert(
            "deepseek".into(),
            Endpoint {
                base_url: "https://api.deepseek.example/v1".into(),
                key_ref: Some("deepseek-secret".into()),
                api_style: ApiStyle::Openai,
                custom_models: vec![],
                active_model: Some("deepseek-v4-pro".into()),
            },
        );
        settings.endpoints.insert(
            "openrouter".into(),
            Endpoint {
                base_url: "https://openrouter.example/v1".into(),
                key_ref: None,
                api_style: ApiStyle::Openai,
                custom_models: vec![],
                active_model: Some("anthropic/claude-opus-4-7".into()),
            },
        );

        // 续跑与正常回合共用同一条入口：同一个会话必然得到同一份计划。
        let resumed = resolve_turn_route(&settings, Some("chatgpt"), "gpt-6.1-sol", "prefer", false)
            .await
            .expect("restart route resolves");
        let normal = resolve_turn_route(&settings, Some("chatgpt"), "gpt-6.1-sol", "prefer", false)
            .await
            .expect("normal route resolves");
        assert_eq!(route_shape(&resumed.plan), route_shape(&normal.plan));

        // 首选必须是会话正在用的订阅端点，不是没有凭据的 OpenRouter。
        assert_eq!(resumed.plan.candidates()[0].endpoint_name, "chatgpt");

        // 没有凭据的端点根本不进计划：既做不了首选，也做不了切换目标。
        assert!(
            resumed
                .plan
                .candidates()
                .iter()
                .all(|candidate| candidate.endpoint_name != "openrouter"),
            "没有凭据的 OpenRouter 不得出现在可切换计划里"
        );
        assert!(
            resumed
                .excluded
                .iter()
                .any(|reason| reason.contains("openrouter") && reason.contains("凭据")),
            "被排除的端点必须给出人话原因，实际是 {:?}",
            resumed.excluded
        );
        for candidate in resumed.plan.candidates().iter().skip(1) {
            let endpoint = &settings.endpoints[&candidate.endpoint_name];
            let usable =
                candidate.credential_ref.is_some() || endpoint.api_style == ApiStyle::Chatgpt;
            assert!(
                usable,
                "{} 没有任何凭据却被列为可切换的备选",
                candidate.endpoint_name
            );
        }
    }

    #[test]
    fn dot010r_stopped_steer_ends_the_turn_without_overriding_cancellation_or_permission() {
        use crate::agent::objective::{DecisionType, ObjectiveStatus};
        for status in [ObjectiveStatus::Active, ObjectiveStatus::WaitingSystem] {
            let current = projection_objective(status, DecisionType::Waiting, None);
            assert_eq!(chat_run_status(&current, true, chat_settlement_status(&current)), "failed_setup");
            assert_eq!(chat_run_status(&current, false, chat_settlement_status(&current)), "waiting_system");
        }
        // PR observation can have a durable answer even for an orphan.
        let orphan = projection_objective(ObjectiveStatus::LegacyOrphan, DecisionType::Waiting, None);
        assert_eq!(chat_run_status(&orphan, false, "completed"), "completed");
        assert_eq!(chat_run_status(&orphan, true, "system_incident"), "system_incident");
        let cancelled = projection_objective(ObjectiveStatus::Cancelled, DecisionType::Cancelled, None);
        assert_eq!(chat_run_status(&cancelled, true, chat_settlement_status(&cancelled)), "cancelled");
        let waiting = projection_objective(ObjectiveStatus::WaitingAuthorization, DecisionType::Waiting, None);
        assert_eq!(chat_run_status(&waiting, true, chat_settlement_status(&waiting)), "waiting_user");
    }

    async fn legacy_document_setup_case(case: &str) {
        use crate::agent::{objective::{ObjectiveStatus, ObjectiveStore}, TurnCapability::Implement};
        use crate::storage::{db::connect_startup, load_agent_history};
        use attachment_staging::{Handoff, UNVERIFIED};
        use turn_directory::{identity, Entry, Turn};
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let work = tmp.path().join("work");
        let input = src.join(".codefactory/attachments/input file.txt");
        std::fs::create_dir_all(input.parent().unwrap()).unwrap();
        std::fs::create_dir(&work).unwrap();
        let path = tmp.path().join("fixture.sqlite");
        let url = path.to_str().unwrap();
        let db = connect_startup(url).await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode)
                     VALUES ('s','fixture',?,'fixture',1,1,'legacy')")
            .bind(src.to_str().unwrap()).execute(&db).await.unwrap();
        let control = crate::ChatRunControl::pending();
        let line = format!("请修改项目代码\n- [input](<file://{0}>) (0.1 KB) — 本地路径: {0}", input.display());
        let admission = admit_persisted_chat_turn(&db,&control,"s",Some("root"),&line).await.unwrap();
        assert_eq!(admission.contract.capability, Implement);
        let objective = &admission.objective.id;
        let turn = Turn { session: "s", root: "root", objective };
        let binding = serde_json::json!({
            "source": identity(&src).unwrap(), "execution": identity(&work).unwrap(), "objective": objective
        });
        sqlx::query("INSERT INTO gate_events(id,session_id,kind,content,created_at)
            VALUES ('turn-directory:root','s','turn_directory',?,1)")
            .bind(binding.to_string()).execute(&db).await.unwrap();
        let resume = matches!(case, "resume" | "reclaimed" | "resume_rollback");
        if resume { std::fs::write(&input, "before").unwrap(); }
        let first = stage_chat_documents(load_agent_history(&db, "s").await.unwrap(),
            src.to_str().unwrap(), &work, Implement,
            Handoff { db: &db, turn, run: &control.run_instance_id, entry: admission.directory_entry, outputs: None }).await;
        let (db,control,reason,permit) = if resume {
            let prepared = first.unwrap();
            let rel = prepared[0].content.split_once(" — 本地路径: ").unwrap().1;
            let waiting = converge_aborted_chat_setup(&db,&control,"s",Some("ordinary transient setup failure"))
                .await.unwrap().unwrap().objective;
            assert_eq!(waiting.status, ObjectiveStatus::WaitingSystem);
            persist_chat_objective_projection(&db,"root",&waiting).await.unwrap().unwrap();
            db.close().await;
            std::fs::write(work.join(rel), "change").unwrap();
            let db = connect_startup(url).await.unwrap();
            let stale = Utc::now().timestamp_millis()-31*60_000;
            sqlx::query("UPDATE objective_remediations SET status='claimed', lease_owner='previous',
                lease_expires_at=?1, created_at=?1, updated_at=?1, next_observation_at=?1 WHERE objective_id=?2")
                .bind(stale).bind(objective).execute(&db).await.unwrap();
            let claims = ObjectiveStore::new(db.clone()).claim_due_remediations("fixture-worker",1,60_000)
                .await.unwrap();
            assert_eq!(claims.len(),1);
            assert_eq!(claims[0].objective.id,*objective);
            let control = crate::ChatRunControl::pending();
            register_chat_run_control(&db,&control,"s").await.unwrap();
            bind_chat_run_root(&db,&control.run_instance_id,"s","root").await.unwrap();
            assert!(bind_chat_run_objective(&db,&control.run_instance_id,"s","root",objective,claims[0].objective.revision)
                .await.unwrap().is_none());
            let err = stage_chat_documents(load_agent_history(&db,"s").await.unwrap(),src.to_str().unwrap(),
                &work,Implement,Handoff { db:&db,turn,run:&control.run_instance_id,entry:Entry::Resume,outputs:None })
                .await.unwrap_err();
            let claim = &claims[0];
            let permit = codefactory_agent_loop::tool::MutationPermit {
                objective_id: claim.objective.id.clone(),
                remediation_id: claim.remediation_id.clone(),
                owner: "fixture-worker".into(),
                claim_epoch: claim.claim_epoch,
                binding_id: claim.binding_id.clone(),
                resource_generation: claim.resource_generation,
            };
            (db,control,setup_failure_reason(&err),Some(permit))
        } else {
            (db,control,first.unwrap_err().to_string(),None)
        };
        assert_eq!(reason,UNVERIFIED);
        let control = Arc::new(control);
        match case {
            "cancel" => control.cancel.store(true, Ordering::SeqCst),
            "newer" => { sqlx::query("UPDATE objectives SET revision=revision+1 WHERE id=?")
                .bind(objective).execute(&db).await.unwrap(); }
            "reclaimed" => { sqlx::query("UPDATE objective_remediations SET attempt_index=attempt_index+1 WHERE objective_id=?")
                .bind(objective).execute(&db).await.unwrap(); }
            "other" => { sqlx::query("INSERT INTO chat_turn_state(root_turn_id,session_id,phase,status,started_at,updated_at)
                VALUES ('other','s','running','running',2,2)").execute(&db).await.unwrap(); }
            "rollback" | "resume_rollback" => {
                sqlx::query("CREATE TRIGGER reject_stop BEFORE UPDATE OF terminal_revision ON chat_turn_state
                    BEGIN SELECT RAISE(ABORT,'fixture'); END").execute(&db).await.unwrap();
                let flags: crate::ChatCancelMap = Default::default();
                flags.lock().await.insert("s".into(),control.clone());
                let mut guard = ChatRunningSetupGuard::new(flags.clone(),"s".into(),control.clone());
                guard.attach_durable_db(db.clone());
                assert!(guard.settle_with_claim(Some(&reason),permit.as_ref()).await.is_err());
                assert!(sqlx::query_scalar::<_,bool>("SELECT o.status=? AND r.status='active'
                    AND NOT EXISTS(SELECT 1 FROM objective_events WHERE objective_id=o.id AND status='failed')
                    FROM objectives o JOIN chat_run_controls r ON r.objective_id=o.id WHERE o.id=? AND r.run_instance_id=?")
                    .bind(if resume {"waiting_system"} else {"active"}).bind(objective)
                    .bind(&control.run_instance_id).fetch_one(&db).await.unwrap());
                sqlx::query("DROP TRIGGER reject_stop").execute(&db).await.unwrap();
                drop(guard);
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    while flags.lock().await.contains_key("s") { tokio::task::yield_now().await; }
                }).await.unwrap();
                assert_eq!(ObjectiveStore::new(db.clone()).get(objective).await.unwrap().unwrap().status,
                           ObjectiveStatus::Failed,"case={case}");
            }
            _ => {}
        }
        let result = converge_setup_with_claim(&db,&control,"s",Some(&reason),permit.as_ref()).await.unwrap();
        if matches!(case,"newer"|"other"|"reclaimed") {
            assert!(result.is_none());
            let current = ObjectiveStore::new(db.clone()).get(objective).await.unwrap().unwrap();
            assert_eq!(current.status,if resume {ObjectiveStatus::WaitingSystem} else {ObjectiveStatus::Active});
            assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM chat_turn_state WHERE completed_at IS NOT NULL")
                .fetch_one(&db).await.unwrap(),0);
            return;
        }
        let settled = result.unwrap();
        if case=="cancel" { assert_eq!(settled.objective.status,ObjectiveStatus::Cancelled); return; }
        assert_eq!(settled.objective.status,ObjectiveStatus::Failed,"case={case}");
        persist_chat_objective_projection(&db,"root",&settled.objective).await.unwrap().unwrap();
        let again = converge_aborted_chat_setup(&db,&control,"s",Some(&reason)).await.unwrap().unwrap();
        assert_eq!(again.objective.revision,settled.objective.revision);
        assert!(sqlx::query_scalar::<_,bool>(
            "SELECT t.completed_at IS NOT NULL AND t.terminal_reason=? AND t.terminal_revision=o.revision
               AND o.completed_at IS NOT NULL AND o.next_observation_at IS NULL AND o.remediation_id IS NULL
               AND r.status='completed' AND r.settled_at IS NOT NULL AND m.content=?
               AND (SELECT count(*) FROM objective_events WHERE objective_id=o.id AND status='failed')=1
               AND NOT EXISTS(SELECT 1 FROM objective_remediations WHERE objective_id=o.id
                    AND status NOT IN ('superseded','completed','cancelled'))
             FROM chat_turn_state t JOIN objectives o ON o.id=t.objective_id JOIN messages m ON m.id=t.root_turn_id
             JOIN chat_run_controls r ON r.objective_id=t.objective_id AND r.root_turn_id=t.root_turn_id
             WHERE t.root_turn_id='root' AND r.run_instance_id=?")
            .bind(UNVERIFIED).bind(&line).bind(&control.run_instance_id).fetch_one(&db).await.unwrap());
        db.close().await;
    }

    #[tokio::test]
    async fn dot010r_legacy_setup_missing_document_stops_first_attempt() {
        legacy_document_setup_case("first").await;
    }
    #[tokio::test]
    async fn dot010r_legacy_setup_replaced_copy_stops_resumed_wait() {
        legacy_document_setup_case("resume").await;
    }
    #[tokio::test]
    async fn dot010r_legacy_setup_document_stop_is_atomic_and_fenced() {
        for case in ["cancel","newer","other","reclaimed","rollback","resume_rollback"] {
            legacy_document_setup_case(case).await;
        }
    }

    #[tokio::test]
    async fn dot010r_resumed_steer_stop_requires_the_committed_turn() {
        let db = SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        sqlx::query("CREATE TABLE chat_turn_state(root_turn_id,session_id,objective_id,completed_at,terminal_reason)")
            .execute(&db).await.unwrap();
        let turn = turn_directory::Turn { session: "s", root: "r", objective: "o" };
        let error = ChatFailure { text: attachment_staging::UNVERIFIED.into(), dispatch: false };
        let stop = "INSERT INTO chat_turn_state VALUES ('r','s','o',1,?)";
        let mut tx = db.begin().await.unwrap();
        sqlx::query(stop).bind(&error.text).execute(&mut *tx).await.unwrap();
        tx.rollback().await.unwrap();
        assert!(!error.committed_steer_stop(&db, turn).await.unwrap());
        sqlx::query(stop).bind(&error.text).execute(&db).await.unwrap();
        for other in [
            turn_directory::Turn { root: "previous", ..turn },
            turn_directory::Turn { session: "other", ..turn },
            turn_directory::Turn { objective: "other", ..turn },
        ] {
            assert!(!error.committed_steer_stop(&db, other).await.unwrap());
        }
        for _ in 0..2 {
            assert!(error.committed_steer_stop(&db, turn).await.unwrap());
        }
        sqlx::query("UPDATE chat_turn_state SET terminal_reason='cancelled'").execute(&db).await.unwrap();
        assert!(!error.committed_steer_stop(&db, turn).await.unwrap());
        sqlx::query("UPDATE chat_turn_state SET terminal_reason=?,completed_at=NULL")
            .bind(&error.text).execute(&db).await.unwrap();
        assert!(!error.committed_steer_stop(&db, turn).await.unwrap());
    }

    #[test]
    fn dot010r_first_route_wait_already_owns_the_workspace_uploads() {
        let send = source_body(include_str!("chat.rs"), "async fn send_message_with_origin(");
        let handoff = send.find("stage_chat_documents(").unwrap();
        assert!(send.find("turn.resolve_chat_execution_cwd(").unwrap() < handoff);
        assert!(handoff < send.find("resolve_turn_route_with_history(").unwrap());
    }

    /// M155 R1/R2（结构回归）：续跑入口不得再自己拼路由，也不得在模型调用之前
    /// 失败后直接返回，把回合留在 running。
    #[test]
    fn resume_entry_points_use_the_single_turn_route_entry_and_settle_failures() {
        let source = include_str!("chat.rs");
        for entry in [
            "pub(crate) async fn resume_thin_running_session(",
            "async fn resume_chat_objective_inner(",
        ] {
            let body = source_body(source, entry);
            let limit = body.find("thin_resume_contract(")
                .expect("restore applied instructions before workspace setup");
            if let Some(prompt) = body.find("push_thin_resume_prompt(") {
                assert!(limit < prompt, "validate stored history before appending the resume prompt");
            }
            assert!(limit < body.find("resolve_chat_execution_cwd(").unwrap(), "{entry}");
            assert!(
                body.contains("resolve_turn_route(") || body.contains("resolve_turn_route_with_history("),
                "{entry} 必须走唯一路由入口"
            );
            assert!(
                !body.contains("settings_for_session_route("),
                "{entry} 不得自己拼会话路由"
            );
            assert!(
                !body.contains("resolve_route_plan("),
                "{entry} 不得旁路唯一路由入口"
            );
            assert!(
                body.contains("settle_now(Some(&reason))"),
                "{entry} 在模型调用前失败时必须结算回合"
            );
        }
    }

    /// M155 R2/R4：续跑在模型调用之前失败（这里是 M155 现场那句 AUTH_MISSING），
    /// 必须结算成一个可解释的等待——不能留在 Active 回合里，且新的「继续」
    /// 立即可被准入（运行控制已结算）。
    #[tokio::test]
    async fn route_failure_before_the_first_model_call_settles_the_turn_as_a_wait() {
        use crate::agent::objective::{
            CreateObjective, ObjectiveKind, ObjectiveStatus, ObjectiveStore, RecoveryDomain,
        };

        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        crate::agent::delivery_run::ensure_schema(&pool)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE chat_turn_state (
               root_turn_id TEXT PRIMARY KEY,
               session_id TEXT NOT NULL,
               objective_id TEXT
             )",
        )
        .execute(&pool)
        .await
        .unwrap();
        crate::agent::objective::ensure_schema(&pool).await.unwrap();
        let store = ObjectiveStore::new(pool.clone());
        let objective = store
            .create(CreateObjective {
                id: "objective-route-failure".into(),
                kind: ObjectiveKind::LocalMutation,
                session_id: Some("session-route-failure".into()),
                root_turn_id: Some("turn-route-failure".into()),
                domain: RecoveryDomain::Chat,
                requested_acceptance: "validated_change".into(),
                created_surface: "test".into(),
            })
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO chat_turn_state(root_turn_id, session_id, objective_id)
             VALUES ('turn-route-failure', 'session-route-failure', ?)",
        )
        .bind(&objective.id)
        .execute(&pool)
        .await
        .unwrap();

        let control = crate::ChatRunControl::pending();
        register_chat_run_control(&pool, &control, "session-route-failure")
            .await
            .unwrap();
        bind_chat_run_root(
            &pool,
            &control.run_instance_id,
            "session-route-failure",
            "turn-route-failure",
        )
        .await
        .unwrap();
        bind_chat_run_objective(
            &pool,
            &control.run_instance_id,
            "session-route-failure",
            "turn-route-failure",
            &objective.id,
            objective.revision,
        )
        .await
        .unwrap();

        let reason = "首选端点失败：AUTH_MISSING: openrouter 尚未配置凭据\n所有可用模型端点均不可用".to_string();
        let settled = converge_aborted_chat_setup(
            &pool,
            &control,
            "session-route-failure",
            Some(&reason),
        )
        .await
        .expect("the admitted turn converges")
        .expect("the objective carries the receipt");
        assert_ne!(
            settled.objective.status,
            ObjectiveStatus::Active,
            "路由失败不得把回合留在运行中的 Active 状态"
        );
        assert!(
            matches!(
                settled.objective.status,
                ObjectiveStatus::WaitingSystem
                    | ObjectiveStatus::WaitingCoreInput
                    | ObjectiveStatus::WaitingAuthorization
                    | ObjectiveStatus::WaitingBusinessDecision
            ),
            "失败必须以可解释的等待结算，实际是 {:?} / failure_code {:?}",
            settled.objective.status,
            settled.objective.failure_code
        );
        let control_status: String =
            sqlx::query_scalar("SELECT status FROM chat_run_controls WHERE run_instance_id=?")
                .bind(&control.run_instance_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            control_status, "completed",
            "运行控制必须结算，下一条「继续」不能被死回合挡住"
        );
    }

    #[tokio::test]
    async fn automatic_image_route_excludes_text_only_candidates_before_transport() {
        let mut settings = crate::config::settings::Settings::default();
        settings.default_endpoint = "deepseek".into();
        settings.default_model = "deepseek-v4-pro".into();
        settings.endpoints.clear();
        settings.endpoints.insert(
            "deepseek".into(),
            Endpoint {
                base_url: "https://api.deepseek.example/v1".into(),
                key_ref: Some("deepseek-secret".into()),
                api_style: ApiStyle::Openai,
                custom_models: vec![],
                active_model: Some("deepseek-v4-pro".into()),
            },
        );
        settings.endpoints.insert(
            "chatgpt".into(),
            Endpoint {
                base_url: crate::codex_auth::CHATGPT_BASE_URL.into(),
                key_ref: None,
                api_style: ApiStyle::Chatgpt,
                custom_models: vec![],
                active_model: Some("gpt-5.5".into()),
            },
        );

        let (plan, _) = resolve_route_plan(&settings, "deepseek-v4-pro", "auto", true)
            .await
            .expect("vision route exists");

        assert_eq!(plan.candidates().len(), 1);
        assert_eq!(plan.candidates()[0].endpoint_name, "chatgpt");
        assert_eq!(plan.candidates()[0].model_id, "gpt-5.5");
    }

    #[tokio::test]
    async fn prefer_retries_the_selected_primary_while_auto_respects_recent_health() {
        let mut settings = crate::config::settings::Settings::default();
        settings.default_endpoint = "chatgpt".into();
        settings.default_model = "gpt-5.5".into();
        settings.endpoints.clear();
        settings.endpoints.insert(
            "chatgpt".into(),
            Endpoint {
                base_url: crate::codex_auth::CHATGPT_BASE_URL.into(),
                key_ref: None,
                api_style: ApiStyle::Chatgpt,
                custom_models: vec![],
                active_model: Some("gpt-5.5".into()),
            },
        );
        settings.endpoints.insert(
            "deepseek".into(),
            Endpoint {
                base_url: "https://api.deepseek.example/v1".into(),
                key_ref: Some("deepseek-secret".into()),
                api_style: ApiStyle::Openai,
                custom_models: vec![],
                active_model: Some("deepseek-v4-pro".into()),
            },
        );

        let (prefer_plan, _) = resolve_route_plan(&settings, "gpt-5.5", "prefer", false)
            .await
            .expect("prefer route");
        let prefer_health = EndpointHealthRegistry::new(Duration::from_secs(120));
        prefer_health.mark_unavailable("chatgpt");
        let prefer_state = ActiveRouteState::from_plan_with_health(prefer_plan, prefer_health);
        assert_eq!(prefer_state.current().endpoint_name, "chatgpt");

        let (auto_plan, _) = resolve_route_plan(&settings, "gpt-5.5", "auto", false)
            .await
            .expect("auto route");
        let auto_health = EndpointHealthRegistry::new(Duration::from_secs(120));
        auto_health.mark_unavailable("chatgpt");
        let auto_state = ActiveRouteState::from_plan_with_health(auto_plan, auto_health);
        assert_eq!(auto_state.current().endpoint_name, "deepseek");
        assert!(auto_state.take_initial_route_change().is_some());
    }

    /// CF-QUOTA-R3 (integration). A subscription endpoint over its window cap
    /// hands the turn to the next endpoint, and comes back on its own once the
    /// window resets. R5: a pay-per-token fallback is never capped.
    #[tokio::test]
    async fn a_subscription_endpoint_over_its_window_cap_hands_over_and_returns_after_reset() {
        use crate::agent::quota_cap::{
            shared_quota_ledger, EndpointQuota, UsageSource, WindowUsage,
        };

        // A synthetic base URL so this test's ledger entry can never collide
        // with another test driving the real ChatGPT endpoint through the
        // process-wide ledger.
        const QUOTA_TEST_BASE: &str = "https://chatgpt.example/quota-test";

        let mut settings = crate::config::settings::Settings::default();
        settings.default_endpoint = "quota-chatgpt".into();
        settings.default_model = "gpt-5.5".into();
        settings.endpoints.clear();
        settings.endpoints.insert(
            "quota-chatgpt".into(),
            Endpoint {
                base_url: QUOTA_TEST_BASE.into(),
                key_ref: None,
                api_style: ApiStyle::Chatgpt,
                custom_models: vec![],
                active_model: Some("gpt-5.5".into()),
            },
        );
        settings.endpoints.insert(
            "deepseek".into(),
            Endpoint {
                base_url: "https://api.deepseek.example/v1".into(),
                key_ref: Some("deepseek-secret".into()),
                api_style: ApiStyle::Openai,
                custom_models: vec![],
                active_model: Some("deepseek-v4-pro".into()),
            },
        );

        let ledger = shared_quota_ledger();
        let now = chrono::Utc::now().timestamp_millis();
        let server = |ratio: f64| EndpointQuota {
            source: UsageSource::ServerReported,
            provider_allows_usage: false,
            five_hour: WindowUsage {
                used_ratio: ratio,
                resets_at_ms: Some(now + 1_800_000),
            },
            weekly: WindowUsage {
                used_ratio: 0.2,
                resets_at_ms: Some(now + 86_400_000),
            },
            observed_at_ms: now,
        };

        ledger.record_server_usage(QUOTA_TEST_BASE, server(0.85));
        for policy in ["prefer", "fixed"] {
            let (preferred, _) = resolve_route_plan(&settings, "gpt-5.5", policy, false).await.unwrap();
            assert!(preferred.quota_notice("quota-chatgpt").is_none(), "85% is not exhaustion");
            let active = ActiveRouteState::from_plan_with_health(
                preferred, EndpointHealthRegistry::new(Duration::from_secs(120)),
            );
            assert_eq!(active.current().endpoint_name, "quota-chatgpt");
            assert!(active.take_initial_route_change().is_none());
        }

        ledger.record_server_usage(QUOTA_TEST_BASE, server(1.0));
        let (plan, _) = resolve_route_plan(&settings, "gpt-5.5", "prefer", false)
            .await
            .expect("plan builds");
        let state = ActiveRouteState::from_plan_with_health(
            plan,
            EndpointHealthRegistry::new(Duration::from_secs(120)),
        );
        assert_eq!(state.current().endpoint_name, "deepseek");
        let change = state
            .take_initial_route_change()
            .expect("quota handover is announced");
        assert_eq!(change.kind, crate::agent::failover::RouteChangeKind::QuotaCap);
        assert!(change.notice().contains("已用 100%"), "{}", change.notice());
        assert!(change.notice().contains("DeepSeek"), "{}", change.notice());

        // Window reset → the very next plan comes back to the subscription
        // endpoint with no switching notice at all.
        ledger.record_server_usage(QUOTA_TEST_BASE, server(0.0));
        let (reset_plan, _) = resolve_route_plan(&settings, "gpt-5.5", "prefer", false)
            .await
            .expect("plan builds");
        let reset_state = ActiveRouteState::from_plan_with_health(
            reset_plan,
            EndpointHealthRegistry::new(Duration::from_secs(120)),
        );
        assert_eq!(reset_state.current().endpoint_name, "quota-chatgpt");
        assert!(reset_state.take_initial_route_change().is_none());

        ledger.clear(QUOTA_TEST_BASE);
    }

    /// M152/R1：留余量的备选必须真的可用。备选没有凭据时计划保留 GPT，既不报
    /// 错也不切走，并把原因写进会话说明。
    #[tokio::test]
    async fn m152_reserve_handover_requires_a_usable_alternative() {
        use crate::agent::quota_cap::{
            shared_quota_ledger, EndpointQuota, UsageSource, WindowUsage,
        };

        const BASE: &str = "https://m152-quota-gpt.example";
        let mut settings = crate::config::settings::Settings::default();
        settings.default_endpoint = "quota-gpt".into();
        settings.default_model = "gpt-5.5".into();
        settings.endpoints.clear();
        settings.endpoints.insert(
            "quota-gpt".into(),
            Endpoint {
                base_url: BASE.into(),
                key_ref: Some("codex-session".into()),
                api_style: ApiStyle::Chatgpt,
                custom_models: vec![],
                active_model: Some("gpt-5.5".into()),
            },
        );
        settings.endpoints.insert(
            "deepseek".into(),
            Endpoint {
                base_url: "https://m152-deepseek.example/v1".into(),
                key_ref: None,
                api_style: ApiStyle::Openai,
                custom_models: vec![],
                active_model: Some("deepseek-v4-pro".into()),
            },
        );

        let ledger = shared_quota_ledger();
        let now = chrono::Utc::now().timestamp_millis();
        ledger.record_server_usage(
            BASE,
            EndpointQuota {
                source: UsageSource::ServerReported,
                provider_allows_usage: false,
                five_hour: WindowUsage {
                    used_ratio: 0.85,
                    resets_at_ms: Some(now + 1_800_000),
                },
                weekly: WindowUsage {
                    used_ratio: 0.2,
                    resets_at_ms: Some(now + 86_400_000),
                },
                observed_at_ms: now,
            },
        );

        let (plan, _) = resolve_route_plan(&settings, "gpt-5.5", "prefer", false)
            .await
            .expect("M152: 没有可用的留余量备选时不能直接报错");
        assert_eq!(plan.candidates()[0].endpoint_name, "quota-gpt");
        assert!(
            plan.quota_notice("quota-gpt").is_none(),
            "M152: 缺凭据的备选不能承载留余量切走"
        );
        assert!(plan.quota_keep_notice().is_none(), "M164：不得提示继续使用已达上限的 GPT");

        let state = ActiveRouteState::from_plan_with_health(
            plan,
            EndpointHealthRegistry::new(Duration::from_secs(120)),
        );
        assert_eq!(state.current().endpoint_name, "quota-gpt");

        ledger.clear(BASE);
    }

    #[test]
    fn structured_auth_expired_is_detected_even_when_chatgpt_was_a_fallback() {
        assert!(is_chatgpt_auth_expired(
            "deepseek",
            "AUTH_EXPIRED: ChatGPT 授权已过期"
        ));
    }

    #[test]
    fn full_access_is_permission_only_and_does_not_override_chat_mode() {
        assert_eq!(
            select_chat_mode(true, None, "这是怎么了？"),
            crate::agent::AgentMode::Interactive
        );
        assert_eq!(
            select_chat_mode(false, None, "这是怎么了？"),
            crate::agent::AgentMode::Interactive
        );
        assert_eq!(
            select_chat_mode(true, Some("方案已经准备好。是否开始实施？"), "做吧"),
            crate::agent::AgentMode::Execute
        );
    }

    #[tokio::test]
    async fn supervised_chat_task_converts_a_panic_into_a_visible_failure() {
        let result = supervise_chat_task(async move {
            panic!("synthetic agent panic");
            #[allow(unreachable_code)]
            Ok::<(), AppError>(())
        })
        .await;

        let failure = result.expect_err("panic must not disappear with the JoinHandle");
        assert!(failure.contains("后台执行异常"));
        assert!(failure.contains("synthetic agent panic"));
    }
}

// ── Chat file links and session attachments (M135) ───────────────────────────
#[path = "chat_output_files.rs"]
pub(crate) mod output_files;

// Every chat-side opener and attachment write lives here so the messages, tool
// cards and the composer share one allow-listed route. Scripts and unknown
// files are revealed in the file manager, never executed.
pub mod chat_links {
    use std::path::{Path, PathBuf};
    use tauri::Manager;

    use crate::commands::files::SavedAttachment;

    /// Where an attachment lands. Project sessions keep the historical
    /// `<cwd>/.codefactory/attachments`; projectless sessions get a per-session
    /// directory under the app data dir so a quick chat can attach too.
    pub fn attachment_dir(
        data: &Path,
        cwd: Option<&str>,
        session: Option<&str>,
    ) -> Result<PathBuf, String> {
        if let Some(cwd) = cwd.filter(|v| !v.trim().is_empty()) {
            return Ok(PathBuf::from(cwd).join(".codefactory").join("attachments"));
        }
        let session = session.unwrap_or("unscoped");
        if session.is_empty()
            || !session
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err("invalid attachment session id".into());
        }
        Ok(data.join("attachments").join(session))
    }

    pub(super) fn anonymous_workspace(data: &Path, id: &str) -> Result<PathBuf, String> {
        let dir = attachment_dir(data, None, Some(id))?;
        super::attachment_staging::create_scoped_dir(data, &["attachments", id])
            .map_err(|error| error.to_string())?;
        Ok(dir)
    }

    fn normalize_local(target: &str) -> Result<String, String> {
        let mut path = if target.to_ascii_lowercase().starts_with("file://") {
            let url = url::Url::parse(target).map_err(|e| e.to_string())?;
            if !url.username().is_empty() || url.password().is_some() || url.port().is_some() {
                return Err("invalid file URL".into());
            }
            let decoded = percent_decode(url.path())?;
            match url.host_str() {
                Some(host) if host != "localhost" => format!("//{host}{decoded}"),
                _ => decoded,
            }
        } else {
            target.to_string()
        };
        if path.starts_with("\\\\?\\UNC\\") {
            path = format!("\\\\{}", &path[8..]);
        } else if path.starts_with("\\\\?\\") {
            path = path[4..].to_string();
        }
        if path.as_bytes().first() == Some(&b'/') && path.as_bytes().get(2) == Some(&b':') {
            path = path[1..].to_string();
        }
        let drive =
            path.as_bytes().get(1) == Some(&b':') && path.as_bytes()[0].is_ascii_alphabetic();
        if path.is_empty()
            || path.contains('\0')
            || (!drive && path.split(['/', '\\']).next().unwrap_or("").contains(':'))
        {
            return Err("only local paths and http(s) links are allowed".into());
        }
        if drive && !matches!(path.as_bytes().get(2), Some(b'/') | Some(b'\\')) {
            return Err("drive-relative paths are not supported".into());
        }
        Ok(path)
    }

    fn percent_decode(value: &str) -> Result<String, String> {
        let bytes = value.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' {
                let hex = value.get(i + 1..i + 3).ok_or("invalid file URL escape")?;
                out.push(u8::from_str_radix(hex, 16).map_err(|_| "invalid file URL escape")?);
                i += 3;
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        }
        String::from_utf8(out).map_err(|e| e.to_string())
    }

    /// Allow known passive document/media formats only. Unknown files, scripts,
    /// executable permissions and runnable ancestors (.app etc.) are revealed.
    fn must_reveal(path: &Path, metadata: &std::fs::Metadata) -> bool {
        if metadata.is_dir() {
            return true;
        }
        let extension = path
            .extension()
            .and_then(|v| v.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let passive = matches!(
            extension.as_str(),
            "txt" | "md"
                | "markdown"
                | "pdf"
                | "docx"
                | "pptx"
                | "xlsx"
                | "csv"
                | "json"
                | "yaml"
                | "yml"
                | "toml"
                | "png"
                | "jpg"
                | "jpeg"
                | "gif"
                | "webp"
                | "mp3"
                | "mp4"
                | "wav"
        );
        if !passive {
            return true;
        }
        if path
            .ancestors()
            .any(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("app")))
        {
            return true;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o111 != 0 {
                return true;
            }
        }
        false
    }

    /// Save a base64 blob for a chat session. Mirrors the project-session
    /// layout and falls back to the app data dir when no project is open.
    #[tauri::command]
    pub async fn save_session_attachment(
        app: tauri::AppHandle,
        cwd: Option<String>,
        session_id: Option<String>,
        filename: String,
        data_base64: String,
    ) -> Result<SavedAttachment, String> {
        use base64::{engine::general_purpose, Engine as _};

        let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
        let dir = attachment_dir(&data, cwd.as_deref(), session_id.as_deref())?;
        std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir failed: {e}"))?;

        let bytes = general_purpose::STANDARD
            .decode(&data_base64)
            .map_err(|e| format!("base64 decode failed: {e}"))?;
        crate::clipboard_attachments::check_size(&filename, bytes.len())?;
        let ext = PathBuf::from(&filename)
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_lowercase())
            .filter(|s| s.chars().all(|c| c.is_ascii_alphanumeric()))
            .unwrap_or_else(|| "bin".into());
        let epoch = chrono::Utc::now().timestamp_millis();
        let rand = uuid::Uuid::new_v4().simple().to_string();
        let safe_name = format!("{epoch}-{}.{ext}", &rand[..8]);
        let path = dir.join(&safe_name);
        std::fs::write(&path, &bytes).map_err(|e| e.to_string())?;
        Ok(SavedAttachment {
            path: path.to_string_lossy().to_string(),
            name: safe_name,
            size_bytes: bytes.len(),
        })
    }

    #[tauri::command]
    pub async fn open_chat_link(
        app: tauri::AppHandle,
        target: String,
        cwd: Option<String>,
        session_id: Option<String>,
    ) -> Result<(), String> {
        if target.starts_with("https://") || target.starts_with("http://") {
            let url = url::Url::parse(&target).map_err(|e| e.to_string())?;
            if url.host_str().is_none() {
                return Err("invalid http(s) URL".into());
            }
            use tauri_plugin_shell::ShellExt;
            #[allow(deprecated)]
            return app.shell().open(url.as_str(), None).map_err(|e| e.to_string());
        }
        let local = normalize_local(&target)?;
        let mut path = PathBuf::from(local);
        if !path.is_absolute() {
            let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
            let base = if let Some(cwd) = cwd.as_deref().filter(|v| !v.trim().is_empty()) {
                PathBuf::from(cwd)
            } else {
                attachment_dir(&data, None, session_id.as_deref())?
            };
            path = base.join(path);
        }
        let path =
            std::fs::canonicalize(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        open_local(&app, &path, false)
    }

    pub(super) fn open_local(
        _app: &tauri::AppHandle, path: &Path, force_reveal: bool,
    ) -> Result<(), String> {
        use crate::util::no_window::NoWindow;
        let metadata = std::fs::metadata(path).map_err(|e| e.to_string())?;
        if metadata.is_file() {
            std::fs::File::open(path).map_err(|e| e.to_string())?;
        } else {
            std::fs::read_dir(path).map_err(|e| e.to_string())?;
        }
        let reveal = force_reveal || must_reveal(path, &metadata);
        #[cfg(target_os = "macos")]
        let mut command = {
            let mut c = std::process::Command::new("/usr/bin/open").no_window();
            if reveal
                && (!metadata.is_dir()
                    || path.extension().is_some_and(|e| e.eq_ignore_ascii_case("app")))
            {
                c.arg("-R");
            }
            c.arg(path);
            c
        };
        #[cfg(target_os = "windows")]
        let mut command = {
            // ShellExecute through the plugin for passive documents; Explorer is
            // exclusively used for reveal, never cmd/start or a shell expression.
            if !reveal {
                use tauri_plugin_shell::ShellExt;
                #[allow(deprecated)]
                return _app
                    .shell()
                    .open(path.to_string_lossy().as_ref(), None)
                    .map_err(|e| e.to_string());
            }
            let mut c = std::process::Command::new("explorer.exe").no_window();
            if !metadata.is_dir() {
                c.arg(format!("/select,{}", path.display()));
            } else {
                c.arg(path);
            }
            c
        };
        #[cfg(all(unix, not(target_os = "macos")))]
        let mut command = {
            let mut c = std::process::Command::new("xdg-open");
            c.arg(if reveal && metadata.is_file() {
                path.parent().unwrap_or(path)
            } else {
                path
            });
            c
        };
        let status = command.no_window().status().map_err(|e| e.to_string())?;
        #[cfg(target_os = "windows")]
        {
            let _ = status;
            Ok(())
        }
        #[cfg(not(target_os = "windows"))]
        if status.success() {
            Ok(())
        } else {
            Err(format!("system opener failed: {status}"))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[tokio::test]
        async fn dot010w_anonymous_uploads_are_readable_only_inside_their_session() {
            use crate::tools::{read, ExecCtx};
            use serde_json::json;
            let tmp = tempfile::tempdir().unwrap();
            let one = attachment_dir(tmp.path(), None, Some("one")).unwrap();
            std::fs::create_dir_all(&one).unwrap();
            let doc = one.join("note.txt");
            std::fs::write(&doc, "Own upload").unwrap();
            for (id, allowed) in [("one", true), ("two", false)] {
                let cwd = anonymous_workspace(tmp.path(), id).unwrap();
                let ctx = ExecCtx::new(cwd, None);
                let out = read::execute(json!({"path": doc}), &ctx).await.unwrap();
                assert_eq!(!out.is_error && out.content.contains("Own upload"), allowed);
            }
            assert!(anonymous_workspace(tmp.path(), "../outside").is_err());
        }

        #[test]
        fn m135_attachment_destinations() {
            assert_eq!(
                attachment_dir(Path::new("/data"), None, Some("session-1")).unwrap(),
                PathBuf::from("/data/attachments/session-1")
            );
            assert_eq!(
                attachment_dir(Path::new("/data"), Some("/project"), None).unwrap(),
                PathBuf::from("/project/.codefactory/attachments")
            );
            assert!(attachment_dir(Path::new("/data"), None, Some("../escape")).is_err());
        }
        #[test]
        fn m135_paths_and_schemes() {
            for (raw, expected) in [
                ("file:///tmp/A%20B.pdf", "/tmp/A B.pdf"),
                ("file:///C:/Users/A%20B/a.pdf", "C:/Users/A B/a.pdf"),
                (r"\\?\C:\Users\a.pdf", r"C:\Users\a.pdf"),
                (r"\\?\UNC\server\share\a.pdf", r"\\server\share\a.pdf"),
                ("file://server/share/a.pdf", "//server/share/a.pdf"),
            ] {
                assert_eq!(normalize_local(raw).unwrap(), expected);
            }
            for unsafe_link in [
                "javascript:alert(1)",
                "mailto:a@b.com",
                "data:text/plain,x",
                "shell:AppsFolder",
                "C:relative.exe",
                "file:///tmp/%00.pdf",
            ] {
                assert!(normalize_local(unsafe_link).is_err(), "{unsafe_link}");
            }
        }
        #[test]
        fn m135_scripts_unknown_and_executable_files_are_revealed() {
            let dir = tempfile::tempdir().unwrap();
            for (name, expected) in [
                ("report.pdf", false),
                ("run.sh", true),
                ("run.exe", true),
                ("run.cmd", true),
                ("unknown", true),
            ] {
                let path = dir.path().join(name);
                std::fs::write(&path, "synthetic").unwrap();
                assert_eq!(
                    must_reveal(&path, &std::fs::metadata(&path).unwrap()),
                    expected
                );
            }
            assert!(must_reveal(dir.path(), &std::fs::metadata(dir.path()).unwrap()));
        }
    }
}

#[cfg(test)]
mod stack_probe {
    #[tokio::test]
    async fn admission_future_stays_inside_the_windows_stack_budget() {
        let pool = sqlx::SqlitePool::connect_lazy("sqlite::memory:").unwrap();
        let control = crate::ChatRunControl::pending();
        let fut = super::admit_persisted_chat_turn(&pool, &control, "probe", None, "hi");
        let bytes = std::mem::size_of_val(&fut);
        drop(fut);
        // Windows executes admission on a 1 MB main-thread stack, so a future
        // that grows by accident (`error[E0277]`-free inlining is silent) turns
        // into 0xc00000fd in CI instead of a compile error. 11.6 KB measured on
        // 2026-10-21; the budget leaves room for small additions only.
        assert!(
            bytes <= 16 * 1024,
            "admission future grew to {bytes} bytes; box heavy awaits (budget 16384)"
        );
    }
}

#[cfg(test)]
mod m170_resume_interrupt_notice_tests {
    use super::*;

    /// R1：文案是人话，说清哪一步、结果未知、已自动继续，且不夹带内部词汇。
    #[test]
    fn m170_interrupt_notice_is_human_and_names_the_step() {
        let text = interrupt_notice_text(Some("write_file"));
        assert!(text.contains("中断"), "notice must say the turn was interrupted: {text}");
        assert!(text.contains("结果未知"), "notice must say the outcome is unknown: {text}");
        assert!(text.contains("write_file"), "notice must name the step: {text}");
        assert!(text.contains("自动继续"), "notice must say the system continued: {text}");
        let generic = interrupt_notice_text(None);
        assert!(generic.contains("中断") && generic.contains("自动继续"), "{generic}");
        for text in [text, generic] {
            for banned in ["thin", "objective", "completion_state", "续跑提示", "{"] {
                assert!(
                    !text.contains(banned),
                    "internal vocabulary `{banned}` leaked into the notice: {text}"
                );
            }
        }
    }

    /// R2/R4：落库一条可见系统消息，同一次中断重复续跑不追加第二行。
    #[tokio::test]
    async fn m170_restart_resume_persists_exactly_one_visible_notice() {
        let pool = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        let session = "m170-session";
        sqlx::query(
            "INSERT INTO sessions(id, title, cwd, model_id, created_at, updated_at) \
             VALUES (?, 'M170 resume notice', '/tmp', 'test-model', 1, 1)",
        )
        .bind(session)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO messages(id, session_id, role, content, created_at) \
             VALUES ('m170-user', ?, 'user', '前台任务：sleep 60', 1)",
        )
        .bind(session)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO messages(id, session_id, role, content, created_at) \
             VALUES ('m170-assistant', ?, 'assistant', '我跑一下这一步。', 2)",
        )
        .bind(session)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO tool_calls(id, message_id, tool_name, arguments, status, created_at) \
             VALUES ('m170-tool', 'm170-assistant', 'write_file', '{\"path\":\"a.txt\"}', 'pending', 3)",
        )
        .execute(&pool)
        .await
        .unwrap();

        let key = format!("thin-restart:{session}:4");
        assert!(
            persist_resume_interrupt_notice(&pool, session, &key).await.unwrap(),
            "the first resume must persist the interrupt notice"
        );
        assert!(
            !persist_resume_interrupt_notice(&pool, session, &key).await.unwrap(),
            "resuming the same interruption twice must not add a second notice"
        );

        let rows: Vec<(String, Option<String>, String)> = sqlx::query_as(
            "SELECT role, completion_state, content FROM messages \
             WHERE session_id=? AND completion_state='turn_notice'",
        )
        .bind(session)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), 1, "expected exactly one visible notice, got {rows:?}");
        assert_eq!(rows[0].0, "system", "the notice must be a system message: {rows:?}");
        assert_eq!(rows[0].1.as_deref(), Some("turn_notice"), "{rows:?}");
        assert!(rows[0].2.contains("中断"), "{rows:?}");
        assert!(
            !rows[0].2.contains("a.txt"),
            "the notice must not dump raw tool arguments: {}",
            rows[0].2
        );

        // 它不能变成用户的新目标：用户消息计数不变。
        let users: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE session_id=? AND role='user'")
                .bind(session)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(users, 1, "the notice must not be persisted as a user turn");
    }
}

#[cfg(test)]
mod m154_resume_after_midturn_kill_tests {
    use super::*;

    /// M154 主路径断言：断点续跑追加的那条消息必须是 user 回合，且经历史修复后
    /// 仍然是最后一条（不会变成 system，也不会被当成 tool 往返）。
    #[test]
    fn m154_resume_message_is_a_user_turn() {
        let message = thin_resume_message("root-1", "session-1", 1_792_654_969_927, "bash: sleep 60");
        assert_eq!(message.role, "user", "resume prompt must not be a system turn");
        assert_eq!(message.id, "thin-resume:root-1");
        assert!(message.tool_calls.is_none());

        // 把「中断前的历史 + 续跑提示」按 wire 形状喂给修复器：最后一条仍是
        // user，中间不出现 system。
        let repaired = codefactory_agent_loop::history_repair::repair_interrupted_history(vec![
            codefactory_agent_loop::types::ChatMessage {
                role: "system".into(),
                content: codefactory_agent_loop::types::MessageContent::Text("you are codefactory".into()),
                tool_calls: None,
                tool_call_id: None,
                name: None,
                reasoning_content: None,
            },
            codefactory_agent_loop::types::ChatMessage {
                role: "user".into(),
                content: codefactory_agent_loop::types::MessageContent::Text("只读演练：sleep 60".into()),
                tool_calls: None,
                tool_call_id: None,
                name: None,
                reasoning_content: None,
            },
            codefactory_agent_loop::types::ChatMessage {
                role: message.role.clone(),
                content: codefactory_agent_loop::types::MessageContent::Text(message.content.clone()),
                tool_calls: None,
                tool_call_id: None,
                name: None,
                reasoning_content: None,
            },
        ]);
        assert_eq!(repaired.len(), 3);
        assert_eq!(repaired.last().unwrap().role, "user");
        assert_eq!(repaired.iter().filter(|m| m.role == "system").count(), 1);
    }
}
