// SPDX-License-Identifier: Apache-2.0
//! Archive-first cleanup for stale managed workspaces. Delivery reconciliation
//! is independent: the sweep never mutates a PR or a remote ref.

use super::*;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::process::Stdio;

const STALE_MS: i64 = 24 * 60 * 60 * 1000;
const RETENTION_DAYS: i64 = 30;

#[derive(Clone, FromRow)]
struct ArchiveCandidate {
    id: String,
    repo_identity: String,
    repo_root: String,
    git_common_dir: String,
    worktree_path: String,
    branch_name: String,
    canonical_pr_number: Option<i64>,
    removing: bool,
    worktree_identity: Option<String>,
    updated_at: i64,
}

fn build_in_use(path: &Path) -> Result<bool> {
    let entries = match fs::read_dir(path.join(".codefactory-cache")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        if crate::build_cache::is_in_use(
            &entry?.path(),
            crate::build_cache::now_unix(),
            crate::build_cache::IN_USE_STALE_AFTER,
        ) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn archive_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    anyhow::ensure!(
        fs::symlink_metadata(path)?.file_type().is_dir(),
        "archive path is not a real directory"
    );
    Ok(())
}

// Temporary tar inputs and restored worktrees must stay private even when
// the existing archive directory inherits a permissive Unix umask.
pub(super) fn archive_tempdir(parent: &Path) -> std::io::Result<tempfile::TempDir> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(parent)
    }
    #[cfg(not(unix))]
    tempfile::tempdir_in(parent)
}

fn is_workspace_artifact(name: &str) -> bool {
    // .tar.gz is a common extension. Only expire the managed macOS names
    // produced by allocate_or_attach, never arbitrary gzip archives.
    name.ends_with(".bundle")
        || name.ends_with(".tar.zst")
        || (cfg!(target_os = "macos")
            && name
                .strip_prefix("workspace-")
                .and_then(|s| s.strip_suffix(".tar.gz"))
                .is_some_and(|id| {
                    id.len() == 32
                        && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                }))
}

fn expire_archives(root: &Path, today: chrono::NaiveDate) -> Result<()> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let Some(day) = entry
            .file_name()
            .to_str()
            .and_then(|name| chrono::NaiveDate::parse_from_str(name, "%Y-%m-%d").ok())
        else {
            continue;
        };
        if entry.file_type()?.is_dir() && (today - day).num_days() >= RETENTION_DAYS {
            for artifact in fs::read_dir(entry.path())? {
                let artifact = artifact?;
                if artifact.file_type()?.is_file()
                    && artifact
                        .file_name()
                        .to_str()
                        .is_some_and(is_workspace_artifact)
                {
                    fs::remove_file(artifact.path())?;
                }
            }
            if fs::read_dir(entry.path())?.next().is_none() {
                fs::remove_dir(entry.path())?;
            }
        }
    }
    Ok(())
}

