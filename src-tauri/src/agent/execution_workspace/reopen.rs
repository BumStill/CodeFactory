// SPDX-License-Identifier: Apache-2.0
//! Recover a closed managed checkout only for its original, admitted chat retry.
//! A day/name, the index and an old branch alone are not generation receipts.

use super::*;
use crate::agent::objective::{current_process_instance, ObjectiveStore};
use crate::commands::chat::turn_directory::{identity, identity_at};
use anyhow::ensure;
use codefactory_agent_loop::tool::MutationPermit;
use std::fs;
use std::io::ErrorKind;

pub(super) fn artifact_digest(file: &Path) -> Result<String> {
    let mut reader = fs::File::open(file)?;
    let mut hash = Sha256::new();
    std::io::copy(&mut reader, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Seal {
    head: String,
    fingerprint: String,
    execution: String,
}

impl Seal {
    pub(super) fn for_checkout(path: &Path, head: &str, fingerprint: String) -> Option<Self> {
        Some(Self {
            head: head.to_owned(),
            fingerprint,
            execution: identity(path).ok()?,
        })
    }

    pub(super) async fn record(
        &self,
        conn: &mut sqlx::SqliteConnection,
        id: &str,
        now: i64,
    ) -> Result<()> {
        // Some older databases contain only the workspace tables. Preserve
        // ordinary archiving there, without authorizing an unprovable resume.
        if !sqlx::query_scalar::<_,bool>(
            "SELECT count(*)=5 AND (SELECT COUNT(*) FROM pragma_table_info('sessions') WHERE name IN ('delivery_auth_epoch','permission_mode'))=2 FROM sqlite_master WHERE type='table'
             AND name IN ('gate_events','sessions','objectives','objective_bindings','chat_turn_state')"
        ).fetch_one(&mut *conn).await? { return Ok(()); }
        sqlx::query(
            "INSERT INTO gate_events(id, session_id, kind, content, created_at)
             SELECT 'workspace-close:'||w.id, w.session_id, 'workspace_close',
                    json_object('seal',json(?),'turn',d.content,'epoch',s.delivery_auth_epoch,'permission',s.permission_mode,'binding',b.id,'generation',b.resource_generation,
                                'branch',w.branch_name,'repo',w.repo_identity,'tree',w.worktree_identity,'receipt',w.failure_detail), ?
             FROM execution_workspaces w JOIN sessions s ON s.id=w.session_id AND s.delivery_mode='legacy'
             JOIN objectives o ON o.id=w.objective_id AND o.session_id=s.id
             JOIN chat_turn_state t ON t.objective_id=o.id AND t.session_id=s.id
               AND t.root_turn_id=COALESCE(NULLIF(o.resume_cursor,''),o.root_turn_id)
             JOIN gate_events d ON d.id='turn-directory:'||t.root_turn_id AND d.kind='turn_directory' AND d.session_id=s.id
             JOIN objective_bindings b ON b.objective_id=o.id AND b.domain='chat'
               AND b.resource_kind='chat_root_turn' AND b.resource_id=t.root_turn_id
             WHERE w.id=? AND w.state='closed' AND w.closed_at=? AND w.failure_code='archive_remove_pending'
               AND o.status IN ('active','waiting_system') AND t.completed_at IS NULL AND t.terminal_reason IS NULL
               AND t.visible_final_message_id IS NULL AND json_valid(d.content)
               AND json_extract(d.content,'$.objective')=w.objective_id AND json_extract(d.content,'$.execution')=?
               AND NOT EXISTS(SELECT 1 FROM objective_bindings n WHERE n.domain=b.domain AND n.resource_kind=b.resource_kind
                 AND n.resource_id=b.resource_id AND n.resource_generation>b.resource_generation)
             ON CONFLICT(id) DO UPDATE SET content=excluded.content,created_at=excluded.created_at
             WHERE gate_events.session_id=excluded.session_id AND gate_events.kind=excluded.kind"
        ).bind(serde_json::to_string(self)?).bind(now).bind(id).bind(now).bind(&self.execution)
            .execute(conn).await?;
        Ok(())
    }
}

pub(crate) struct Resume<'a> {
    pub session: &'a str,
    pub root: &'a str,
    pub source: &'a Path,
    pub run: &'a crate::ChatRunControl,
    pub permit: &'a MutationPermit,
}

#[derive(FromRow, PartialEq)]
struct Receipt {
    content: String,
    closed_at: i64,
    turn: String,
    detail: String,
    pending: bool,
    instruction: String,
}

impl Resume<'_> {
    // Check the current run and turn as well as the lease: a valid lease
    // alone can belong to a different root or a cancelled execution.
    async fn authorize(
        &self,
        conn: &mut sqlx::SqliteConnection,
        row: &WorkspaceRow,
        allow_pending: bool,
    ) -> Result<Receipt> {
        let p = self.permit;
        ensure!(
            !self.run.cancel.load(std::sync::atomic::Ordering::SeqCst)
                && p.binding_id.is_some()
                && p.resource_generation.is_some()
                && ObjectiveStore::claim_is_current_in(conn, p).await?,
            "stale recovery claim"
        );
        let source = identity(self.source).map_err(|_| anyhow!("source changed"))?;
        // Same opaque chat root identity as ensure_objective_binding.
        let binding_digest = format!(
            "sha256:{:x}",
            Sha256::digest(format!("{}\0chat_root_turn\0{}", p.objective_id, self.root).as_bytes())
        );
        let receipt=sqlx::query_as::<_,Receipt>(
            "SELECT a.content, w.closed_at, d.content AS turn, w.failure_detail AS detail,
                    w.failure_code IS NOT NULL AS pending, m.content AS instruction
             FROM execution_workspaces w JOIN sessions s ON s.id=w.session_id AND s.delivery_mode='legacy'
             JOIN objectives o ON o.id=w.objective_id AND o.session_id=s.id
             JOIN chat_turn_state t ON t.objective_id=o.id AND t.session_id=s.id
               AND t.root_turn_id=COALESCE(NULLIF(o.resume_cursor,''),o.root_turn_id)
             JOIN messages m ON m.id=t.root_turn_id AND m.session_id=s.id AND m.role='user'
             JOIN chat_run_controls r ON r.session_id=t.session_id AND r.root_turn_id=t.root_turn_id AND r.objective_id=o.id
             JOIN objective_bindings b ON b.objective_id=o.id AND b.domain='chat'
               AND b.resource_kind='chat_root_turn' AND b.resource_id=t.root_turn_id
             JOIN gate_events d ON d.id='turn-directory:'||t.root_turn_id AND d.session_id=s.id AND d.kind='turn_directory'
             JOIN gate_events a ON a.id='workspace-close:'||w.id AND a.session_id=s.id AND a.kind='workspace_close'
             WHERE w.id=? AND w.objective_id=? AND w.session_id=? AND t.root_turn_id=?
               AND r.run_instance_id=? AND r.created_process_instance=? AND r.objective_revision=o.revision
               AND r.status='active' AND r.settled_at IS NULL AND r.cancel_requested_at IS NULL
               AND t.status NOT IN ('completed','cancelled','failed','superseded','interrupted','failed_internal','failed_setup')
               AND t.completed_at IS NULL AND t.terminal_reason IS NULL AND t.terminal_revision IS NULL
               AND o.domain='chat' AND b.identity_digest=?
               AND NOT EXISTS(SELECT 1 FROM delivery_stop_fences f WHERE f.session_id=s.id)
               AND t.visible_final_message_id IS NULL AND o.status='waiting_system'
               AND o.kind IN ('local_mutation','delivery','live')
               AND s.delivery_auth_epoch=json_extract(a.content,'$.epoch')
               AND s.permission_mode=json_extract(a.content,'$.permission')
               AND NOT EXISTS(SELECT 1 FROM task_runs WHERE sub_session_id=s.id AND read_only=1)
               AND b.id=? AND b.resource_generation=? AND b.id=json_extract(a.content,'$.binding')
               AND b.resource_generation=json_extract(a.content,'$.generation')
               AND json_extract(d.content,'$.source')=? AND json_extract(d.content,'$.objective')=o.id
               AND d.content=json_extract(a.content,'$.turn')
               AND w.state='closed' AND (w.failure_code IS NULL OR (? AND w.failure_code='archive_remove_pending'))
               AND w.lease_owner IS NULL AND w.lease_expires_at IS NULL
               AND w.closed_at=w.updated_at AND w.closed_at=a.created_at AND w.failure_detail=json_extract(a.content,'$.receipt')
               AND w.repo_identity=o.repo_identity AND w.worktree_identity=o.worktree_identity AND w.base_sha=o.base_sha
               AND w.repo_identity=json_extract(a.content,'$.repo') AND w.worktree_identity=json_extract(a.content,'$.tree')
               AND w.branch_name=json_extract(a.content,'$.branch') AND w.canonical_pr_number IS NULL
               AND w.worktree_path=? AND w.repo_root=? AND w.git_common_dir=? AND w.base_sha=? AND s.cwd=?
               AND NOT EXISTS(SELECT 1 FROM objective_bindings n WHERE n.domain=b.domain AND n.resource_kind=b.resource_kind
                 AND n.resource_id=b.resource_id AND n.resource_generation>b.resource_generation)
               AND NOT EXISTS(SELECT 1 FROM chat_turn_state n WHERE n.session_id=s.id AND n.rowid>t.rowid)
               AND NOT EXISTS(SELECT 1 FROM chat_run_controls n WHERE n.session_id=s.id AND n.rowid>r.rowid)
               AND NOT EXISTS(SELECT 1 FROM chat_session_cancel_intents c WHERE c.session_id=s.id AND (c.status='requested' OR COALESCE(c.settled_at,c.requested_at)>=t.started_at))
               AND NOT EXISTS(SELECT 1 FROM execution_workspaces n WHERE n.session_id=s.id AND n.state<>'closed')"
        ).bind(&row.id).bind(&p.objective_id).bind(self.session).bind(self.root)
         .bind(&self.run.run_instance_id).bind(current_process_instance()).bind(binding_digest).bind(&p.binding_id).bind(p.resource_generation)
         .bind(source).bind(allow_pending).bind(&row.worktree_path).bind(&row.repo_root).bind(&row.git_common_dir).bind(&row.base_sha).bind(self.source.to_str())
         .fetch_one(conn).await?;
        ensure!(
            !crate::agent::decide_chat_contract_with_intent(
                None,
                &receipt.instruction,
                crate::agent::TurnIntent {
                    structured_read_only: false
                },
            )
            .grants
            .explicit_read_only,
            "read-only turn"
        );
        Ok(receipt)
    }

    pub(crate) async fn if_closed(
        &self,
        db: &SqlitePool,
        container: impl FnOnce() -> Result<PathBuf>,
    ) -> Result<Option<PathBuf>> {
        let Some(row) = load_workspace(db, &self.permit.objective_id)
            .await?
            .filter(|row| row.state == "closed")
        else {
            return Ok(None);
        };
        let container = container()?.canonicalize()?;
        let _guard = ALLOCATION_LOCK.lock().await;
        let owner = current_process_instance();
        acquire_repo_allocation_lock(db, &row.repo_identity, &owner).await?;
        let result = self.restore(db, &row, &container, &owner).await;
        release_repo_allocation_lock(db, &row.repo_identity, &owner).await;
        result.map(Some)
    }

    async fn restore(
        &self,
        db: &SqlitePool,
        row: &WorkspaceRow,
        container: &Path,
        owner: &str,
    ) -> Result<PathBuf> {
        let mut receipt = self.authorize(&mut *db.acquire().await?, row, true).await?;
        let mut data: serde_json::Value = serde_json::from_str(&receipt.content)?;
        let seal: Seal = serde_json::from_value(data["seal"].clone())?;
        let root = Path::new(&row.repo_root);
        let path = Path::new(&row.worktree_path);
        let branch = format!("refs/heads/{}", row.branch_name);
        let head = &seal.head;
        validate_managed_path(path, container)?;
        let name = digest(
            "codefactory-objective-workspace-v1",
            &[&row.objective_id, &row.repo_identity],
        );
        let repo = digest("codefactory-workspace-repo-v1", &[&row.repo_identity]);
        ensure!(
            row.id == format!("workspace-{}", &name[..32])
                && row.branch_name == format!("codefactory/objective-{}", &name[..32])
                && path == container.join(&repo[..16]).join(&name[..24])
                && valid_commit_oid(head)
                && valid_commit_oid(&row.base_sha)
                && archive::git_directory(root)?.as_deref() == Some(Path::new(&row.git_common_dir))
                && PathBuf::from(git(self.source, &["rev-parse", "--show-toplevel"])?)
                    .canonicalize()?
                    == root
                && workspace_identity(root)?.0 == row.repo_identity,
            "archive repository changed"
        );
        git(root, &["merge-base", "--is-ancestor", &row.base_sha, head])?;
        let present = match fs::symlink_metadata(path) {
            Err(e) if e.kind() == ErrorKind::NotFound => false,
            other => {
                ensure!(other?.is_dir(), "occupied checkout path");
                true
            }
        };
        if receipt.pending && !present {
            // The pending marker outlived the directory. Do not retire any
            // leftover ref until we know we have the matching artifact.
            let package = package_path(container, &row.id, &receipt.detail)?;
            ensure!(
                tokio::task::spawn_blocking(move || artifact_digest(&package)).await??
                    == seal.fingerprint,
                "archive generation changed during close"
            );
            ensure!(
                self.authorize(&mut *db.acquire().await?, row, true).await? == receipt,
                "closure changed"
            );
            archive::finish_removed(db, row, receipt.closed_at, &receipt.content).await?;
            receipt.pending = false;
            ensure!(
                self.authorize(&mut *db.acquire().await?, row, false)
                    .await?
                    == receipt,
                "pending close changed"
            );
        }
        let original = receipt.pending && present;
        let same_ref = || {
            data["branch_file"].as_str().is_some_and(|expected| {
                archive::branch_file(Path::new(&row.git_common_dir), &branch).as_deref()
                    == Some(expected)
            })
        };
        let expected = if original {
            // Closing was committed but Git never retired the original checkout.
            // Adopt it in place under the same lease. Never unpack over later edits.
            ensure!(
                data.get("prepared").is_none()
                    && data.get("staging").is_none()
                    && same_ref()
                    && git(path, &["symbolic-ref", "HEAD"])? == branch,
                "original branch changed during close"
            );
            seal.execution.clone()
        } else if present {
            // Only our interrupted publication can finish here. Never rebuild,
            // clear or replace a directory after it has become visible.
            data["prepared"]
                .as_str()
                .context("occupied checkout path")?
                .to_owned()
        } else {
            ensure!(
                !worktree_is_registered(root, path)? && !branch_exists(root, &row.branch_name),
                "workspace name is in use"
            );
            let package = package_path(container, &row.id, &receipt.detail)?;
            let staged = Staged::reserve(row, &data)?;
            // Pin the directory before Git registers it. A retry can resume
            // private staging or activation without allocating another tree.
            acquire_repo_allocation_lock(db, &row.repo_identity, owner).await?;
            validate_managed_path(path, container)?;
            let expected =
                identity_at(&staged.path, path).map_err(|_| anyhow!("staged directory changed"))?;
            let mut tx = crate::storage::db::begin_write(db).await?;
            ensure!(
                self.authorize(&mut tx, row, false).await? == receipt,
                "changed closure"
            );
            ensure!(
                sqlx::query(
                    "UPDATE gate_events SET content=json_set(content,'$.prepared',?,'$.staging',?)
                WHERE id='workspace-close:'||? AND content=? AND created_at=?"
                )
                .bind(&expected)
                .bind(&staged.slot)
                .bind(&row.id)
                .bind(&receipt.content)
                .bind(receipt.closed_at)
                .execute(&mut *tx)
                .await?
                .rows_affected()
                    == 1,
                "lost restore reservation"
            );
            tx.commit().await?;
            data["staging"] = staged.slot.clone().into();
            data["prepared"] = expected.clone().into();
            let registered = self
                .authorize(&mut *db.acquire().await?, row, false)
                .await?;
            ensure!(
                registered.closed_at == receipt.closed_at
                    && serde_json::from_str::<serde_json::Value>(&registered.content)? == data,
                "private checkout reservation changed"
            );
            let staged = tokio::task::spawn_blocking({
                let row = row.clone();
                let seal = seal.clone();
                move || staged.populate(&row, &package, &seal)
            })
            .await??;
            acquire_repo_allocation_lock(db, &row.repo_identity, owner).await?;
            validate_managed_path(path, container)?;
            ensure!(
                self.authorize(&mut *db.acquire().await?, row, false)
                    .await?
                    == registered
                    && identity_at(&staged.path, path).ok().as_ref() == Some(&expected)
                    && matches!(fs::symlink_metadata(path),Err(ref e) if e.kind()==ErrorKind::NotFound)
                    && !branch_exists(root, &row.branch_name),
                "lost publication reservation"
            );
            staged.install(path)?;
            expected
        };
        ensure!(
            identity(path).ok().as_ref() == Some(&expected) && worktree_is_registered(root, path)?,
            "wrong restored directory"
        );
        verify_checkout(row, path, head)?;
        let latest = self
            .authorize(&mut *db.acquire().await?, row, original)
            .await?;
        let mut proof = data;
        if !original {
            proof["prepared"] = expected.clone().into();
        }
        ensure!(
            latest.closed_at == receipt.closed_at
                && serde_json::from_str::<serde_json::Value>(&latest.content)? == proof,
            "restore reservation changed"
        );
        if git2::Repository::open(path)?.head_detached()? {
            ensure!(!original, "original checkout detached");
            attach_ref(path, &branch, head)?;
        }
        ensure!(
            git(path, &["symbolic-ref", "HEAD"])? == branch
                && git(path, &["rev-parse", "HEAD"])? == *head,
            "unexpected restore branch"
        );
        let (repo_id, tree_id, actual) = workspace_identity(path)?;
        ensure!(
            repo_id == row.repo_identity
                && Some(&tree_id) == row.worktree_identity.as_ref()
                && &actual == head,
            "restored Git identity differs"
        );
        let mut tx = crate::storage::db::begin_write(db).await?;
        ensure!(
            self.authorize(&mut tx, row, original).await? == latest
                && identity(path).ok().as_ref() == Some(&expected)
                && (!original
                    || proof["branch_file"].as_str().is_some_and(|expected| {
                        archive::branch_file(Path::new(&row.git_common_dir), &branch).as_deref()
                            == Some(expected)
                    })),
            "lost restore ownership"
        );
        // Re-read the refs after waiting on SQLite. No subprocess under
        // the writer and no publication to a newly checked-out branch.
        {
            let repo = git2::Repository::open(path)?;
            let current = repo.head()?;
            ensure!(
                current.name() == Some(branch.as_str())
                    && current.target() == Some(git2::Oid::from_str(head)?),
                "HEAD moved before activation"
            );
        }
        let now = Utc::now().timestamp_millis();
        ensure!(sqlx::query("UPDATE execution_workspaces SET state='active',failure_code=NULL,
          failure_detail=NULL,closed_at=NULL,head_sha=?,lease_owner=?,lease_expires_at=?,updated_at=?
          WHERE id=? AND state='closed' AND closed_at=?")
            .bind(head).bind(owner).bind(now+120_000).bind(now).bind(&row.id).bind(latest.closed_at)
            .execute(&mut *tx).await?.rows_affected()==1,"restore not activated");
        ensure!(
            sqlx::query(
                "UPDATE objectives SET head_sha=?,updated_at=? WHERE id=? AND worktree_identity=?"
            )
            .bind(head)
            .bind(now)
            .bind(&row.objective_id)
            .bind(&tree_id)
            .execute(&mut *tx)
            .await?
            .rows_affected()
                == 1,
            "objective changed"
        );
        ensure!(
            sqlx::query(
                "UPDATE gate_events SET content=json_set(content,'$.execution',?)
            WHERE id='turn-directory:'||? AND session_id=? AND kind='turn_directory' AND content=?"
            )
            .bind(expected)
            .bind(self.root)
            .bind(self.session)
            .bind(&latest.turn)
            .execute(&mut *tx)
            .await?
            .rows_affected()
                == 1,
            "turn changed"
        );
        tx.commit().await?;
        Ok(path.to_owned())
    }
}

// Delivery discovery requires a named branch. Until the create-only ref
// update, check the actual common directory, admin identity and commit
// without treating a detached temporary checkout as a delivery target.
fn verify_checkout(row: &WorkspaceRow, path: &Path, head: &str) -> Result<()> {
    let gitdir = git2::Repository::open(path)?.path().canonicalize()?;
    let tree = format!(
        "gitdir-sha256:{:x}",
        Sha256::digest(gitdir.to_string_lossy().as_bytes())
    );
    ensure!(
        Some(&tree) == row.worktree_identity.as_ref()
            && archive::git_directory(path)?.as_deref() == Some(Path::new(&row.git_common_dir))
            && git(path, &["rev-parse", "HEAD"])? == head,
        "archive checkout changed"
    );
    Ok(())
}

#[cfg(test)]
// Exercise the Windows verbatim prefix even when this fixture runs on Unix.
// Only the child argument is synthetic. All filesystem checks use the real path.
pub(crate) fn archive_worktree_arg(path: &Path) -> String {
    #[cfg(not(windows))]
    let path = &PathBuf::from(format!(r"\\?\{}", path.display()));
    external_path_str(path).expect("worktree path must be valid UTF-8")
}

#[cfg(test)]
#[test]
fn dot045d_platform_git_child_uses_external_path() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().canonicalize().unwrap();
    let repo = git2::Repository::init(&path).unwrap();
    let author = git2::Signature::now("Test", "test@example.com").unwrap();
    let tree = repo
        .find_tree(repo.treebuilder(None).unwrap().write().unwrap())
        .unwrap();
    let head = repo
        .commit(Some("HEAD"), &author, &author, "base", &tree, &[])
        .unwrap();
    repo.set_head_detached(head).unwrap();
    // Exercise the same prefix conversion on non-Windows hosts.
    #[cfg(not(windows))]
    let path = PathBuf::from(format!(r"\\?\{}", path.display()));
    let branch = "refs/heads/codefactory/objective-test";
    attach_ref(&path, branch, &head.to_string()).unwrap();
    assert_eq!(repo.head().unwrap().name(), Some(branch));
    let common = repo.path().canonicalize().unwrap();
    assert!(archive::branch_file(&common, branch).is_some());
}

