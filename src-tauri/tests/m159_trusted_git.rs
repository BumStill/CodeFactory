// SPDX-License-Identifier: Apache-2.0
//! Synthetic Git fixtures for M159.
#[path = "../src/util/no_window.rs"]
pub mod no_window;
mod util { pub use crate::no_window; }
#[path = "../src/agent/trusted_git.rs"]
mod trusted_git;
use std::{path::Path, process::Command};

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git").current_dir(root).args(args).output().unwrap();
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap().trim().into()
}
fn shell(root: &Path) -> std::path::PathBuf {
    if cfg!(windows) {
        let exec_path = std::path::PathBuf::from(git(root, &["--exec-path"]));
        exec_path.ancestors().map(|base| base.join("bin/bash.exe"))
            .find(|candidate| candidate.is_file())
            .expect("Git for Windows installation must supply Git Bash")
    } else { std::path::PathBuf::from("sh") }
}
fn fixture() -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!("cf-m159-{}-{:?}-{}", std::process::id(), std::thread::current().id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    std::fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q"]);
    git(&root, &["config", "user.name", "Synthetic"]);
    git(&root, &["config", "user.email", "synthetic@example.invalid"]);
    // Compare exact snapshot bytes without inheriting the runner's EOL conversion.
    git(&root, &["config", "core.autocrlf", "false"]);
    std::fs::write(root.join("tracked.txt"), "original").unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-qm", "synthetic base"]);
    root
}
#[test]
fn m320_merge_conflict_keeps_snapshot_and_allows_resolution() {
    m320_conflict(false);
}

#[test]
fn m320_rebase_conflict_keeps_snapshot_and_allows_resolution() {
    m320_conflict(true);
}