// Only inspect intermediate directories within the already validated root.
// A directory replaced by a link must not redirect a comparison elsewhere.
fn archive_entry_path(root: &Path, relative: &Path) -> Result<Option<PathBuf>> {
    let mut parent = root.to_owned();
    for part in relative.parent().context("missing archive parent")?.components() {
        anyhow::ensure!(matches!(part, Component::Normal(_)), "invalid archive parent");
        parent.push(part);
        match fs::symlink_metadata(&parent) {
            Ok(meta) => anyhow::ensure!(meta.is_dir(), "non-directory archive parent"),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(Some(root.join(relative)))
}

fn archive_files(path: &Path, has_git: bool, scratch: &Path) -> Result<Vec<PathBuf>> {
    anyhow::ensure!(fs::symlink_metadata(path)?.is_dir(), "workspace root changed");
    let mut list = Command::new("git").no_window();
    list.arg("-C").arg(external_path(path));
    if !has_git {
        let git_dir = scratch.join("git");
        git(
            scratch,
            &["init", "--bare", &external_path_str(&git_dir)?],
        )?;
        list.arg("--git-dir")
            .arg(external_path(&git_dir))
            .arg("--work-tree")
            .arg(external_path(path));
    }
    let output = list
        .args([
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ])
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "git file listing failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut entries = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for name in output
        .stdout
        .split(|b| *b == 0)
        .filter(|name| !name.is_empty())
    {
        // An unmerged index lists one physical file at multiple stages.
        // Preserve its exact path once in both the tar and the final inventory.
        if !seen.insert(name) {
            continue;
        }
        #[cfg(unix)]
        let relative =
            Path::new(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(name));
        #[cfg(not(unix))]
        let relative = Path::new(std::str::from_utf8(name)?);
        anyhow::ensure!(
            relative
                .components()
                .all(|p| matches!(p, Component::Normal(_))),
            "non-relative archive entry"
        );
        if relative == Path::new(".git") {
            continue;
        }
        let Some(full) = archive_entry_path(path, relative)? else { continue };
        match fs::symlink_metadata(&full) {
            Ok(meta) => {
                // A Git directory entry can be a submodule or a nested worktree;
                // platform tar must not traverse it without a separate inventory.
                anyhow::ensure!(
                    meta.is_file() || meta.file_type().is_symlink(),
                    "unsupported archive entry: {}",
                    full.display()
                );
                entries.push(relative.to_owned());
            }
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(entries)
}

// Compare the bytes we can actually restore. Status, size and timestamp
// alone cannot distinguish a second edit to an already-dirty file.
fn same_entry(source: &Path, restored: &Path) -> Result<bool> {
    use std::io::Read;
    let current = fs::symlink_metadata(source)?;
    let saved = fs::symlink_metadata(restored)?;
    if current.file_type().is_symlink() || saved.file_type().is_symlink() {
        return Ok(current.file_type().is_symlink()
            && saved.file_type().is_symlink()
            && fs::read_link(source)?.as_os_str() == fs::read_link(restored)?.as_os_str());
    }
    if !current.is_file() || !saved.is_file() || current.len() != saved.len() {
        return Ok(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Git tracks only owner execute. The extracting process can mask other bits.
        if (current.permissions().mode() ^ saved.permissions().mode()) & 0o100 != 0 {
            return Ok(false);
        }
    }
    let mut source_file = fs::File::open(source)?;
    let mut saved_file = fs::File::open(restored)?;
    let (mut left, mut right) = ([0u8; 16384], [0u8; 16384]);
    loop {
        let n = saved_file.read(&mut left)?;
        if n == 0 {
            let after = fs::symlink_metadata(source)?;
            return Ok(source_file.read(&mut right[..1])? == 0 && after.is_file()
                && after.len() == current.len() && after.modified()? == current.modified()?);
        }
        source_file.read_exact(&mut right[..n])?;
        if left[..n] != right[..n] {
            return Ok(false);
        }
    }
}

pub(super) fn verify_archived_files(path: &Path, has_git: bool, restored: &Path) -> Result<bool> {
    if !fs::symlink_metadata(path)?.is_dir() || !fs::symlink_metadata(restored)?.is_dir() {
        return Ok(false);
    }
    let mut saved = std::collections::HashSet::new();
    for entry in walkdir::WalkDir::new(restored).follow_links(false).min_depth(1) {
        let entry = entry?;
        if entry.file_type().is_dir() {
            continue;
        }
        let relative = entry.path().strip_prefix(restored)?;
        let Some(source) = archive_entry_path(path, relative)? else {
            return Ok(false);
        };
        if !same_entry(&source, entry.path())? {
            return Ok(false);
        }
        saved.insert(relative.to_owned());
    }
    // List last to catch new untracked files as well as changed ignore rules.
    let scratch = archive_tempdir(restored.parent().context("missing archive day")?)?;
    let current = archive_files(path, has_git, scratch.path())?;
    Ok(current.len() == saved.len() && current.iter().all(|entry| saved.remove(entry)))
}

/// Windows FlushFileBuffers requires a handle opened for writing, even
/// when all the bytes were written by a child process.
fn sync_artifact(path: &Path) -> Result<()> {
    OpenOptions::new()
        .write(true)
        .open(path)?
        .sync_all()
        .with_context(|| format!("sync workspace archive {}", path.display()))
}

pub(super) fn run_tar(args: &[&str], path: &Path) -> Result<()> {
    // Some tar implementations replace read-only entries, others fail.
    // Check the extraction boundary independently of the host tar's policy.
    #[cfg(test)]
    if args.first() == Some(&"-x") {
        assert!(fs::read_dir(path)?.next().is_none(), "extract into an empty directory");
    }
    let status = Command::new("tar")
        .no_window()
        .current_dir(path)
        .args(args)
        .stdout(Stdio::null())
        .status()
        .context("run workspace tar")?;
    anyhow::ensure!(status.success(), "workspace tar failed: {status}");
    Ok(())
}

pub(super) fn git_directory(path: &Path) -> Result<Option<PathBuf>> {
    match fs::symlink_metadata(path.join(".git")) {
        Ok(_) => {
            anyhow::ensure!(
                Path::new(&git(path, &["rev-parse", "--show-toplevel"])?).canonicalize()? == path,
                "Git worktree root does not match archive input"
            );
            Ok(Some(canonical_git_path(
                path,
                &git(path, &["rev-parse", "--git-common-dir"])?,
            )?))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[derive(PartialEq, Eq)]
struct ArchiveCheckout {
    common: PathBuf,
    head: String,
    reference: String,
}

// A detached or independently checked out HEAD may move without changing
// the managed branch. Compare the actual source across the archive job.
fn archive_checkout(candidate: &ArchiveCandidate, path: &Path) -> Result<Option<ArchiveCheckout>> {
    let common = match git_directory(path) {
        Ok(common) => common,
        Err(error) => {
            let marker = path.join(".git");
            if !fs::symlink_metadata(&marker)?.file_type().is_file()
                || Path::new(&candidate.git_common_dir).try_exists()?
            {
                return Err(error);
            }
            let content = fs::read_to_string(marker)?;
            let pointer = content
                .trim()
                .strip_prefix("gitdir: ")
                .context("invalid linked worktree marker")?;
            if path.join(pointer).try_exists()? {
                return Err(error);
            }
            None
        }
    };
    let Some(common) = common else { return Ok(None) };
    Ok(Some(ArchiveCheckout {
        common,
        head: git(path, &["rev-parse", "--verify", "HEAD"])?,
        reference: git(path, &["symbolic-ref", "--quiet", "HEAD"]).unwrap_or_else(|_| "HEAD".into()),
    }))
}

// A readable bundle can still contain the wrong revision if HEAD moved
// during creation and then moved back. Published commits need no bundle.
pub(super) fn verify_archived_head(path: &Path, head: &str, bundle: Option<&Path>) -> Result<()> {
    if let Some(bundle) = bundle {
        let refs = git(path, &["bundle", "list-heads", &external_path_str(bundle)?])?;
        if refs.lines().any(|line| line.split_whitespace().next() == Some(head)) {
            return Ok(());
        }
    }
    git(path, &["merge-base", "--is-ancestor", head, "refs/remotes/origin/main"])
        .context("archive does not contain the original checkout commit")?;
    Ok(())
}

fn archive_workspace(
    restored: &Path,
    candidate: &ArchiveCandidate,
    path: &Path,
    archive: &Path,
    day: &Path,
) -> Result<(String, Option<ArchiveCheckout>, String)> {
    anyhow::ensure!(
        !candidate.id.is_empty()
            && candidate
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "unsafe workspace archive id"
    );
    let scratch = archive_tempdir(day)?;
    let checkout = archive_checkout(candidate, path)?;
    let common = checkout.as_ref().map(|snapshot| &snapshot.common);
    let root = Path::new(&candidate.repo_root);
    if common
        .as_ref()
        .is_some_and(|directory| directory.starts_with(path))
    {
        let worktrees = git(path, &["worktree", "list", "--porcelain", "-z"])?;
        anyhow::ensure!(
            worktrees
                .split('\0')
                .filter(|field| field.starts_with("worktree "))
                .count()
                == 1,
            "workspace owns the Git object store for another checkout"
        );
    }
    let branch = format!("refs/heads/{}", candidate.branch_name);
    let repo = if common.is_some() {
        Some(path)
    } else if root.is_dir()
        && git_directory(root)?.as_deref() == Some(Path::new(&candidate.git_common_dir))
    {
        Some(root)
    } else {
        None
    };
    let mut bundle = None;
    if let Some(repo) = repo {
        let branch_exists = branch_exists(repo, &candidate.branch_name);
        let mut refs = Vec::new();
        if branch_exists {
            refs.push(branch.as_str());
        }
        let current_ref =
            git(repo, &["symbolic-ref", "--quiet", "HEAD"]).unwrap_or_else(|_| "HEAD".into());
        if common.is_some()
            && (!branch_exists
                || git(repo, &["rev-parse", "HEAD"])? != git(repo, &["rev-parse", &branch])?)
        {
            refs.push(current_ref.as_str());
        }
        if !refs.is_empty() {
            let mut range = vec!["rev-list", "--max-count=1"];
            range.extend(&refs);
            if git(repo, &["rev-parse", "--verify", "refs/remotes/origin/main"]).is_ok() {
                range.push("^refs/remotes/origin/main");
            }
            if !git(repo, &range)?.is_empty() {
                // Include ancestry so restoration can clone this bundle without
                // fetching prerequisites or requiring the source repository.
                let file = scratch.path().join("workspace.bundle");
                let name = external_path_str(&file)?;
                let mut args = vec!["bundle", "create", &name];
                args.extend(refs);
                git(repo, &args)?;
                git(repo, &["bundle", "verify", &name])?;
                sync_artifact(&file)?;
                bundle = Some(file);
            }
        }
    }

    if let Some(snapshot) = &checkout {
        verify_archived_head(path, &snapshot.head, bundle.as_deref())?;
    }

    // An empty scratch repository makes Git apply .gitignore rules even when
    // this directory has no Git metadata, without modifying the workspace.
    let list_path = scratch.path().join("files");
    let mut list_file = fs::File::create(&list_path)?;
    for relative in archive_files(path, common.is_some(), scratch.path())? {
        list_file.write_all(relative.as_os_str().as_encoded_bytes())?;
        list_file.write_all(&[0])?;
    }
    drop(list_file);
    // macOS bsdtar supports gzip in-process but shells out to an optional
    // zstd executable. Select the format up front, never retry a failed tar.
    let (compression, extension) = if cfg!(target_os = "macos") {
        ("-z", "tar.gz")
    } else {
        ("--zstd", "tar.zst")
    };
    let tar = scratch.path().join(format!("workspace.{extension}"));
    let tar_name = external_path_str(&tar)?;
    run_tar(
        &[
            "-c",
            compression,
            "-f",
            &tar_name,
            "--no-recursion",
            "--null",
            "-T",
            &external_path_str(&list_path)?,
        ],
        path,
    )?;
    run_tar(&["-t", "-f", &tar_name], path)?;
    // Only extract the private tar just created here, never a pre-existing
    // artifact or a path supplied by the archive index.
    run_tar(&["-x", "-f", &tar_name], restored)?;
    sync_artifact(&tar)?;

    let index_path = archive.join("index.jsonl");
    match fs::symlink_metadata(&index_path) {
        Ok(meta) => anyhow::ensure!(
            meta.file_type().is_file(),
            "archive index is not a regular file"
        ),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let mut index = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&index_path)?;
    let tar_path = day.join(format!("{}.{extension}", candidate.id));
    let bundle_path = day.join(format!("{}.bundle", candidate.id));
    // Hash the app-created bytes in private scratch, never trust a later file
    // at the day/name in the index as proof of which generation was closed.
    let fingerprint = reopen::artifact_digest(&tar)?;
    let mut bytes = fs::metadata(&tar)?.len();
    // A retry may replace its same-day artifacts, but cannot treat a
    // leftover bundle from an interrupted attempt as verified input.
    if let Some(bundle) = bundle {
        bytes += fs::metadata(&bundle)?.len();
        fs::rename(bundle, &bundle_path)?;
    } else {
        match fs::remove_file(&bundle_path) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    fs::rename(tar, &tar_path)?;
    #[cfg(unix)]
    fs::File::open(day)?.sync_all()?;
    let receipt = serde_json::json!({
        "workspace_id": candidate.id, "branch": candidate.branch_name,
        "pr_number": candidate.canonical_pr_number, "reason": "inactive_workspace_24h",
        "size_bytes": bytes, "path": tar_path.strip_prefix(archive)?.to_string_lossy(),
    });
    let receipt = format!("{receipt}\n");
    index.write_all(receipt.as_bytes())?;
    drop(index);
    sync_artifact(&index_path)?;
    #[cfg(unix)]
    fs::File::open(archive)?.sync_all()?;
    Ok((format!("工作区归档： {}", external_path_str(&tar_path)?), checkout, fingerprint))
}

// A parked PR has a scheduled observation, not an objective remediation.
// The delivery supervisor can still reclaim the original managed worktree.
async fn delivery_wait_guard(pool: &SqlitePool) -> Result<String> {
    let supported: bool = sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM pragma_table_info('objectives')
                    WHERE name IN ('delivery_run_id','decision_type','requires_user_action',
                                   'next_observation_at'))=4
         AND (SELECT COUNT(*) FROM pragma_table_info('delivery_runs')
              WHERE name IN ('id','objective_id','session_id','root_turn_id','task_id',
                             'repo_identity','worktree_identity','workspace_path','base_branch',
                             'head_branch','change_set_digest','expected_head_sha','status',
                             'next_action_authorized','canonical_pr_number'))=15",
    )
    .fetch_one(pool)
    .await?;
    if !supported {
        return Ok(String::new());
    }
    let has_conclusion: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('delivery_runs')
                       WHERE name='pr_observation_concluded_at')",
    )
    .fetch_one(pool)
    .await?;
    let recoverable = crate::agent::delivery_run::recovery_predicate(has_conclusion);
    Ok(format!(
        "OR (o.remediation_id IS NULL AND o.decision_type='waiting'
             AND o.requires_user_action=0 AND o.next_observation_at IS NOT NULL
             AND EXISTS (
                 SELECT 1 FROM delivery_runs d
                 WHERE d.id=o.delivery_run_id AND d.objective_id=o.id
                   AND d.session_id=o.session_id
                   AND d.canonical_pr_number IS NOT NULL
                   AND d.repo_identity=other.repo_identity
                   AND d.worktree_identity=other.worktree_identity
                   AND d.head_branch=other.branch_name AND {recoverable}
             ))"
    ))
}

// Only a still-open legacy turn with its own durable directory binding needs
// a resumable seal. A tar of the working files cannot preserve index-only edits.
async fn needs_seal(conn: &mut sqlx::SqliteConnection, id: &str) -> Result<bool> {
    let supported: bool = sqlx::query_scalar(
        "SELECT COUNT(*)=4 AND EXISTS(SELECT 1 FROM pragma_table_info('sessions') WHERE name='delivery_mode')
         FROM sqlite_master WHERE type='table' AND name IN ('sessions','objectives','chat_turn_state','gate_events')",
    ).fetch_one(&mut *conn).await?;
    if !supported {
        return Ok(false);
    }
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM execution_workspaces w
         JOIN sessions s ON s.id=w.session_id AND s.delivery_mode='legacy'
         JOIN objectives o ON o.id=w.objective_id AND o.session_id=s.id
         JOIN chat_turn_state t ON t.objective_id=o.id AND t.session_id=s.id
           AND t.root_turn_id=COALESCE(NULLIF(o.resume_cursor,''),o.root_turn_id)
         JOIN gate_events d ON d.session_id=s.id AND d.kind='turn_directory' AND d.id='turn-directory:'||t.root_turn_id
         WHERE w.id=? AND o.status IN ('active','waiting_system')
           AND t.completed_at IS NULL AND t.terminal_reason IS NULL AND t.visible_final_message_id IS NULL)",
    ).bind(id).fetch_one(conn).await?)
}

// A ref re-created at the same commit is not the ref we closed. No loose
// file proof (e.g. packed refs) means no resumable close or delayed deletion.
pub(super) fn branch_file(common: &Path, reference: &str) -> Option<String> {
    // Git names are slash-delimited even under a Windows verbatim path.
    // Reject aliases before PathBuf can collapse them into a valid ref.
    if !reference.starts_with("refs/heads/")
        || git2::Reference::normalize_name(reference, git2::ReferenceFormat::empty()).ok()?
            != reference
    {
        return None;
    }
    let mut path = common.to_owned();
    path.extend(reference.split('/'));
    if !fs::symlink_metadata(&path).ok()?.is_file() || path.canonicalize().ok()? != path {
        return None;
    }
    let file = cap_std::fs::File::open_ambient(path, cap_std::ambient_authority()).ok()?;
    let meta = file.metadata().ok()?;
    branch_generation(&meta, meta.created().ok())
}

#[cfg(test)]
#[test]
fn dot045d_ref_path_requires_a_canonical_git_branch() {
    let tmp = tempfile::tempdir().unwrap();
    let common = tmp.path().canonicalize().unwrap();
    let heads = common.join("refs").join("heads").join("codefactory");
    fs::create_dir_all(&heads).unwrap();
    let path = heads.join("objective-test");
    fs::write(&path, b"tip").unwrap();
    fs::write(common.join("HEAD"), b"tip").unwrap();
    assert!(branch_file(&common, "refs/heads/codefactory/objective-test").is_some());
    for reference in [
        "refs/heads//codefactory/objective-test",
        "refs/heads/codefactory/./objective-test",
        r"refs/heads/codefactory\objective-test",
        "refs/heads/codefactory/\0",
        "HEAD",
        path.to_str().unwrap(),
    ] {
        assert_eq!(branch_file(&common, reference), None, "{reference:?}");
    }
}

fn branch_generation(
    meta: &cap_std::fs::Metadata,
    created: Option<cap_std::time::SystemTime>,
) -> Option<String> {
    use cap_fs_ext::MetadataExt;
    let mut hash = Sha256::new();
    hash.update(meta.dev().to_le_bytes());
    hash.update(meta.ino().to_le_bytes());
    let nanos = |stamp: cap_std::time::SystemTime| {
        stamp
            .into_std()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|time| time.as_nanos().to_le_bytes())
    };
    match created {
        // Keep existing birth-time receipts byte-compatible.
        Some(stamp) => hash.update(nanos(stamp)?),
        // Unix filesystems without birth time still expose inode change
        // time. Domain-separate it from birth time and retain dev + inode.
        #[cfg(unix)]
        None if meta.ino() != 0 => {
            hash.update(b"unix-ctime-v1");
            hash.update(cap_std::fs::MetadataExt::ctime(meta).to_le_bytes());
            hash.update(cap_std::fs::MetadataExt::ctime_nsec(meta).to_le_bytes());
        }
        None => return None,
    }
    hash.update(nanos(meta.modified().ok()?)?);
    Some(format!("{:x}", hash.finalize()))
}