fn package_path(container: &Path, id: &str, receipt: &str) -> Result<PathBuf> {
    let root = container
        .parent()
        .context("missing parent")?
        .join("workspace-archive");
    let file = Path::new(
        receipt
            .strip_prefix("工作区归档： ")
            .context("no close receipt")?,
    );
    let day = file
        .parent()
        .and_then(Path::file_name)
        .and_then(|s| s.to_str())
        .context("missing day")?;
    chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d")?;
    let day = root.join(day);
    let ext = if cfg!(target_os = "macos") {
        "tar.gz"
    } else {
        "tar.zst"
    };
    let package = day.join(format!("{id}.{ext}"));
    ensure!(
        external_path_str(&package)? == file.to_str().context("bad path")?
            && fs::symlink_metadata(root)?.is_dir()
            && fs::symlink_metadata(day)?.is_dir()
            && fs::symlink_metadata(&package)?.is_file(),
        "invalid archive path"
    );
    Ok(package)
}

// Reserve the actual directory before creating Git's administrative entry.
// A crash after worktree add must not allocate the name a second time.
struct Staged {
    root: PathBuf,
    path: PathBuf,
    slot: String,
    fresh: Option<tempfile::TempDir>,
    registered: bool,
}

impl Staged {
    fn reserve(row: &WorkspaceRow, data: &serde_json::Value) -> Result<Self> {
        let target = Path::new(&row.worktree_path);
        let parent = target.parent().context("missing parent")?;
        let name = target.file_name().context("missing checkout name")?;
        let root = PathBuf::from(&row.repo_root);
        if let Some(slot) = data["staging"].as_str() {
            ensure!(
                slot.starts_with(".restore-")
                    && slot
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b)),
                "invalid staging name"
            );
            let dir = parent.join(slot);
            let path = dir.join(name);
            match fs::symlink_metadata(&path) {
                Err(e) if e.kind() == ErrorKind::NotFound => (),
                other => {
                    ensure!(
                        other?.is_dir()
                            && path.canonicalize()? == path
                            && data["prepared"].as_str().is_some_and(|expected| {
                                identity_at(&path, target).ok().as_deref() == Some(expected)
                            }),
                        "replaced private checkout"
                    );
                    return Ok(Self {
                        root,
                        path,
                        slot: slot.to_owned(),
                        fresh: None,
                        registered: false,
                    });
                }
            }
        }
        let scratch = tempfile::Builder::new()
            .prefix(".restore-")
            .tempdir_in(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(scratch.path(), fs::Permissions::from_mode(0o700))?;
        }
        let slot = scratch
            .path()
            .file_name()
            .unwrap()
            .to_str()
            .context("invalid restore slot")?
            .to_owned();
        let path = scratch.path().join(name);
        fs::create_dir(&path)?;
        Ok(Self {
            root,
            path,
            slot,
            fresh: Some(scratch),
            registered: false,
        })
    }

    fn populate(mut self, row: &WorkspaceRow, package: &Path, seal: &Seal) -> Result<Self> {
        // Never restore from the index or extract in place. Only the private
        // copy verified against the digest committed at close is an input.
        let scratch = archive::archive_tempdir(self.path.parent().context("invalid stage")?)?;
        let copy = scratch.path().join("snapshot");
        fs::copy(package, &copy)?;
        ensure!(
            artifact_digest(&copy)? == seal.fingerprint,
            "wrong archive generation"
        );
        let extract = || -> Result<tempfile::TempDir> {
            let files = archive::archive_tempdir(scratch.path())?;
            archive::run_tar(&["-x", "-f", &external_path_str(&copy)?], files.path())?;
            Ok(files)
        };
        let files = extract()?;
        let path = &self.path;
        if !worktree_is_registered(&self.root, path)? {
            ensure!(
                fs::read_dir(path)?.next().is_none(),
                "occupied private checkout"
            );
            git(
                &self.root,
                &[
                    "worktree",
                    "add",
                    "--no-checkout",
                    "--detach",
                    &external_path_str(path)?,
                    &seal.head,
                ],
            )?;
            self.registered = true;
        }
        verify_checkout(row, path, &seal.head)?;
        ensure!(
            git2::Repository::open(path)?.head_detached()?,
            "staged branch changed"
        );
        // Initialize a missing index without resurrecting deleted files.
        // A retry must not reset an existing index: it may hold the only
        // copy of a staged change, even with a matching working directory.
        let index = git2::Repository::open(path)?.path().join("index");
        match fs::symlink_metadata(&index) {
            Err(e) if e.kind() == ErrorKind::NotFound => {
                git(path, &["read-tree", &seal.head])?;
            }
            meta => {
                ensure!(meta?.is_file(), "invalid staging index");
                git(
                    path,
                    &["diff-index", "--cached", "--quiet", &seal.head, "--"],
                )?;
            }
        }
        for item in fs::read_dir(files.path())? {
            let item = item?;
            let dst = path.join(item.file_name());
            match fs::symlink_metadata(&dst) {
                Err(e) if e.kind() == ErrorKind::NotFound => fs::rename(item.path(), dst)?,
                Ok(_)
                    if self.fresh.is_none()
                        && !item
                            .file_name()
                            .to_string_lossy()
                            .eq_ignore_ascii_case(".git") => {}
                _ => bail!("unexpected archive entry"),
            }
        }
        if self.fresh.is_none() {
            // Interrupted staging may already contain some top-level entries.
            // Prove exact contents rather than overwriting or trusting them.
            // Leftover files from the first extraction may be read-only.
            drop(files);
            let comparison = extract()?;
            ensure!(
                archive::verify_archived_files(path, true, comparison.path())?,
                "partial restore changed"
            );
        }
        Ok(self)
    }

    fn install(mut self, path: &Path) -> Result<()> {
        git(
            &self.root,
            &[
                "worktree",
                "move",
                &external_path_str(&self.path)?,
                &external_path_str(path)?,
            ],
        )?;
        self.registered = false;
        if self.fresh.is_none() {
            if let Some(dir) = self.path.parent() {
                let _ = fs::remove_dir(dir);
            }
        }
        Ok(())
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if self.registered && self.fresh.is_some() && self.path.is_dir() {
            if let Ok(path) = external_path_str(&self.path) {
                let _ = git(&self.root, &["worktree", "remove", "--force", &path]);
            }
        }
    }
}

// Publish the ref and attach HEAD in a single Git transaction. Older Git
// versions that do not support symref-update must leave the receipt intact.
fn attach_ref(path: &Path, branch: &str, head: &str) -> Result<()> {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = Command::new("git")
        .no_window()
        .current_dir(external_path(path))
        .args(["update-ref", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let result =
        writeln!(child.stdin.take().unwrap(),
        "start\ncreate {branch} {head}\nsymref-update HEAD {branch} oid {head}\nprepare\ncommit");
    let out = child.wait_with_output()?;
    result?;
    ensure!(
        out.status.success(),
        "Git could not attach the verified checkout"
    );
    Ok(())
}