fn m320_conflict(rebase: bool) {
    let root = fixture();
    git(&root, &["branch", "other"]);
    std::fs::write(root.join("tracked.txt"), "main\n").unwrap();
    git(&root, &["commit", "-qam", "main edit"]);
    let main = git(&root, &["rev-parse", "HEAD"]);
    git(&root, &["checkout", "-q", "other"]);
    std::fs::write(root.join("tracked.txt"), "other\n").unwrap();
    git(&root, &["commit", "-qam", "other edit"]);
    let operation = if rebase { "rebase" } else { "merge" };
    let output = Command::new("git").current_dir(&root).args([operation, &main]).output().unwrap();
    assert!(!output.status.success());
    let stages = git(&root, &["ls-files", "-u"]);
    assert_eq!(stages.lines().count(), 3);
    let stages_raw = Command::new("git").current_dir(&root).args(["ls-files", "-u", "-z"]).output().unwrap();
    assert!(stages_raw.status.success());
    let index = root.join(".git/index");
    let original_index = std::fs::read(&index).unwrap();
    std::fs::write(root.join(".gitignore"), "ignored.txt\n").unwrap();
    std::fs::write(root.join("ignored.txt"), "must not enter snapshot").unwrap();
    let markers = std::fs::read_to_string(root.join("tracked.txt")).unwrap();
    let add = "git add -- tracked.txt";
    assert!(trusted_git::local_rewrite(&root, add));
    let before = trusted_git::backup(&root, add).expect("conflicted index must not block backup");
    assert_eq!(git(&root, &["show", &format!("{before}:tracked.txt")]), markers.trim());
    let saved_stages = Command::new("git").current_dir(&root).args(["show", &format!("{before}^3:ls-files-u")]).output().unwrap();
    assert!(saved_stages.status.success());
    assert_eq!(saved_stages.stdout, stages_raw.stdout);
    assert_eq!(git(&root, &["ls-tree", "--name-only", &before]), ".gitignore\ntracked.txt");
    assert_eq!(std::fs::read(&index).unwrap(), original_index);
    assert_eq!(git(&root, &["ls-files", "-u"]), stages);
    std::fs::write(root.join("tracked.txt"), "resolved\n").unwrap();
    let resolved = trusted_git::backup(&root, add).expect("backup before staging the resolution");
    assert_eq!(git(&root, &["show", &format!("{resolved}:tracked.txt")]), "resolved");
    assert_eq!(git(&root, &["ls-files", "-u"]), stages);
    git(&root, &["add", "--", "tracked.txt"]);
    let finish = if rebase { "git rebase --continue" } else { "git commit --no-edit" };
    assert!(trusted_git::local_rewrite(&root, finish));
    trusted_git::backup(&root, finish).expect("backup before completing the resolution");
    let args = if rebase { ["rebase", "--continue"] } else { ["commit", "--no-edit"] };
    let output = Command::new("git").current_dir(&root).env("GIT_EDITOR", "true").args(args).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(git(&root, &["show", "HEAD:tracked.txt"]), "resolved");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn m159_r1_four_incident_shapes_and_backup_restore() {
    for shape in 0..4 {
        let root = fixture();
        let base = git(&root, &["rev-parse", "HEAD"]);
        std::fs::write(root.join("tracked.txt"), "unpublished commit").unwrap();
        git(&root, &["commit", "-qam", "synthetic unpublished"]);
        let head = git(&root, &["rev-parse", "HEAD"]);
        std::fs::write(root.join("tracked.txt"), "staged content").unwrap();
        git(&root, &["add", "."]);
        std::fs::write(root.join("tracked.txt"), "unstaged content").unwrap();
        std::fs::write(root.join("generated.txt"), "untracked content").unwrap();
        let command = match shape {
            0 | 3 => format!("git reset --hard {base}"),
            1 => "git restore --staged tracked.txt && git clean -fq generated.txt".into(),
            _ => "git checkout -- . && rm -rf generated.txt".into(),
        };
        assert!(trusted_git::local_rewrite(&root, &command), "{command}");
        let backup = trusted_git::backup(&root, &command).expect("backup must precede allow");
        assert!(backup.starts_with("refs/codefactory/backup/"));
        assert_eq!(git(&root, &["show", &format!("{backup}:tracked.txt")]), "unstaged content");
        assert_eq!(git(&root, &["show", &format!("{backup}:generated.txt")]), "untracked content");
        assert_eq!(git(&root, &["show", &format!("{backup}^2:tracked.txt")]), "staged content");
        assert_eq!(git(&root, &["rev-parse", &format!("{backup}^1")]), head);
        assert_eq!(git(&root, &["show", ":tracked.txt"]), "staged content");
        assert_eq!(std::fs::read_to_string(root.join("tracked.txt")).unwrap(), "unstaged content");
        let output = Command::new(shell(&root)).args(["-c", &command]).current_dir(&root).output().unwrap();
        assert!(output.status.success(), "{command}: {}", String::from_utf8_lossy(&output.stderr));
        assert_eq!(git(&root, &["show", &format!("{backup}:generated.txt")]), "untracked content");
        std::fs::remove_dir_all(root).unwrap();
    }
}
#[test]
fn m166_r1_compound_stash_fetch_merge_and_literal_cwd() {
    let root = fixture();
    let command = format!("cd \"{}\"; git stash push -m prefill; git fetch --prune origin main; git merge origin/main --no-edit; git stash pop; git status --porcelain | head", root.display());
    assert!(trusted_git::local_rewrite(&root, &command), "{command}");
    let reference = trusted_git::backup(&root, &command).expect("compound command needs durable backup");
    assert_eq!(git(&root, &["show", &format!("{reference}:tracked.txt")]), "original");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn m166_r3_registered_worktree_remove_snapshots_and_foreign_fences() {
    let root = fixture();
    let target = root.with_extension("owned-worktree");
    git(&root, &["worktree", "add", "-qb", "synthetic-owned", target.to_str().unwrap()]);
    let branch = git(&root, &["branch", "--show-current"]);
    std::fs::write(target.join("tracked.txt"), "owned dirty data").unwrap();
    let command = format!("S=\"{}\"; A=\"{}\"; git -C \"$S\" worktree remove --force \"$A\"; git -C \"$S\" checkout {branch}", root.display(), target.display());
    let roots = vec![root.clone(), target.clone()];
    assert!(trusted_git::registered_rewrite(&roots, &root, &command));
    assert!(!trusted_git::registered_rewrite(&[root.clone()], &root, &command));
    let foreign = fixture();
    for replacement in [&foreign, &root] {
        let escaped = command.replace(&format!("A=\"{}\"", target.display()), &format!("A=\"{}\"", replacement.display()));
        assert!(!trusted_git::registered_rewrite(&roots, &root, &escaped));
    }
    assert!(!trusted_git::registered_rewrite(&roots, &root, &format!("{command}; git push --force origin main")));
    let references = trusted_git::backup_registered(&roots, &root, &command).unwrap();
    let reference = references.split(',').find(|r| git(&root, &["show", &format!("{r}:tracked.txt")]) == "owned dirty data").unwrap();
    let output = Command::new(shell(&root)).args(["-c", &command]).current_dir(&root).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert!(!target.exists());
    assert_eq!(git(&root, &["show", &format!("{reference}:tracked.txt")]), "owned dirty data");
    std::fs::remove_dir_all(root).unwrap();
    std::fs::remove_dir_all(foreign).unwrap();
}

#[test]
fn m166_r2_unknown_expansion_and_compound_escapes_require_approval() {
    let root = fixture();
    for command in [
        "S=$HOME; git -C \"$S\" stash push",
        "S=$(pwd); git -C \"$S\" stash push",
        "git -C \"$UNKNOWN\" stash pop",
        "git stash push; git push --force origin main",
        "git stash push | cd ../other; git stash pop",
        "git stash push; git -C ../other status",
        "git stash push; git diff --output=../outside",
        "git stash push > ../outside",
        "GIT_DIR=elsewhere; git stash push",
    ] {
        assert!(!trusted_git::local_rewrite(&root, command), "{command}");
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn m159_r2_escapes_remote_unknown_syntax_require_approval() {
    let root = fixture();
    for command in ["git reset --hard HEAD && rm -rf ../other", "git -C ../other reset --hard HEAD", "git checkout -- ../other", "git clean -ffdx", "git reset --hard HEAD; gh auth token", "git push --force", "git push origin :main", "git push --delete origin main", "git reset --hard $(echo HEAD)", "GIT_DIR=/tmp/git git reset --hard HEAD", "git clean -f /tmp/file", "git clean -f :(top)../other", "git reset --hard HEAD && git push origin main", "git checkout main -- ../other/tracked.txt"] {
        // M177 R2 supersedes the bare in-workspace `git checkout main` case:
        // local branch movement inside the session workspace is allowed. The
        // escaping variant above keeps M159's original intent.
        assert!(!trusted_git::local_rewrite(&root, command), "{command}");
    }
    assert!(trusted_git::local_rewrite(&root, "git reset --hard HEAD; echo x"), "M207: ordinary echo must keep its standalone trusted decision");
    #[cfg(unix)] {
        std::os::unix::fs::symlink(std::env::temp_dir(), root.join("escape")).unwrap();
        assert!(!trusted_git::local_rewrite(&root, "git checkout -- escape/file"));
        assert!(!trusted_git::local_rewrite(&root, "git clean -f escape/file"));
    }
    assert!(trusted_git::sensitive("git push --force-with-lease origin main"));
    assert!(trusted_git::sensitive("git push origin :main"));
    assert!(trusted_git::sensitive("git push origin +HEAD:main"));
    std::fs::remove_dir_all(root).unwrap();
}