#[cfg(all(test, unix))]
#[test]
fn dot045d_platform_ref_generation_without_birthtime() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("ref");
    let replacement = tmp.path().join("other");
    let generation = || {
        let file = cap_std::fs::File::open_ambient(&path, cap_std::ambient_authority()).unwrap();
        branch_generation(&file.metadata().unwrap(), None).expect("Unix ref without birth time")
    };
    for name in [&path, &replacement] {
        fs::write(name, b"same tip").unwrap();
        fs::File::open(name)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
    }
    let old = generation();
    assert_eq!(generation(), old);
    fs::rename(&replacement, &path).unwrap();
    assert_ne!(
        generation(),
        old,
        "same name, contents and mtime must not transfer ownership"
    );
}

// Called only by the authorized resume while holding the repository lock.
// A cleanup sweep has no authority to retire a surviving branch on its own.
pub(super) async fn finish_removed(
    db: &SqlitePool,
    row: &WorkspaceRow,
    closed_at: i64,
    content: &str,
) -> Result<()> {
    let path = Path::new(&row.worktree_path);
    let root = Path::new(&row.repo_root);
    let common = Path::new(&row.git_common_dir);
    let proof: serde_json::Value = serde_json::from_str(content)?;
    let head = proof["seal"]["head"]
        .as_str()
        .context("missing archived tip")?;
    let reference = format!("refs/heads/{}", row.branch_name);
    anyhow::ensure!(
        matches!(fs::symlink_metadata(path), Err(e) if e.kind() == ErrorKind::NotFound)
            && git_directory(root)?.as_deref() == Some(common)
            && !worktree_is_registered(root, path)?
            && row.branch_name.starts_with("codefactory/objective-")
            && proof["branch"] == row.branch_name
            && valid_commit_oid(head),
        "archive removal identity changed"
    );
    {
        let repo = git2::Repository::open(root)?;
        let mut refs = repo.transaction()?;
        refs.lock_ref(&reference)?;
        match repo.find_reference(&reference) {
            Ok(branch) => {
                let expected = proof["branch_file"]
                    .as_str()
                    .context("unproven archived branch")?;
                let worktrees = git(root, &["worktree", "list", "--porcelain", "-z"])?;
                anyhow::ensure!(
                    branch.target() == Some(git2::Oid::from_str(head)?)
                        && branch_file(common, &reference).as_deref() == Some(expected)
                        && !worktrees
                            .split('\0')
                            .any(|s| s.strip_prefix("branch ") == Some(&reference)),
                    "archived branch is in use or was replaced"
                );
                refs.remove(&reference)?;
                refs.commit()?;
            }
            Err(e) if e.code() == git2::ErrorCode::NotFound => (),
            Err(e) => return Err(e.into()),
        };
    }
    let cleared = sqlx::query(
        "UPDATE execution_workspaces SET failure_code=NULL
         WHERE id=? AND state='closed' AND failure_code='archive_remove_pending'
           AND closed_at=? AND updated_at=closed_at AND EXISTS(
             SELECT 1 FROM gate_events a WHERE a.id='workspace-close:'||execution_workspaces.id
               AND a.kind='workspace_close' AND a.created_at=execution_workspaces.closed_at AND a.content=?)",
    ).bind(&row.id).bind(closed_at).bind(content).execute(db).await?;
    anyhow::ensure!(cleared.rows_affected() == 1, "archive closure changed");
    Ok(())
}

