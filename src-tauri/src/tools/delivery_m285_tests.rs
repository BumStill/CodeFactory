// SPDX-License-Identifier: Apache-2.0
//! M285 regression tests colocated with the private delivery modules.

use super::delivery_m285_policy::{
    effective_delivery_ceiling, existing_pr_merge_refusal, preserve_existing_pr_content,
};
use crate::config::settings::DeliveryCeiling;

#[test]
fn effective_ceiling_is_the_lower_authorized_and_requested_value() {
    assert_eq!(
        effective_delivery_ceiling(
            DeliveryCeiling::ThroughRelease,
            Some(DeliveryCeiling::PrOnly)
        ),
        DeliveryCeiling::PrOnly
    );
    assert_eq!(
        effective_delivery_ceiling(
            DeliveryCeiling::PrOnly,
            Some(DeliveryCeiling::ThroughRelease)
        ),
        DeliveryCeiling::PrOnly
    );
}
#[test]
fn draft_and_removed_arm_are_readable_revocations() {
    let draft =
        existing_pr_merge_refusal(true, true, false, DeliveryCeiling::ThroughMerge).unwrap();
    assert!(draft.contains("草稿") && draft.contains("未打 merge-queue: armed"));
    let removed =
        existing_pr_merge_refusal(false, true, false, DeliveryCeiling::ThroughMerge).unwrap();
    assert!(removed.contains("摘掉") && removed.contains("明确授权"));
}
#[test]
fn recovery_preserves_remote_title_body_and_requirement_table() {
    let body = "Summary\n\nR | 是否完成 | 证据\nR1 | 是 | synthetic";
    let (title, kept) = preserve_existing_pr_content("fix: maintainer title", body);
    assert_eq!(title, "fix: maintainer title");
    assert_eq!(kept, body);
}

#[cfg(test)]
mod integration {
    use super::DeliveryCeiling;
    use serde_json::json;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn fake_gh(state: &std::path::Path) -> String {
        format!(
            r#"#!/bin/sh
set -eu
BASE="{s}"; A="$BASE.armed"; D="$BASE.draft"; H="$BASE.hold"; B="$BASE.blocked"; BH="$BASE.blocked-head"; L="$BASE.log"
[ -f "$A" ] || echo false > "$A"; [ -f "$D" ] || echo false > "$D"; [ -f "$H" ] || echo false > "$H"; [ -f "$B" ] || echo false > "$B"; [ -f "$BH" ] || echo none > "$BH"
ARMED=$(cat "$A"); DRAFT=$(cat "$D"); HOLD=$(cat "$H"); BLOCKED=$(cat "$B"); BLOCKED_HEAD=$(cat "$BH")
if [ -f "$BASE.fail_list_once" ] && [ "$1 $2" = "pr list" ] && [ ! -f "$BASE.failed_once" ]; then touch "$BASE.failed_once"; exit 2; fi
case "$1 $2" in
 "pr list") echo "$@" >> "$L"; LABELS='[]'; [ "$ARMED" = true ] && LABELS='[{{"name":"merge-queue: armed"}}]'; [ "$BLOCKED" = true ] && LABELS='[{{"name":"merge-queue: blocked"}}]'; [ "$HOLD" = true ] && LABELS='[{{"name":"merge-queue: hold"}}]'; COMMENTS='[]'; [ "$BLOCKED_HEAD" != none ] && COMMENTS='[{{"body":"<!-- merge-queue:blocked head='"$BLOCKED_HEAD"' at=2026-11-27T00:00:00Z -->"}}]'; echo "[{{\"number\":101,\"url\":\"https://forge.invalid/pr/101\",\"title\":\"fix: remote\",\"body\":\"R | 是否完成 | 证据\",\"state\":\"OPEN\",\"headRefOid\":\"$BLOCKED_HEAD\",\"isDraft\":$DRAFT,\"labels\":$LABELS,\"comments\":$COMMENTS}}]";;
 "pr view") echo "$@" >> "$L"
 if echo "$@" | grep -q statusCheckRollup; then
   HEAD_SHA=$(git rev-parse HEAD)
   printf '{{"number":101,"url":"https://forge.invalid/pr/101","state":"MERGED","headRefName":"feature","baseRefName":"main","headRefOid":"%s","isCrossRepository":false,"isDraft":false,"labels":[],"statusCheckRollup":[{{"status":"COMPLETED","conclusion":"SUCCESS"}}]}}\n' "$HEAD_SHA"
 elif echo "$@" | grep -q labels; then [ "$ARMED" = true ] && LABELS='[{{"name":"merge-queue: armed"}}]' || LABELS='[]'; echo "{{\"labels\":$LABELS}}"; elif echo "$@" | grep -q number,url; then echo '{{"number":101,"url":"https://forge.invalid/pr/101","baseRefName":"main"}}'; else echo '{{"state":"MERGED","statusCheckRollup":[{{"status":"COMPLETED","conclusion":"SUCCESS"}}]}}'; fi;;
 "pr edit") echo "$@" >> "$L"; echo "$@" | grep -q -- --add-label && echo true > "$A" || :; echo "$@" | grep -q -- --remove-label && echo false > "$B" || :;;
 "pr ready") echo "$@" >> "$L";;
 "pr create") echo "$@" >> "$L";;
 "workflow run") echo "$@" >> "$L";;
 *) echo "unexpected $*" >&2; exit 3;;