pub(super) async fn sweep(
    pool: &SqlitePool,
    container: &Path,
    process: &str,
) -> Result<CleanupPassOutcome> {
    let _guard = ALLOCATION_LOCK.lock().await;
    ensure_schema(pool).await?;
    let now = Utc::now();
    let container = container.canonicalize()?;
    let archive = container
        .parent()
        .context("workspace container has no parent")?
        .join("workspace-archive");
    archive_dir(&archive)?;
    expire_archives(&archive, now.date_naive())?;
    let day = archive.join(now.format("%Y-%m-%d").to_string());
    let has_sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('sessions','thin_session_state')").fetch_one(pool).await?;
    let has_reason: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('thin_session_state') WHERE name='reason')",
    )
    .fetch_one(pool)
    .await?;
    // M313: the late-wake fallback is not an authoritative session end.
    let live_state = if has_reason {
        "(t.state<>'ended' OR COALESCE(t.reason,'') LIKE '会话没有未结算的 objective；%')"
    } else {
        "t.state<>'ended'"
    };
    // Re-evaluate stopped ownership in every candidate/close query. A new
    // user turn may take over the workspace while its archive is being built.
    let owners = crate::agent::thin_state::stopped_owner_query(&mut *pool.acquire().await?).await?;
    let live_guard = match has_sessions {
        2 => format!("AND NOT EXISTS (SELECT 1 FROM execution_workspaces other JOIN sessions s ON s.id=other.session_id JOIN thin_session_state t ON t.session_id=s.id WHERE other.worktree_path=execution_workspaces.worktree_path
            AND ({live_state} OR EXISTS (SELECT 1 FROM ({owners}) stopped
                WHERE stopped.session_id=other.session_id AND stopped.objective_id=other.objective_id)))"),
        0 => String::new(),
        _ => "AND session_id IS NULL".into(),
    };
    // A legacy turn can be waiting for recovery without a thin projection.
    // Match the current remediation (including future wakes and expired claims)
    // on any owner of this directory. Old databases may predate recovery.
    let has_recovery: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='sessions')
            AND (SELECT COUNT(*) FROM pragma_table_info('objectives')
                 WHERE name IN ('id','session_id','status','remediation_id'))=4
            AND (SELECT COUNT(*) FROM pragma_table_info('objective_remediations')
                 WHERE name IN ('id','objective_id','status'))=3",
    )
    .fetch_one(pool)
    .await?;
    let recovery_guard = if has_recovery {
        // A transport probe reserves the recovery ID, but the supervisor only
        // creates its queued row once the connection is back. Match the same
        // durable wait as ObjectiveStore::reobserve_transport_probe_waits.
        let has_probe_fields: bool = sqlx::query_scalar(
            "SELECT COUNT(*)=2 FROM pragma_table_info('objectives')
             WHERE name IN ('failure_code','next_observation_at')",
        )
        .fetch_one(pool)
        .await?;
        let probe = if has_probe_fields {
            format!(
                "OR (r.id IS NULL AND o.remediation_id IS NOT NULL
                     AND o.next_observation_at IS NOT NULL AND o.failure_code='{}')",
                crate::agent::objective::PROVIDER_TRANSPORT_UNREACHABLE
            )
        } else {
            String::new()
        };
        let delivery = delivery_wait_guard(pool).await?;
        format!(
            "AND NOT EXISTS (
                SELECT 1 FROM execution_workspaces other
                JOIN sessions s ON s.id=other.session_id
                JOIN objectives o ON o.id=other.objective_id AND o.session_id=s.id
                LEFT JOIN objective_remediations r ON r.id=o.remediation_id
                WHERE other.worktree_path=execution_workspaces.worktree_path
                  AND o.status='waiting_system'
                  AND ((r.objective_id=o.id AND r.status IN ('queued','waiting','claimed'))
                       {probe} {delivery})
            )"
        )
    } else {
        String::new()
    };
    let removing = "state='closed' AND failure_code='archive_remove_pending'";
    let candidate_scope = format!("(state IN ('active','cleanup_pending','incident','delivering','allocating')
        OR ({removing} AND NOT EXISTS (
            SELECT 1 FROM execution_workspaces successor
            WHERE successor.worktree_path=execution_workspaces.worktree_path
              AND successor.id<>execution_workspaces.id AND successor.state<>'closed')))
        AND COALESCE(lease_expires_at,0)<=? {live_guard} {recovery_guard}
        AND NOT EXISTS (SELECT 1 FROM execution_workspaces other WHERE other.id<>execution_workspaces.id AND other.worktree_path=execution_workspaces.worktree_path AND other.state<>'closed' AND COALESCE(other.lease_expires_at,0)>?)");
    let cutoff = now.timestamp_millis() - STALE_MS;
    let pr_column = if sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='delivery_runs'",
    )
    .fetch_one(pool)
    .await?
        == 1
    {
        "COALESCE(canonical_pr_number, (SELECT r.canonical_pr_number FROM delivery_runs r WHERE r.objective_id=execution_workspaces.objective_id AND r.workspace_path=execution_workspaces.worktree_path AND r.head_branch=execution_workspaces.branch_name AND r.canonical_pr_number IS NOT NULL ORDER BY r.updated_at DESC, r.rowid DESC LIMIT 1))"
    } else {
        "canonical_pr_number"
    };
    let candidates: Vec<ArchiveCandidate> = sqlx::query_as(&format!("SELECT id, repo_identity, repo_root, git_common_dir, worktree_path, branch_name, {pr_column} AS canonical_pr_number, COALESCE(({removing}),0) AS removing, worktree_identity, updated_at FROM execution_workspaces WHERE {candidate_scope} ORDER BY updated_at, id"))
        .bind(now.timestamp_millis()).bind(now.timestamp_millis()).fetch_all(pool).await?;
    let mut outcome = CleanupPassOutcome {
        scanned: candidates.len(),
        ..Default::default()
    };
    let owner = format!("workspace-cleanup:{process}");
    for candidate in candidates {
        if let Err(error) =
            acquire_repo_allocation_lock(pool, &candidate.repo_identity, &owner).await
        {
            tracing::warn!(%error, id=%candidate.id, "workspace cleanup lock unavailable");
            outcome.preserved += 1;
            continue;
        }
        let result: Result<bool> = async {
            let eligible = || async {
                let check_at = Utc::now().timestamp_millis();
                let count: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM execution_workspaces WHERE id=? AND updated_at=? AND {candidate_scope}"))
                    .bind(&candidate.id).bind(candidate.updated_at).bind(check_at).bind(check_at).fetch_one(pool).await?;
                Ok::<_, anyhow::Error>(count == 1)
            };
            let path = Path::new(&candidate.worktree_path);
            validate_managed_path(path, &container)?;
            let root = Path::new(&candidate.repo_root);
            anyhow::ensure!(!root.starts_with(path) && !root.canonicalize().is_ok_and(|root| root.starts_with(path)), "workspace contains the source repository");
            if !eligible().await? { return Ok(false); }
            let close_sql = format!("UPDATE execution_workspaces
                SET state='closed', failure_code=?, failure_detail=COALESCE(?,failure_detail),
                    lease_owner=NULL, lease_expires_at=NULL, updated_at=?, closed_at=?
                WHERE id=? AND updated_at=? AND {candidate_scope}");
            let close = |receipt: Option<String>, pending: bool, now: i64| {
                sqlx::query(&close_sql)
                    .bind(pending.then_some("archive_remove_pending"))
                    .bind(receipt).bind(now).bind(now).bind(&candidate.id)
                    .bind(candidate.updated_at).bind(now).bind(now)
            };
            match fs::symlink_metadata(path) {
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    // A sealed close is a generation receipt. Only an admitted
                    // retry may finish it, without changing its original time.
                    if candidate.removing && sqlx::query_scalar::<_, bool>(
                        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='gate_events')"
                    ).fetch_one(pool).await? && sqlx::query_scalar::<_, bool>(
                        "SELECT EXISTS(SELECT 1 FROM gate_events
                         WHERE id='workspace-close:'||? AND kind='workspace_close' AND created_at=?)"
                    ).bind(&candidate.id).bind(candidate.updated_at).fetch_one(pool).await? {
                        return Ok(false);
                    }
                    let receipt = (!candidate.removing).then(|| "工作区目录已不存在。".into());
                    let closed = close(receipt, false, Utc::now().timestamp_millis()).execute(pool).await?;
                    Ok(closed.rows_affected() == 1)
                }
                Err(error) => return Err(error.into()),
                Ok(meta) => {
                    anyhow::ensure!(meta.file_type().is_dir(), "workspace path is not a directory");
                    if (!candidate.removing && candidate.updated_at > cutoff) || build_in_use(path)? {
                        return Ok(false);
                    }
                    if candidate.removing {
                        // A crash can leave a committed close with a directory on disk.
                        // Never treat a replacement at that path as the old checkout.
                        let (repo, tree, _) = workspace_identity(path)?;
                        if repo != candidate.repo_identity
                            || candidate.worktree_identity.as_deref() != Some(tree.as_str())
                            || git(path, &["symbolic-ref", "--short", "HEAD"])? != candidate.branch_name {
                            return Ok(false);
                        }
                    }
                    for entry in walkdir::WalkDir::new(path).follow_links(false).into_iter()
                        .filter_entry(|entry| entry.file_name() != ".git") {
                        let entry = entry?;
                        if entry.depth() != 0 && entry.file_type().is_dir() && entry.path().join(".git").try_exists()? {
                            bail!("workspace contains another Git checkout: {}", entry.path().display());
                        }
                    }
                    let root = Path::new(&candidate.repo_root);
                    let linked = root.is_dir() && git_directory(root)?.as_deref() == Some(Path::new(&candidate.git_common_dir));
                    let common = git_directory(path);
                    let registered_repo = common.as_ref().ok().and_then(|dir| dir.as_deref());
                    let branch_ref = format!("refs/heads/{}", candidate.branch_name);
                    let verified_tip = || -> Result<Option<String>> {
                        if linked && candidate.branch_name.starts_with("codefactory/objective-")
                            && matches!(&common, Ok(dir) if dir.as_deref().is_none_or(|dir| dir == Path::new(&candidate.git_common_dir)))
                            && branch_exists(root, &candidate.branch_name)
                        {
                            Ok(Some(git(root, &["rev-parse", "--verify", &branch_ref])?))
                        } else {
                            Ok(None)
                        }
                    };
                    let original_tip = verified_tip()?;
                    // Avoid rewriting the archive on every sweep while a
                    // resumable close lacks either index or ref evidence.
                    let ref_generation = || branch_file(Path::new(&candidate.git_common_dir), &branch_ref);
                    let original_generation = original_tip.as_ref()
                        .filter(|_| candidate.canonical_pr_number.is_none())
                        .and_then(|_| ref_generation());
                    let clean_index = || git(path, &["diff-index", "--cached", "--quiet", "HEAD", "--"]).is_ok();
                    if registered_repo.is_some()
                        && (!clean_index() || (candidate.canonical_pr_number.is_none() && original_generation.is_none()))
                        && needs_seal(&mut *pool.acquire().await?, &candidate.id).await? {
                        return Ok(false);
                    }
                    archive_dir(&day)?;
                    let restored = archive_tempdir(&day)?;
                    let restore_path = restored.path().to_owned();
                    let archive_candidate = candidate.clone();
                    let archive_path = path.to_owned();
                    let archive_root = archive.clone();
                    let archive_day = day.clone();
                    let (receipt, archived_checkout, fingerprint) = tokio::task::spawn_blocking(move || {
                        archive_workspace(&restore_path, &archive_candidate, &archive_path, &archive_root, &archive_day)
                    }).await??;
                    // Recheck after the index is durable. Keep the slow reads
                    // off the async executor and before final lease admission.
                    let compare_path = path.to_owned();
                    let restore_path = restored.path().to_owned();
                    let has_git = registered_repo.is_some();
                    if !tokio::task::spawn_blocking(move || {
                        verify_archived_files(&compare_path, has_git, &restore_path)
                    }).await?? {
                        return Ok(false);
                    }
                    // A large bundle can outlive the repository lease. Reacquire
                    // it before considering any destructive operation.
                    acquire_repo_allocation_lock(pool, &candidate.repo_identity, &owner).await?;
                    if !eligible().await? || build_in_use(path)? { return Ok(false); }
                    validate_managed_path(path, &container)?;
                    anyhow::ensure!(verified_tip()? == original_tip, "managed branch moved during archiving");
                    if archived_checkout.as_ref().map(|snapshot| snapshot.common.as_path()) != registered_repo
                        || archive_checkout(&candidate, path)? != archived_checkout
                    {
                        return Ok(false);
                    }
                    let registered = linked && registered_repo == Some(Path::new(&candidate.git_common_dir))
                        && worktree_is_registered(root, path)?;
                    // Recovery does not take the allocation lock. Commit the guarded
                    // close first. Keep the archive receipt across interruption and
                    // never hold SQLite's writer while Git removes a large checkout.
                    let index_intact = !registered || clean_index();
                    let seal = if registered && candidate.canonical_pr_number.is_none() && index_intact {
                        archived_checkout.as_ref().filter(|c| c.reference == branch_ref
                            && original_tip.as_deref() == Some(&c.head))
                            .and_then(|c| reopen::Seal::for_checkout(path, &c.head, fingerprint))
                    } else { None };
                    let generation = original_generation.filter(|expected| {
                        seal.is_some() && ref_generation().as_ref() == Some(expected)
                    });
                    let closed_at = Utc::now().timestamp_millis();
                    let mut tx = crate::storage::db::begin_write(pool).await?;
                    if close(Some(receipt), true, closed_at).execute(&mut *tx).await?.rows_affected() != 1 {
                        tx.rollback().await?;
                        return Ok(false);
                    }
                    let unfinished = needs_seal(&mut tx, &candidate.id).await?;
                    if unfinished && !index_intact {
                        tx.rollback().await?;
                        return Ok(false);
                    }
                    // PR recovery is owned by delivery_wait_guard. An obsolete
                    // chat projection must not keep a revoked delivery alive.
                    let sealed_generation = if unfinished && candidate.canonical_pr_number.is_none() {
                        let (Some(seal), Some(generation)) = (seal, generation) else {
                            tx.rollback().await?;
                            return Ok(false);
                        };
                        seal.record(&mut tx, &candidate.id, closed_at).await?;
                        let recorded = sqlx::query(
                            "UPDATE gate_events SET content=json_set(content,'$.branch_file',?)
                             WHERE id='workspace-close:'||? AND kind='workspace_close' AND created_at=?
                               AND json_extract(content,'$.seal')=json(?)"
                        ).bind(&generation).bind(&candidate.id).bind(closed_at)
                            .bind(serde_json::to_string(&seal)?).execute(&mut *tx).await?;
                        anyhow::ensure!(recorded.rows_affected() == 1, "missing resumable workspace seal");
                        Some(generation)
                    } else { None };
                    tx.commit().await?;
                    if registered {
                        git(root, &["worktree", "remove", "--force", &external_path_str(path)?])?;
                    } else {
                        fs::remove_dir_all(path)?;
                    }
                    anyhow::ensure!(!path.try_exists()?, "workspace directory remains after deletion");
                    let retire_branch = || -> Result<()> {
                        if let Some(tip) = original_tip {
                            let worktrees = git(root, &["worktree", "list", "--porcelain", "-z"])?;
                            if !worktrees.split('\0').any(|field| field.strip_prefix("branch ") == Some(branch_ref.as_str()))
                                && verified_tip()?.as_ref() == Some(&tip)
                            {
                                if let Some(expected) = &sealed_generation {
                                    anyhow::ensure!(ref_generation().as_ref() == Some(expected),
                                        "archived branch was replaced");
                                }
                                git(root, &["branch", "-D", "--", &candidate.branch_name])?;
                            }
                        }
                        Ok(())
                    };
                    if let Err(error) = retire_branch() {
                        if sealed_generation.is_some() { return Err(error); }
                        tracing::warn!(%error, id=%candidate.id, "checkout closed but branch cleanup failed");
                    }
                    if sealed_generation.is_some() && branch_exists(root, &candidate.branch_name) { return Ok(false); }
                    let cleared = sqlx::query("UPDATE execution_workspaces SET failure_code=NULL
                                 WHERE id=? AND closed_at=? AND state='closed'
                                   AND failure_code='archive_remove_pending'")
                        .bind(&candidate.id).bind(closed_at).execute(pool).await?;
                    anyhow::ensure!(sealed_generation.is_none() || cleared.rows_affected() == 1, "archive removal still pending");
                    Ok(true)
                }
            }
        }.await;
        release_repo_allocation_lock(pool, &candidate.repo_identity, &owner).await;
        match result {
            Ok(true) => outcome.closed += 1,
            Ok(false) => outcome.preserved += 1,
            Err(error) => {
                tracing::warn!(id=%candidate.id, error=%format_args!("{error:#}"), "workspace archive cleanup could not complete");
                #[cfg(test)]
                eprintln!(
                    "workspace archive cleanup failed ({}): {error:#}",
                    candidate.id
                );
                outcome.preserved += 1;
            }
        }
    }
    Ok(outcome)
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn m309e_macos_expires_only_workspace_archives_after_thirty_days() {
    let archive = tempfile::tempdir().unwrap();
    let date = chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    let day = archive.path().join(date.to_string());
    fs::create_dir(&day).unwrap();
    let id = "workspace-0123456789abcdef0123456789abcdef";
    let owned = ["tar.zst", "tar.gz", "bundle"].map(|suffix| day.join(format!("{id}.{suffix}")));
    let unrelated = day.join("notes.tar.gz");
    let link = day.join("workspace-0123456789abcdef0123456789abcdee.tar.gz");
    std::os::unix::fs::symlink(&unrelated, &link).unwrap();
    for file in owned.iter().chain([&unrelated]) {
        fs::write(file, "keep").unwrap();
    }
    expire_archives(archive.path(), date + chrono::Days::new(29)).unwrap();
    assert!(owned.iter().all(|path| path.exists()));
    expire_archives(archive.path(), date + chrono::Days::new(30)).unwrap();
    assert!(owned.iter().all(|path| !path.exists()));
    assert!(link.is_symlink());
    assert_eq!(fs::read(&unrelated).unwrap(), b"keep");
}

#[cfg(all(test, unix))]
#[test]
fn m309e_archive_git_mode_ignores_group_umask_but_compares_the_owner_bit() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("file");
    let restored = temp.path().join("restored");
    for path in [&file, &restored] {
        fs::write(path, b"same bytes").unwrap();
    }
    fs::set_permissions(&file, fs::Permissions::from_mode(0o750)).unwrap();
    fs::set_permissions(&restored, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(same_entry(&file, &restored).unwrap());
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(!same_entry(&file, &restored).unwrap());
}

#[cfg(all(test, unix))]
#[test]
fn m309e_archive_parent_must_not_redirect_to_another_directory() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("checkout");
    let other = temp.path().join("other");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&other).unwrap();
    std::os::unix::fs::symlink(&other, root.join("parent")).unwrap();
    assert!(archive_entry_path(&root, Path::new("parent/file")).is_err());
    assert!(archive_entry_path(&root, Path::new("missing/file")).unwrap().is_none());
}

#[cfg(all(test, windows))]
#[test]
fn m309e_windows_readonly_restored_copy_is_removed_with_its_tempdir() {
    let day = tempfile::tempdir().unwrap();
    let restored = archive_tempdir(day.path()).unwrap();
    let extracted = restored.path().join("readonly.txt");
    fs::write(day.path().join("readonly.txt"), b"original").unwrap();
    let tar = external_path_str(&day.path().join("sample.tar.zst")).unwrap();
    run_tar(&["-c", "--zstd", "-f", &tar, "readonly.txt"], day.path()).unwrap();
    run_tar(&["-x", "-f", &tar], restored.path()).unwrap();
    // Force the edge case even on Windows tar builds which omit the attribute.
    let mut permissions = fs::metadata(&extracted).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&extracted, permissions).unwrap();
    assert!(fs::metadata(&extracted).unwrap().permissions().readonly());
    let path = restored.path().to_owned();
    drop(restored);
    assert!(!path.try_exists().unwrap());
    assert_eq!(fs::read(day.path().join("readonly.txt")).unwrap(), b"original");
}