esac
"#,
            s = state.display()
        )
    }

    fn fake_gh_windows(state_path: &std::path::Path) -> String {
        let base = state_path.display().to_string().replace('\\', "\\\\");
        let script = r#"@echo off
setlocal EnableDelayedExpansion
set "BASE=__BASE__"
set "A=!BASE!.armed"
set "D=!BASE!.draft"
set "H=!BASE!.hold"
set "L=!BASE!.log"
if not exist "!A!" echo false>"!A!"
if not exist "!D!" echo false>"!D!"
if not exist "!H!" echo false>"!H!"
set /p ARMED=<"!A!"
set /p DRAFT=<"!D!"
set /p HOLD=<"!H!"
if exist "!BASE!.fail_list_once" if "%1 %2"=="pr list" if not exist "!BASE!.failed_once" (type nul>"!BASE!.failed_once" & exit /b 2)
if "%1 %2"=="pr list" (
  echo %*>>"!L!"
  if "!HOLD!"=="true" (
    echo [{"number":101,"url":"https://forge.invalid/pr/101","title":"fix: remote","body":"R table","state":"OPEN","headRefOid":"unused","isDraft":!DRAFT!,"labels":[{"name":"merge-queue: hold"}]}]
    exit /b 0
  )
  if "!ARMED!"=="true" (
    echo [{"number":101,"url":"https://forge.invalid/pr/101","title":"fix: remote","body":"R table","state":"OPEN","headRefOid":"unused","isDraft":!DRAFT!,"labels":[{"name":"merge-queue: armed"}]}]
    exit /b 0
  )
  echo [{"number":101,"url":"https://forge.invalid/pr/101","title":"fix: remote","body":"R table","state":"OPEN","headRefOid":"unused","isDraft":!DRAFT!,"labels":[]}]
  exit /b 0
)
if "%1 %2"=="pr view" (
  echo %*>>"!L!"
  echo %*| findstr /C:"statusCheckRollup" >nul
  if not errorlevel 1 (
    for /f %%i in ('git rev-parse HEAD') do set "HEAD_SHA=%%i"
    echo {"number":101,"url":"https://forge.invalid/pr/101","state":"MERGED","headRefName":"feature","baseRefName":"main","headRefOid":"!HEAD_SHA!","isCrossRepository":false,"isDraft":false,"labels":[],"statusCheckRollup":[{"status":"COMPLETED","conclusion":"SUCCESS"}]}
    exit /b 0
  )
  echo %*| findstr /C:"labels" >nul && (set "LABELS=[]" & if "!ARMED!"=="true" set "LABELS=[{""name"":""merge-queue: armed""}]" & echo {"labels":!LABELS!} & exit /b 0)
  echo %*| findstr /C:"number,url" >nul && (echo {"number":101,"url":"https://forge.invalid/pr/101","baseRefName":"main"} & exit /b 0)
  echo {"state":"MERGED","statusCheckRollup":[{"status":"COMPLETED","conclusion":"SUCCESS"}]}
  exit /b 0
)
if "%1 %2"=="pr edit" (
  echo %*>>"!L!"
  echo %*| findstr /C:"--add-label" >nul && echo true>"!A!"
  exit /b 0
)
if "%1 %2"=="pr ready" (echo %*>>"!L!" & exit /b 0)
if "%1 %2"=="pr create" (echo %*>>"!L!" & exit /b 0)
if "%1 %2"=="workflow run" (echo %*>>"!L!" & exit /b 0)
exit /b 3
"#.replace("__BASE__", &base);
        script
    }

    async fn setup() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        sqlx::SqlitePool,
        std::path::PathBuf,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let git =
            |cwd: &std::path::Path, args: &[&str]| crate::agent::delivery::git(cwd, args).unwrap();
        for a in [
            vec!["init"],
            vec!["config", "user.name", "Synthetic"],
            vec!["config", "user.email", "synthetic@example.invalid"],
        ] {
            git(dir.path(), &a);
        }
        fs::write(dir.path().join("README.md"), "x").unwrap();
        for a in [vec!["add", "."], vec!["commit", "-m", "init"]] {
            git(dir.path(), &a);
        }
        git(bare.path(), &["init", "--bare"]);
        git(
            dir.path(),
            &["remote", "add", "origin", bare.path().to_str().unwrap()],
        );
        let head = git(dir.path(), &["rev-parse", "HEAD"]);
        git(
            dir.path(),
            &["update-ref", "refs/remotes/origin/main", head.trim()],
        );
        git(dir.path(), &["checkout", "-b", "feature"]);
        fs::write(dir.path().join(".git/info/exclude"), "gh\ngh.cmd\ngh-state*\n").unwrap();
        fs::write(dir.path().join("file.txt"), "changed").unwrap();
        let state = dir.path().join("gh-state");
        let gh = if cfg!(windows) {
            dir.path().join("gh.cmd")
        } else {
            dir.path().join("gh")
        };
        fs::write(
            &gh,
            if cfg!(windows) {
                fake_gh_windows(&state)
            } else {
                fake_gh(&state)
            },
        )
        .unwrap();
        #[cfg(unix)]
        {
            let mut p = fs::metadata(&gh).unwrap().permissions();
            p.set_mode(0o755);
            fs::set_permissions(&gh, p).unwrap();
        }
        crate::agent::delivery::register_test_gh(dir.path(), gh);
        // Install the same policy epochs and stop fences used by the host.
        // The previous four-column session fixture could not detect revocation.
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql(
            "INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode)
                VALUES ('s','test','/synthetic','model',1,1,'thin');
             UPDATE sessions SET delivery_authorized=1 WHERE id='s';
             INSERT INTO task_runs(id,session_id,title,description,status,cwd,created_at,objective_id)
                VALUES ('task','s','test','test','running','/synthetic','1','objective');",
        )
        .execute(&db)
        .await
        .unwrap();
        let epoch: i64 = sqlx::query_scalar("SELECT delivery_auth_epoch FROM sessions WHERE id='s'")
            .fetch_one(&db).await.unwrap();
        assert!(epoch > 0);
        (dir, bare, db, state)
    }
    fn context(dir: &std::path::Path, db: sqlx::SqlitePool) -> crate::tools::ExecCtx {
        let mut c = crate::tools::ExecCtx::new(dir.to_path_buf(), Some(db));
        c.session_id = Some("s".into());
        c.task_id = Some("task".into());
        let mut s = crate::config::settings::Settings::default();
        s.delivery_ceiling = DeliveryCeiling::ThroughMerge;
        c.settings = Some(s);
        c
    }

    #[tokio::test]
    async fn query_failure_downgrades_to_pr_only_and_never_arms() {
        let (d, _b, db, state) = setup().await;
        fs::write(state.with_extension("fail_list_once"), "1").unwrap();
        let o = crate::tools::dispatch(
            "deliver_changes",
            json!({"title":"fix: t","body":"b","ceiling":"through_merge"}),
            &context(d.path(), db),
        )
        .await
        .unwrap();
        assert_eq!(
            o.status,
            crate::tools::ToolExecutionStatus::Done,
            "{}",
            o.content
        );
        let v: serde_json::Value = serde_json::from_str(&o.content).unwrap();
        assert_eq!(v["effective_ceiling"], "pr_only");
        assert!(!fs::read_to_string(state.with_extension("log"))
            .unwrap_or_default()
            .contains("--add-label"));
    }
    #[tokio::test]
    async fn draft_snapshot_blocks_delivery_without_persisting_a_revocation() {
        let (d, _b, db, state) = setup().await;
        fs::write(state.with_extension("draft"), "true").unwrap();
        sqlx::query("INSERT INTO thin_delivery_refs VALUES('s','feature',101,'ThroughMerge')")
            .execute(&db)
            .await
            .unwrap();
        let a = crate::tools::dispatch(
            "deliver_changes",
            json!({"title":"fix: t","body":"b","ceiling":"through_merge"}),
            &context(d.path(), db.clone()),
        )
        .await
        .unwrap();
        assert!(a.is_error && a.content.contains("草稿"), "{}", a.content);
        let b = crate::tools::dispatch(
            "deliver_changes",
            json!({"title":"fix: t","body":"b","ceiling":"through_merge"}),
            &context(d.path(), db.clone()),
        )
        .await
        .unwrap();
        assert!(b.is_error && b.content.contains("草稿"), "{}", b.content);
        let log = fs::read_to_string(state.with_extension("log")).unwrap();
        assert!(!log.contains("--add-label") && !log.contains("pr ready"));
        assert!(!b.content.contains("已撤回"), "{}", b.content);
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT delivery_authorized FROM sessions WHERE id='s'")
                .fetch_one(&db)
                .await
                .unwrap(),
            1,
            "a draft snapshot is not evidence of a human converting the PR to draft"
        );
    }
    #[tokio::test]
    async fn remote_title_and_body_are_preserved_without_rewrite() {
        let (d, _b, db, state) = setup().await;
        let o = crate::tools::dispatch(
            "deliver_changes",
            json!({"title":"fix: local","body":"local","ceiling":"through_ci_green"}),
            &context(d.path(), db),
        )
        .await
        .unwrap();
        assert!(!o.is_error, "{}", o.content);
        let l = fs::read_to_string(state.with_extension("log")).unwrap_or_default();
        assert!(!l.contains("--title") && !l.contains("--body"), "{l}");
    }
    #[test]
    fn windows_fake_gh_emits_valid_literal_label_json() {
        let script = fake_gh_windows(std::path::Path::new("C:\\synthetic\\gh-state"));
        assert!(script.contains(r#""labels":[{"name":"merge-queue: hold"}]"#));
        assert!(script.contains(r#""labels":[{"name":"merge-queue: armed"}]"#));
        assert!(!script.contains(r#""labels":[{""name"""#));
    }

    #[tokio::test]
    async fn merge_hold_blocks_ready_arm_and_existing_pr_rewrite() {
        let (d, _b, db, state) = setup().await;
        fs::write(state.with_extension("hold"), "true").unwrap();
        let output = crate::tools::dispatch(
            "deliver_changes",
            json!({"title":"fix: must stay remote","body":"must stay remote","ceiling":"through_merge","update_pr_body":"replace"}),
            &context(d.path(), db),
        )
        .await
        .unwrap();
        assert!(output.is_error, "{}", output.content);
        assert!(output.content.contains("合并阻断由人工/编排方解除"), "{}", output.content);
        let log = fs::read_to_string(state.with_extension("log")).unwrap_or_default();
        assert!(log.contains("pr list"), "the real existing-PR probe must run: {log}");
        assert!(!log.lines().any(|line| line.starts_with("pr ready")), "hold must block ready: {log}");
        assert!(!log.contains("--add-label"), "hold must block armed: {log}");
        assert!(!log.contains("--title") && !log.contains("--body"), "hold must preserve title/body: {log}");
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn stale_blocked_head_pushes_clears_then_rearms() {
        let (d, _b, db, state) = setup().await;
        fs::write(state.with_extension("blocked"), "true").unwrap();
        fs::write(state.with_extension("blocked-head"), "old-head").unwrap();
        let output = crate::tools::dispatch(
            "deliver_changes",
            json!({"title":"fix: stale blocked","body":"R | 是否完成 | 证据","ceiling":"through_merge"}),
            &context(d.path(), db),
        )
        .await
        .unwrap();
        assert!(!output.is_error, "{}", output.content);
        let log = fs::read_to_string(state.with_extension("log")).unwrap_or_default();
        let clear = log.find("--remove-label merge-queue: blocked").expect("stale blocked label must clear");
        let arm = log.find("--add-label merge-queue: armed").expect("new head must re-arm");
        assert!(clear < arm, "stale blocked must clear before re-arm: {log}");
        assert_eq!(fs::read_to_string(state.with_extension("blocked")).unwrap().trim(), "false");
        let remote = crate::agent::delivery::git(d.path(), &["ls-remote", "--heads", "origin", "refs/heads/feature"]).unwrap();
        assert!(!remote.trim().is_empty(), "fixed head must be pushed");
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn current_blocked_head_stays_queue_owned() {
        let (d, _b, db, state) = setup().await;
        let head = crate::agent::delivery::git(d.path(), &["rev-parse", "HEAD"]).unwrap();
        fs::write(state.with_extension("blocked"), "true").unwrap();
        fs::write(state.with_extension("blocked-head"), head.trim()).unwrap();
        fs::remove_file(d.path().join("file.txt")).unwrap();
        let output = crate::tools::dispatch(
            "deliver_changes",
            json!({"title":"fix: current blocked","body":"R | 是否完成 | 证据","ceiling":"through_merge"}),
            &context(d.path(), db),
        )
        .await
        .unwrap();
        assert!(output.is_error, "current blocked head must not be made mergeable: {}", output.content);
        let log = fs::read_to_string(state.with_extension("log")).unwrap_or_default();
        assert!(!log.contains("--remove-label merge-queue: blocked"), "{log}");
        assert!(!log.contains("--add-label merge-queue: armed"), "{log}");
    }

    #[tokio::test]
    async fn authorized_not_revoked_arms_normally() {
        let (d, _b, db, state) = setup().await;
        let o = crate::tools::dispatch(
            "deliver_changes",
            json!({"title":"fix: t","body":"b","ceiling":"through_merge"}),
            &context(d.path(), db),
        )
        .await
        .unwrap();
        assert_eq!(
            o.status,
            crate::tools::ToolExecutionStatus::Done,
            "{}",
            o.content
        );
        assert!(fs::read_to_string(state.with_extension("log"))
            .unwrap_or_default()
            .contains("--add-label"));
    }
}
