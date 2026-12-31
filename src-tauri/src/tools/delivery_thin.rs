// SPDX-License-Identifier: Apache-2.0
//! Thin delivery. Only the exact PR may be observed after local polling ends.
use serde_json::{json, Value};
use std::path::Path;
use crate::agent::delivery;
use crate::agent::delivery::ReleaseUrgency;
use super::{ExecCtx, ToolOutput};
use crate::config::settings::DeliveryCeiling;

trait Commands {
    fn git(&mut self, args: &[&str]) -> Result<String, String>;
    fn gh(&mut self, args: &[&str]) -> Result<String, String>;
    fn stage(&mut self, excludes: &[String]) -> Result<Vec<String>, String>;
    /// CF-STAGE1-P1: the repository PR-body contract. Applied after the local
    /// commit and before the first push, so a body CI would reject is never
    /// pushed. Default passthrough keeps synthetic forges in memory.
    fn precheck_governance(&mut self) -> Result<(Vec<String>, u64), String> {
        Ok((Vec::new(), 0))
    }
    fn staged_title(&mut self, title: String) -> String { title }
    fn reconcile_body(&mut self, _title: &str, body: &str, urgency: Option<ReleaseUrgency>) -> Result<String, String> {
        Ok(delivery::append_release_urgency(body.to_string(), urgency))
    }
}

struct Local<'a>(&'a Path);
impl Commands for Local<'_> {
    fn git(&mut self, args: &[&str]) -> Result<String, String> { delivery::git(self.0, args) }
    fn gh(&mut self, args: &[&str]) -> Result<String, String> {
        crate::util::github_cli::admit("thin_delivery", true)?;
        delivery::bounded_delivery_output(delivery::dev_command_in("gh", self.0).current_dir(self.0).args(args))
    }
    fn staged_title(&mut self, title: String) -> String {
        let base = base_revision(self);
        let Ok(tree) = self.git(&["write-tree"]) else { return title };
        delivery::tree_delivery_title(self.0, &base, &tree, &title)
    }
    fn stage(&mut self, excludes: &[String]) -> Result<Vec<String>, String> { delivery::stage_scoped(self.0, excludes) }
    fn precheck_governance(&mut self) -> Result<(Vec<String>, u64), String> {
        delivery::precheck_thin_governance(self.0)
    }
    fn reconcile_body(&mut self, title: &str, body: &str, urgency: Option<ReleaseUrgency>) -> Result<String, String> {
        delivery::prepare_thin_pr_body(self.0, title, body, urgency)
    }
}

#[derive(Default)]
struct Log { gh_calls: usize, steps: Vec<Value>, branch: String, pr_number: Option<u64> }
impl Log {
    fn gh(&mut self, commands: &mut impl Commands, args: &[&str]) -> Result<String, String> {
        self.gh_calls += 1;
        commands.gh(args)
    }
    fn step(&mut self, step: &str, result: &str) { self.steps.push(json!({"step":step,"result":result})); }
}

/// M132: a title that only restates the branch says nothing about the change.
/// The field defect was `fix: codefactory/objective-<hex>` reaching `main` and the
/// release notes because nothing refused it.
fn echoes_branch(title: &str, branch: &str) -> bool {
    let claim = title
        .split_once(':')
        .map_or(title.trim(), |(_, rest)| rest.trim());
    let branch = branch.trim();
    let claim_lower = claim.to_ascii_lowercase();
    claim.is_empty()
        || (!branch.is_empty() && (claim == branch || claim.contains(branch)))
        || claim.contains("codefactory/objective")
        || claim_lower.starts_with("objective ")
        || claim_lower.starts_with("objective-")
}

/// A Conventional Commit subject split into its kind, the markers that follow it
/// (`(scope)` and `!`) and the description the title talks about.
fn split_subject(title: &str) -> Option<(&str, &str, &str)> {
    let (head, description) = title.trim().split_once(':')?;
    let description = description.trim();
    if description.is_empty() {
        return None;
    }
    let head = head.trim();
    let kind_end = head.find(['(', '!']).unwrap_or(head.len());
    let kind = &head[..kind_end];
    matches!(
        kind,
        "feat" | "fix" | "chore" | "docs" | "refactor" | "test" | "ci" | "build" | "perf" | "style"
    )
    .then_some((kind, &head[kind_end..], description))
}

/// Conventional Commit subjects are what this repository releases from; a title
/// without one gives the squash subject and the release note nothing to work with.
fn conventional_subject(title: &str) -> bool {
    split_subject(title).is_some()
}

fn usable_title(title: &str, branch: &str) -> bool {
    let title = title.trim();
    let claim = title
        .split_once(':')
        .map_or(title, |(_, rest)| rest.trim());
    conventional_subject(title)
        && !echoes_branch(title, branch)
        && !delivery::is_managed_objective_placeholder_title(claim)
}

/// The branch's own commits, newest first — the fallback description of the work.
fn recent_subjects(commands: &mut impl Commands) -> Vec<String> {
    // Both title fallback and feature intent require branch-owned history.
    // Skip merge messages, not their non-main ancestors. Never borrow HEAD's
    // unrestricted history when the two tips have no known common base.
    let upstream = default_branch(commands);
    if !matches!(commands.git(&["merge-base", &upstream, "HEAD"]), Ok(base) if !base.trim().is_empty()) {
        return Vec::new();
    }
    commands
        .git(&["log", "--format=%s", "--no-merges", &format!("{upstream}..HEAD"), "--"])
        .map(|log| {
            log.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// M171 — the type a PR title carries decides whether the batch ships at all:
/// release cadence only starts a version from `feat`/`fix`. Taking it from the
/// newest commit let a repair whose last commit was `test:` reach main as a test
/// change (#854, #858, #828), so the type now comes from the whole change.
/// The revision the branch forked from: a branch-scoped range, never `main`'s own
/// history — a `feat:` commit on main must not turn this branch's repair into one.
fn default_branch(commands: &mut impl Commands) -> String {
    commands
        .git(&["symbolic-ref", "--quiet", "--short", "refs/remotes/origin/HEAD"])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .and_then(|s| s.rsplit('/').next().map(|b| format!("origin/{b}")))
        .unwrap_or_else(|| "origin/main".to_string())
}

fn base_revision(commands: &mut impl Commands) -> String {
    let default_branch = default_branch(commands);
    commands
        .git(&["merge-base", &default_branch, "HEAD"])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or(default_branch)
}

/// Everything this delivery changes: committed on the branch, staged, unstaged,
/// and untracked. Only the union can say what the PR really is.
fn changed_files(commands: &mut impl Commands) -> Vec<String> {
    let base = base_revision(commands);
    let mut files: Vec<String> = commands
        .git(&["diff", "--name-only", &base])
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    if let Ok(untracked) = commands.git(&["ls-files", "--others", "--exclude-standard"]) {
        files.extend(
            untracked
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned),
        );
    }
    files.sort();
    files.dedup();
    files
}

fn is_doc_path(path: &str) -> bool {
    let path = path.trim_start_matches("./");
    path.starts_with("docs/") || path.ends_with(".md")
}

/// Product code is anything a person can observe except the test suite and the
/// docs — configuration, scripts and manifests included, so the conservative
/// answer for them is `fix`, not a prefix that never releases.
fn is_test_path(path: &str) -> bool {
    let path = path.trim_start_matches("./");
    path.starts_with("tests/") || path.starts_with("test/") || path.contains("/tests/")
        || delivery::is_vitest_path(path)
}

/// An explicit `feat:`/`feat(scope):` declaration — in the branch's own commits
/// or in the diff itself (a spec written by this delivery) — is the only signal
/// that a change adds capability rather than repairing one.
fn declares_feature(commands: &mut impl Commands, subjects: &[String]) -> bool {
    if subjects
        .iter()
        .any(|subject| split_subject(subject).is_some_and(|(kind, _, _)| kind == "feat"))
    {
        return true;
    }
    let base = base_revision(commands);
    commands
        .git(&["diff", "--unified=0", &base, "--", "docs/specs/"])
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.strip_prefix('+'))
        .any(|line| split_subject(line).is_some_and(|(kind, _, _)| kind == "feat"))
}

fn derived_kind(commands: &mut impl Commands, subjects: &[String], fallback: &str) -> String {
    let files = changed_files(commands);
    if files.iter().any(|path| !is_doc_path(path) && !is_test_path(path)) {
        return if declares_feature(commands, subjects) { "feat" } else { "fix" }.to_string();
    }
    if files.is_empty() {
        return fallback.to_string();
    }
    if files.iter().all(|path| is_doc_path(path)) { "docs" } else { "test" }.to_string()
}

/// Keep the description and the `(scope)`/`!` markers; replace only a type that
/// the actual change contradicts.
fn retype(title: &str, kind: &str) -> String {
    match split_subject(title) {
        Some((current, markers, description)) if current != kind => {
            format!("{kind}{markers}: {description}")
        }
        _ => title.trim().to_string(),
    }
}

/// An already-open PR may carry a title a human already corrected; never lose it.
fn open_pr_title(commands: &mut impl Commands, branch: &str) -> Option<String> {
    let listed = commands
        .gh(&["pr", "list", "--head", branch, "--state", "open", "--json", "number,title,state"])
        .ok()?;
    let prs: Vec<Value> = serde_json::from_str(&listed).ok()?;
    prs.iter()
        .find(|pr| pr["state"] == "OPEN")
        .and_then(|pr| pr["title"].as_str())
        .map(str::to_owned)
}

/// Resolve the PR title before anything is committed or pushed: the model's own
/// title, then this branch's first meaningful commit subject, then a title a
/// human already fixed on the open PR. The description comes from that source,
/// the type from what the whole delivery actually changes. Nothing usable means no
/// delivery at all.
fn resolve_title(commands: &mut impl Commands, commit_title: Option<&str>, branch: &str) -> Result<String, String> {
    let subjects = recent_subjects(commands);
    let chosen = commit_title
        .map(str::trim)
        .filter(|title| usable_title(title, branch))
        .map(str::to_owned)
        .or_else(|| subjects.iter().find(|s| usable_title(s, branch)).cloned())
        .or_else(|| open_pr_title(commands, branch).filter(|title| usable_title(title, branch)));
    let Some(chosen) = chosen else {
        return Err(format!(
            "deliver_changes 缺少可用的 PR 标题：调用没有给 title，分支 {branch} 上也没有能用作标题的提交说明。\
请用 title 传一句描述本次改动的 Conventional Commit 标题（如 fix: 修复标题回落成分支名），\
本次未提交、未推送任何内容。"
        ));
    };
    // M171: the newest commit may be `test:` while the change is a repair.
    let kind = derived_kind(commands, &subjects, split_subject(&chosen).map(|(kind, _, _)| kind).unwrap_or("fix"));
    Ok(retype(&chosen, &kind))
}

#[cfg(test)]
fn run(commands: &mut impl Commands, args: &Value, ceiling: DeliveryCeiling, excludes: &[String], log: &mut Log) -> Result<Value, String> {
    run_guarded(commands, args, args["title"].as_str(), ceiling, excludes, log)
}

fn run_guarded(commands: &mut impl Commands, args: &Value, commit_title: Option<&str>, ceiling: DeliveryCeiling, excludes: &[String], log: &mut Log) -> Result<Value, String> {
    if ceiling == DeliveryCeiling::Off { return Ok(json!({"state":"noop"})); }
    let branch = commands.git(&["branch", "--show-current"])?;
    if branch.is_empty() { return Err("detached HEAD cannot be delivered".into()); }
    if args.get("expect_branch").and_then(Value::as_str).is_some_and(|expected| expected != branch) {
        return Err(format!("expect_branch 不匹配当前 objective 的交付分支 {branch}；未执行提交或推送。系统自动重试/自愈：在登记工作区核对 git status 和 git branch --show-current，使用 expect_branch={branch} 重试 deliver_changes；不得切回上一单已合并分支。"));
    }
    log.branch = branch.clone();
    // M132: resolve the title first — a delivery that cannot describe itself must
    // not write `fix: <branch>` into the commit history or onto the PR.
    let title = resolve_title(commands, commit_title, &branch)?;
    // M147b: the urgency has to exist before the commit is written. The PR body
    // is rewritable (nobody can stop a later `gh pr edit --body`), the commit
    // message is not — so the trailer is persisted here as the durable copy the
    // merge queue falls back to when the body carries none.
    let urgency = super::delivery::release_urgency_from_args(args)?;
    let paths = commands.stage(excludes)?;
    let title = commands.staged_title(title);
    let commit_message = delivery::append_release_urgency(title.clone(), urgency);
    if !paths.is_empty() {
        commands.git(&["commit", "-m", &commit_message])?;
        log.step("commit", "created");
    } else { log.step("commit", "unchanged"); }
    let sha = commands.git(&["rev-parse", "HEAD"])?;
    // The committed tree is now the thing the body describes; derive the required
    // declarations and refuse a body CI would reject before touching the remote.
use super::has_declaration;

fn declarations(body: &str) -> Result<std::collections::BTreeSet<&str>, String> {
    let mut lines = body.lines().filter_map(|line| line.trim().strip_prefix("Scenario-Test:"));
    let Some(value) = lines.next() else { return Ok(Default::default()); };
    let ids: std::collections::BTreeSet<_> = value.split(',').map(str::trim).collect();
    if lines.next().is_some() || ids.iter().any(|id| !id.rsplit_once('-').is_some_and(|(p,n)| {
        !p.is_empty() && p.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-')
            && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())
    })) { return Err("Scenario-Test 声明有冲突或无法识别，未修改正文".into()); }
    Ok(ids)
}

fn scenario_candidate(snapshot: &Value, mode: Option<&str>) -> Result<String, String> {
    let remote = snapshot["body"].as_str().ok_or("PR 正文未知")?;
    let input = snapshot["input"].as_str().ok_or("Scenario-Test 输入未知")?;
    let current = declarations(remote)?;
    let requested = declarations(input)?;
    let missing = requested.difference(&current).copied().collect::<Vec<_>>();
    if !matches!(mode, Some("append" | "replace")) {
        if !missing.is_empty() {
            return Err(format!("远端缺少 Scenario-Test: {}；未授权修改正文。明确授权后可用 update_pr_body: append 追加或 replace 替换全文。", missing.join(", ")));
        }
        return Ok(remote.to_owned());
    }
    let prose = |text: &str| text.split_inclusive('\n').filter(|line| !has_declaration(line)).collect::<String>();
    let extra = prose(input);
    let replace = mode == Some("replace");
    if replace && !extra.trim().is_empty() && extra != prose(remote) {
        return Ok(input.to_owned());
    }
    let mut result = remote.to_owned();
    if !replace && !extra.trim().is_empty() && !prose(remote).trim_end().ends_with(extra.trim_end()) {
        if !result.is_empty() { result.push_str("\n\n"); }
        result.push_str(&extra);
    }
    if missing.is_empty() && (!replace || requested == current) { return Ok(result); }
    let ids = if replace { requested } else { current.union(&requested).copied().collect() };
    let line = format!("Scenario-Test: {}", ids.into_iter().collect::<Vec<_>>().join(", "));
    if let Some(old) = result.lines().find(|l| has_declaration(l)) {
        let start = result.find(old).filter(|i| *i == 0 || result[..*i].ends_with('\n')).ok_or("Scenario-Test 声明位置不明确")?;
        result.replace_range(start..start + old.len(), &line);
    } else {
        if !result.is_empty() { result.push_str("\n\n"); }
        result.push_str(&line);
    }
    Ok(result)
}

    let snapshot = &args["_scenario_reuse"];
    let scenario = !snapshot.is_null();
    let candidate = scenario.then(|| scenario_candidate(snapshot, args["update_pr_body"].as_str())).transpose()?;
    let requested_body = candidate.as_deref().or_else(|| args.get("body").and_then(Value::as_str)).unwrap_or("");
    let (warnings, elapsed_ms) = commands.precheck_governance()?;
    log.step("governance_precheck", &format!("{elapsed_ms} ms"));
    let (mut checked_body, reason) = super::delivery::release_decision_body(requested_body, args, urgency);
    log.step("release_decision", &format!("{}: {reason}", urgency.map(|value| value.as_str()).unwrap_or("routine")));
    if !warnings.is_empty() {
        let warning = format!("治理预检警告（校验器不可用，未执行部分校验）：\n{}", warnings.join("\n"));
        log.step("governance_warning", &warning);
        checked_body.push_str(&format!("\n\n{warning}\n"));
    }
    let body = commands.reconcile_body(&title, &checked_body, urgency)?;
    log.step("pr_body", if body == requested_body { "unchanged" } else { "reconciled" });
    let remote_ref = format!("refs/heads/{branch}");
    let remote = commands.git(&["ls-remote", "--heads", "origin", &remote_ref])?;
    let remote_sha = remote.split_whitespace().next();
    if scenario && (remote_sha.is_none() || snapshot["head"].as_str() != remote_sha) {
        return Err("Scenario-Test: 远端 head 未知或已变化".into());
    }
    if remote_sha != Some(sha.as_str()) {
        if let Some(remote_sha) = remote_sha {
            commands.git(&["fetch", "origin", &branch])?;
            commands.git(&["merge-base", "--is-ancestor", remote_sha, "HEAD"])
                .map_err(|_| "remote branch diverged; refusing force push".to_string())?;
        }
        commands.git(&["push", "--set-upstream", "origin", &format!("HEAD:{remote_ref}")])?;
        log.step("push", "pushed");
    } else { log.step("push", "unchanged"); }
    let listed = log.gh(commands, &["pr", "list", "--head", &branch, "--state", "all", "--json", "number,url,title,body,state,headRefOid,isCrossRepository,baseRefName"])?;
    let prs: Vec<Value> = serde_json::from_str(&listed).map_err(|e| e.to_string())?;
    let existing = prs.iter().find(|pr| pr["state"] == "OPEN")
        .or_else(|| prs.iter().find(|pr| pr["state"] == "MERGED" && pr["headRefOid"].as_str() == Some(sha.as_str())));
    if scenario && (prs.iter().filter(|pr| pr["state"] == "OPEN").count() != 1 || !existing.is_some_and(|pr| {
        pr["number"] == snapshot["number"] && pr["url"] == snapshot["url"] && pr["body"] == snapshot["body"]
            && pr["headRefOid"].as_str() == Some(sha.as_str()) && snapshot["head"].as_str() == remote_sha && remote_sha.is_some()
    })) { return Err("Scenario-Test: 远端 PR、正文或 head 漂移，停止更新".into()); }
    if let Some(pr) = existing.filter(|pr| pr["state"] == "MERGED") {
        log.pr_number = pr["number"].as_u64();
        log.step("pr", "already merged");
        // A merge alone is neither a green check suite nor a published release.
        // Reuse this PR without creating, editing or arming it again.
        if matches!(ceiling, DeliveryCeiling::ThroughCiGreen | DeliveryCeiling::ThroughRelease) {
            let number = pr["number"].as_u64().ok_or("PR number missing")?;
            let raw = log.gh(commands, &["pr", "view", &number.to_string(), "--json", RECOVERY_FIELDS])?;
            let ci: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
            if ci["state"] != "MERGED" || pr["isCrossRepository"] != false {
                return Err("PR identity or merge state changed".into());
            }
            return Ok(json!({"state":"waiting","pr_url":pr["url"],"pr_number":number,
                "effective_ceiling":ceiling.label(),"branch":branch,"commit_sha":sha,
                "base_branch":pr["baseRefName"],"ci":ci}));
        }
        return Ok(json!({"state":"delivered", "pr_url":pr["url"], "pr_number":pr["number"], "branch":branch, "commit_sha":sha}));
    }
    let mut recovered = None;
    let pr = if let Some(pr) = existing {
        let number = pr["number"].as_u64().ok_or("PR number missing")?.to_string();
        if scenario {
            let url = pr["url"].as_str().filter(|s| s.starts_with("https://")).ok_or("PR URL 未知")?;
            let origin = commands.git(&["remote", "get-url", "origin"])?;
            let host = delivery::remote_host(&origin).ok_or("origin host 未知")?;
            let repo = delivery::parse_owner_repo(&origin).ok_or("origin 仓库未知")?;
            let repo = repo.strip_prefix(&format!("{host}/")).unwrap_or(&repo);
            if url != format!("https://{host}/{repo}/pull/{number}") || pr["isCrossRepository"] != false {
                return Err("Scenario-Test: PR 与 origin 仓库不符".into());
            }
            if declarations(&body)? != declarations(requested_body)? {
                return Err("Scenario-Test 与契约校验结果不一致，未代填声明".into());
            }
            if pr["body"] != requested_body {
                // gh has no atomic compare-and-swap. Never retry an uncertain edit here.
                for expected in [snapshot["body"].as_str().ok_or("PR 正文未知")?, requested_body] {
                    let raw = log.gh(commands, &["pr", "view", url, "--json", "number,url,body,state,headRefOid"])?;
                    let seen: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
                    if seen["number"] != pr["number"] || seen["url"] != url || seen["state"] != "OPEN"
                        || seen["headRefOid"] != pr["headRefOid"] || seen["body"] != expected {
                        return Err("Scenario-Test: PR 身份、head 或正文回读不符，停止交付".into());
                    }
                    if expected != requested_body {
                        log.gh(commands, &["pr", "edit", url, "--body", requested_body])?;
                    }
                }
                log.step("scenario_test", "PR body verified");
            }
        } else if has_declaration(requested_body) {
            return Err("Scenario-Test: 未确认复用 PR 基线，停止交付".into());
        }
        // F6: preserve remote title/body when reusing an existing PR unless explicitly provided.
        // Title: only update when caller passed a title; still avoid downgrading to a branch-echo.
        if args.get("title").and_then(Value::as_str).is_some() {
            let keep_title = !usable_title(&title, &branch)
                && pr["title"].as_str().is_some_and(|existing| usable_title(existing, &branch));
            let new_title = if keep_title {
                pr["title"].as_str().unwrap_or_default().to_string()
            } else {
                title.clone()
            };
            if pr["title"].as_str() != Some(new_title.as_str()) {
                log.gh(commands, &["pr", "edit", &number, "--title", &new_title])?;
            }
        } else {
            // No explicit title in args: only improve a non-usable remote title when we have a usable derived one.
            let remote_title_ok = pr["title"].as_str().is_some_and(|t| usable_title(t, &branch));
            if !remote_title_ok && usable_title(&title, &branch) && pr["title"].as_str() != Some(title.as_str()) {
                log.gh(commands, &["pr", "edit", &number, "--title", &title])?;
            }
        }
        // Body: only update when caller passed a body; reconciled text is used on create.
        if args.get("body").and_then(Value::as_str).is_some() && pr["body"].as_str() != Some(body.as_str()) {
            log.gh(commands, &["pr", "edit", &number, "--body", &body])?;
        }
        log.step("pr", "reused");
        pr.clone()
    } else {
        match log.gh(commands, &["pr", "create", "--head", &branch, "--title", &title, "--body", &body]) {
            Ok(_) => {
                let raw = log.gh(commands, &["pr", "view", &branch, "--json", "number,url,baseRefName"])?;
                log.step("pr", "created");
                serde_json::from_str(&raw).map_err(|e| e.to_string())?
            }
            Err(error) => {
                let message = error.trim_end().to_ascii_lowercase();
                if delivery::remote_error_is_rate_limited(&error)
                    || !(message.ends_with(": eof") || message.ends_with("graphql eof")
                        || message.ends_with("unexpected eof") || message == "eof")
                {
                    return Err(error);
                }
                let (pr, target) = read_lost_create(commands, log, &branch, &sha).ok_or_else(|| error.clone())?;
                // Use the normal CI observation as the last identity check before any label write.
                let number = pr["number"].to_string();
                let facts = log.gh(commands, &["pr", "view", &number, "--repo", &target, "--json", RECOVERY_FIELDS])
                    .ok().and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                    .filter(|facts| facts["state"] == "OPEN" && same_recovered_identity(&pr, facts))
                    .ok_or(error)?;
                recovered = Some(target);
                log.step("pr", "recovered after create EOF");
                facts
            }
        }
    };
    let number = pr["number"].as_u64().ok_or("PR number missing")?;
    log.pr_number = Some(number);
    let number_arg = number.to_string();
    let clear_stale_blocked = args.get("clear_stale_blocked").and_then(Value::as_bool) == Some(true);
    let mut scoped = |log: &mut Log, args: &[&str]| {
        let mut args = args.to_vec();
        if let Some(target) = recovered.as_deref() { args.extend(["--repo", target]); }
        log.gh(commands, &args)
    };
    // A stale-label decision from before create cannot authorize removal on a newly found PR.
    if clear_stale_blocked && recovered.is_none() {
        scoped(log, &["pr", "edit", &number_arg, "--remove-label", "merge-queue: blocked"])?;
        log.step("queue", "stale blocked cleared");
    }
    if ceiling.rank() >= DeliveryCeiling::ThroughMerge.rank() {
        let labels: Value = if recovered.is_some() {
            pr.clone()
        } else {
            let raw = scoped(log, &["pr", "view", &number_arg, "--json", "labels"])?;
            serde_json::from_str(&raw).map_err(|e| e.to_string())?
        };
        if !labels["labels"].as_array().is_some_and(|labels| labels.iter().any(|l| l["name"] == "merge-queue: armed")) {
            scoped(log, &["pr", "edit", &number_arg, "--add-label", "merge-queue: armed"])?;
            log.step("queue", "armed");
        } else { log.step("queue", "already armed"); }
        // M126: GitHub only emits the `labeled` webhook when a label is NEW, so
        // re-arming an already-armed PR woke nothing — "arm once CI went green"
        // left the queue asleep until its next cron tick (2026-10-20 #768 sat
        // idle 20+ min on a CLEAN, armed PR). Dispatch the queue workflow so
        // "armed" means "the queue runs now". Best effort: a token without
        // actions:write keeps the scheduled sweep in charge, and the arm itself
        // already succeeded, so a refused dispatch must not fail delivery.
        match scoped(log, &["workflow", "run", "merge-queue.yml"]) {
            Ok(_) => log.step("queue", "dispatched"),
            Err(_) => log.step("queue", "dispatch unavailable"),
        }
    }
    let ci: Value = if recovered.is_some() {
        pr.clone()
    } else {
        let raw = scoped(log, &["pr", "view", &number_arg, "--json", RECOVERY_FIELDS])?;
        serde_json::from_str(&raw).map_err(|e| e.to_string())?
    };
    log.step("ci", "observed once");
    let ceiling_note = args.get("ceiling").and_then(Value::as_str)
        .and_then(DeliveryCeiling::from_label)
        .filter(|requested| requested.rank() < ceiling.rank())
        .map(|_| format!("按本会话授权继续交付至 {}，不在较低的请求 ceiling 停止。", ceiling.label()));
    let mut outcome = json!({"state":"waiting", "pr_url":pr["url"], "pr_number":number,
        "effective_ceiling":ceiling.label(), "ceiling_note":ceiling_note,
        "branch":branch,"commit_sha":sha,"base_branch":pr["baseRefName"],"ci":ci,
        "next_action":format!("PR #{number} 已提交；交付结果仍未确定。请在当前回合查验，GitHub 查询间隔不少于 180 秒；若到达等待上限，报告最后确认的状态，不承诺自动开启新回合。")});
    if recovered.is_some() { outcome["recovered"] = json!(true); }
    Ok(outcome)
}

fn session_release_args(args: &Value, session_urgency: &str) -> Value {
    let mut effective = args.clone();
    // Missing/null cannot erase the persisted immediate policy. Invalid explicit
    // strings remain errors in the governed argument parser.
    if effective.get("release_urgency").is_none_or(Value::is_null) {
        if matches!(session_urgency, "immediate" | "hold") {
            effective["release_urgency"] = json!(session_urgency);
        } else { effective.as_object_mut().map(|args| args.remove("release_urgency")); }
    }
    // A persisted hold is a structured user decision, not an agent-created gate.
    if session_urgency == "hold" && effective["release_urgency"] == "hold" {
        effective["hold_requested_by_user"] = json!("release_urgency: hold (session setting)");
    }
    effective
}

// A lost response is not permission to create again. Never guess the target
// from a fallback branch or accept the first of several possible PRs.
const RECOVERY_FIELDS: &str = "number,url,state,headRefName,baseRefName,headRefOid,isCrossRepository,isDraft,labels,statusCheckRollup,mergeable";

fn same_recovered_identity(expected: &Value, actual: &Value) -> bool {
    ["number", "url", "headRefName", "baseRefName", "headRefOid"].iter()
        .all(|key| actual[*key] == expected[*key])
        && actual["isDraft"] == false && actual["isCrossRepository"] == false
        && matches!(actual["state"].as_str(), Some("OPEN" | "MERGED"))
        && actual["labels"].as_array().is_some_and(|labels| labels.iter().all(|l| {
            l["name"].as_str().is_some_and(|s| !s.starts_with("merge-queue: blocked") && s != "merge-queue: hold")
        }))
}

fn read_lost_create(commands: &mut impl Commands, log: &mut Log, head: &str, sha: &str) -> Option<(Value, String)> {
    let origin = commands.git(&["remote", "get-url", "origin"]).ok()?;
    let host = delivery::remote_host(&origin)?;
    let repo = delivery::parse_owner_repo(&origin)?;
    let repo = repo.strip_prefix(&format!("{host}/")).unwrap_or(&repo);
    if repo.split('/').count() != 2 || repo.split('/').any(|s| s.is_empty() || s == "." || s == "..") {
        return None;
    }
    let target = format!("{host}/{repo}");
    // Match gh pr create without --base. A local origin/HEAD can be stale.
    // --default distinguishes an absent key from a failed config read.
    let key = format!("branch.{head}.gh-merge-base");
    let configured = commands.git(&["config", "--get", "--default", "", &key]).ok()?;
    let raw = log.gh(commands, &["repo", "view", "--json", "url,defaultBranchRef"]).ok()?;
    let resolved: Value = serde_json::from_str(&raw).ok()?;
    if resolved["url"] != format!("https://{target}") { return None; }
    let base = if configured.is_empty() {
        resolved["defaultBranchRef"]["name"].as_str()?
    } else { configured.as_str() };
    if base.is_empty() || base == head || base.chars().any(char::is_whitespace) { return None; }
    // Use create's own gh resolution (including GH_REPO), then require its URL to agree with origin.
    let raw = log.gh(commands, &["pr", "list", "--head", head, "--base", base,
        "--state", "open", "--limit", "2", "--json",
        "number,url,state,headRefName,baseRefName,headRefOid,isCrossRepository,isDraft,labels"]).ok()?;
    let rows: Vec<Value> = serde_json::from_str(&raw).ok()?;
    let pr = recovered_open_pr(&rows, head, base, sha, &format!("https://{target}"))?;
    if !same_recovered_identity(&pr, &pr) { return None; }
    Some((pr, target))
}

fn recovered_open_pr(rows: &[Value], head: &str, base: &str, sha: &str, repo: &str) -> Option<Value> {
    let [pr] = rows else { return None };
    let number = pr["number"].as_i64().filter(|n| *n > 0)?;
    (sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())
        && pr["state"] == "OPEN" && pr["isCrossRepository"] == false && pr["isDraft"] == false
        && pr["headRefName"] == head && pr["baseRefName"] == base
        && pr["headRefOid"] == sha && pr["url"] == format!("{repo}/pull/{number}"))
        .then(|| pr.clone())
}

#[cfg(test)]
#[test]
fn thin_eof_readback_requires_unique_identity() {
    let sha = "a".repeat(40);
    let row = serde_json::json!({"state":"OPEN","number":9,"url":"https://github.com/a/r/pull/9","headRefName":"topic","baseRefName":"main","headRefOid":sha,"isCrossRepository":false,"isDraft":false});
    let check = |rows: Vec<Value>| recovered_open_pr(&rows,"topic","main",&sha,"https://github.com/a/r");
    assert_eq!(check(vec![row.clone()]), Some(row.clone()));
    assert!(check(vec![]).is_none());
    assert!(check(vec![row.clone(),row.clone()]).is_none());
    for (field, value) in [("isCrossRepository", json!(true)), ("number", json!(0)),
        ("url", json!("https://github.com/a/other/pull/9")), ("url", json!("https://github.com/a/r/pull/8")),
        ("state", json!("CLOSED")), ("headRefOid", json!("b".repeat(40)))] {
        let mut wrong = row.clone(); wrong[field] = value;
        assert!(check(vec![wrong]).is_none());
    }
    for field in ["headRefName","baseRefName","headRefOid","url","isCrossRepository","state","number"] {
        let mut wrong = row.clone(); wrong[field] = Value::from("other");
        assert!(check(vec![wrong]).is_none(), "{field}");
    }
}

pub(super) async fn execute(args: &Value, commit_title: Option<&str>, ctx: &ExecCtx, ceiling: DeliveryCeiling, excludes: &[String], grant: Option<String>) -> crate::errors::Result<ToolOutput> {
    let mut log = Log::default();
    let mut effective_args = args.clone();
    if let (Some(db), Some(session)) = (&ctx.db, &ctx.session_id) {
        let urgency: String = sqlx::query_scalar("SELECT release_urgency FROM sessions WHERE id=?")
            .bind(session).fetch_one(db).await?;
        effective_args = session_release_args(args, &urgency);
    }
    if !poll_grant_matches(ctx, grant.as_deref()).await {
        return Ok(ToolOutput::err("交付归属已变化，原 PR 记录未覆盖。"));
    }
    let result = run_guarded(&mut Local(&ctx.cwd), &effective_args, commit_title, ceiling, excludes, &mut log);
    if let (Some(db), Some(session), Some(number)) = (&ctx.db, &ctx.session_id, log.pr_number) {
        let mut tx = crate::storage::db::begin_write(db).await?;
        if let Some(owner) = grant.as_deref() {
            let active:Option<String>=sqlx::query_scalar(&format!("{OWNER}{AUTHORIZED}{ACTIVE_OWNER}"))
                .bind(session).bind(ctx.root_turn_id.as_deref()).fetch_optional(&mut *tx).await?;
            if active.as_deref()!=Some(owner) {
                return Ok(ToolOutput::err("交付归属已变化，原 PR 记录未覆盖。"));
            }
        }
        sqlx::query("CREATE TABLE IF NOT EXISTS thin_delivery_heads(session_id TEXT PRIMARY KEY, branch TEXT NOT NULL, pr_number INTEGER NOT NULL, head_sha TEXT NOT NULL)")
            .execute(&mut *tx).await?;
        sqlx::query("INSERT INTO thin_delivery_refs (session_id,branch,pr_number,ceiling) VALUES (?,?,?,?) ON CONFLICT(session_id) DO UPDATE SET branch=excluded.branch,pr_number=excluded.pr_number,ceiling=excluded.ceiling")
            .bind(session).bind(&log.branch).bind(number as i64).bind(format!("{ceiling:?}")).execute(&mut *tx).await?;
        if let Some(head) = result.as_ref().ok().and_then(|value| value["commit_sha"].as_str()) {
            sqlx::query("INSERT INTO thin_delivery_heads VALUES (?,?,?,?) ON CONFLICT(session_id) DO UPDATE SET branch=excluded.branch,pr_number=excluded.pr_number,head_sha=excluded.head_sha")
                .bind(session).bind(&log.branch).bind(number as i64).bind(head).execute(&mut *tx).await?;
        }
        tx.commit().await?;
    }
    if result.as_ref().err().is_some_and(|error| delivery::remote_error_is_rate_limited(error)) {
        // A real GitHub rejection can arrive after the preflight snapshot.
        let cwd = ctx.cwd.clone();
        if let Some(snapshot) = tokio::task::spawn_blocking(move || {
            delivery::gh_remote_for(&cwd)?.observed_rate_limit()
        }).await.ok().flatten() {
            delivery::github_api_budget::record_rate_limit(snapshot);
        }
    }
    let mut result = wait_for_delivery_result(result, ctx, ceiling, grant.as_deref()).await;
    if let Ok(v) = &mut result {
        if v["local_observation_exhausted"] == true {
            if let Some(id) = register_observation(ctx, grant.as_deref(), ceiling, v).await {
                return Ok(observation_wait(&id));
            }
            v["state"] = json!("blocked");
        }
    }
    let now = chrono::Utc::now().timestamp();
    finish_result(result, ctx, json!({"delivery_mode":"thin","gh_calls":log.gh_calls,"steps":log.steps}), now, crate::util::github_cli::delivery_resume_at(now)).await
}

include!("thin_observation.rs");

const DELIVERY_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(180);

async fn wait_for_delivery_result(result: Result<Value, String>, ctx: &ExecCtx, ceiling: DeliveryCeiling, grant: Option<&str>) -> Result<Value, String> {
    wait_for_delivery_result_with(result, ctx, ceiling, grant, |cwd, pr| async move {
        tokio::task::spawn_blocking(move || {
            crate::util::github_cli::admit("thin_delivery_poll", false)?;
            delivery::bounded_delivery_output(delivery::dev_command_in("gh", &cwd)
                .current_dir(&cwd)
                .args(["pr", "view", &pr, "--json", RECOVERY_FIELDS]))
        }).await.map_err(|error| error.to_string())?
    }, DELIVERY_POLL_INTERVAL).await
}

async fn wait_for_delivery_result_with<F, Fut>(result: Result<Value, String>, ctx: &ExecCtx, ceiling: DeliveryCeiling, grant: Option<&str>, observe: F, interval: std::time::Duration) -> Result<Value, String>
where
    F: FnMut(std::path::PathBuf, String) -> Fut,
    Fut: std::future::Future<Output = Result<String, String>>,
{
    wait_for_delivery_result_with_sync(result, ctx, ceiling, grant, observe, verify_remote_base_sync, interval).await
}

async fn wait_for_delivery_result_with_sync<F, Fut, S, SFut>(result: Result<Value, String>, ctx: &ExecCtx, ceiling: DeliveryCeiling, grant: Option<&str>, mut observe: F, mut verify_sync: S, interval: std::time::Duration) -> Result<Value, String>
where
    F: FnMut(std::path::PathBuf, String) -> Fut,
    Fut: std::future::Future<Output = Result<String, String>>,
    S: FnMut(std::path::PathBuf, i64, String, String, String, String) -> SFut,
    SFut: std::future::Future<Output = Result<BaseSyncProof, SyncVerifyError>>,
{
    let mut value = result?;
    let Some(number) = value["pr_number"].as_u64().filter(|_| value["state"] == "waiting") else { return Ok(value); };
    let ceiling = value["effective_ceiling"].as_str()
        .and_then(DeliveryCeiling::from_label)
        .filter(|effective| effective.rank() <= ceiling.rank())
        .unwrap_or(ceiling);
    if ceiling == DeliveryCeiling::PrOnly {
        value["state"] = json!("delivered");
        value["next_action"] = json!("本轮授权只到打开 PR；未承诺检查通过或合并。");
        return Ok(value);
    }
    // Compare the first response with the local delivery as well. Later
    // observations alone cannot detect a PR that had already moved.
    if let Some(sha) = value["commit_sha"].as_str() {
        let first = &value["ci"];
        if sha.len()!=40 || !sha.bytes().all(|b| b.is_ascii_hexdigit())
            || first["headRefOid"] != sha || first["headRefName"] != value["branch"]
            || first["number"] != number || first["url"] != value["pr_url"]
            || first["isCrossRepository"] != false || first["isDraft"] != false
            || !first["baseRefName"].as_str().is_some_and(|b|!b.is_empty())
            || (value["base_branch"].is_string() && first["baseRefName"] != value["base_branch"])
        {
            value["state"] = json!("blocked");
            value["observation_error"] = json!("PR identity changed before first observation");
            value["next_action"] = json!("PR 与本次交付的提交不一致，无法确认交付。");
            return Ok(value);
        }
    }
    let initial_identity = value["ci"].clone();
    let mut active_sync_proof: Option<BaseSyncProof> = None;
    let recovered = value["recovered"] == true;
    let number_arg = if recovered {
        value["pr_url"].as_str().ok_or("missing recovered PR URL")?.to_owned()
    } else { number.to_string() };
    let original_epoch = poll_session_epoch(ctx).await?;
    let current = || async {
        match grant {
            Some(_) => poll_grant_matches(ctx, grant).await,
            None => poll_session_epoch(ctx).await.is_ok_and(|epoch| epoch == original_epoch),
        }
    };
    for attempt in 0..=5 {
        if attempt == 0 && !current().await {
            value["observation_error"] = json!("PR observation grant changed");
            break;
        }
        let facts = &value["ci"];
        let checks = facts["statusCheckRollup"].as_array();
        // Optional checks may be skipped or neutral, but cannot by themselves
        // establish that any check succeeded for this candidate. When the head
        // moved via a verified base-branch sync, every check must belong to the
        // synced commit so old green checks are never inherited.
        let ci_green = checks.is_some_and(|checks| {
            let mut passed = false;
            for check in checks {
                if let Some(proof) = active_sync_proof.as_ref() {
                    if !check_belongs_to_synced_head(check, proof) {
                        return false;
                    }
                    match check["conclusion"].as_str().or_else(|| check["state"].as_str()) {
                        Some("SUCCESS") if check_is_fresh_success_for_synced_head(check, proof) => passed = true,
                        Some("NEUTRAL" | "SKIPPED") => {}
                        _ => return false,
                    }
                } else {
                    match check["conclusion"].as_str().or_else(|| check["state"].as_str()) {
                        Some("SUCCESS") => passed = true,
                        Some("NEUTRAL" | "SKIPPED") => {}
                        _ => return false,
                    }
                }
            }
            passed
        });
        let merged_sync_checks_ok = match active_sync_proof.as_ref() {
            None => true,
            Some(proof) => checks.is_some_and(|checks| {
                checks.iter().all(|c| check_belongs_to_synced_head(c, proof))
                    && checks.iter().any(|c| check_is_fresh_success_for_synced_head(c, proof))
            }),
        };
        let ci_failed = checks.is_some_and(|checks| checks.iter().any(|check| {
            matches!(check["conclusion"].as_str().or_else(|| check["state"].as_str()), Some("FAILURE" | "ERROR" | "TIMED_OUT" | "CANCELLED" | "ACTION_REQUIRED" | "STARTUP_FAILURE"))
        }));
        let merge_ceiling = ceiling.rank() >= DeliveryCeiling::ThroughMerge.rank();
        if ceiling == DeliveryCeiling::ThroughRelease && facts["state"] == "MERGED" {
            value["state"] = json!("blocked");
            value["next_action"] = json!("PR 已合并，尚未核实正式发布。请核对原发布记录，不要重复提交。");
            return Ok(value);
        }
        if (ceiling == DeliveryCeiling::ThroughMerge && facts["state"] == "MERGED" && merged_sync_checks_ok)
            || (ceiling == DeliveryCeiling::ThroughCiGreen && ci_green
                && matches!(facts["state"].as_str(), Some("OPEN" | "MERGED"))) {
            value["state"] = json!("delivered");
            value["next_action"] = if merge_ceiling { json!("已确认 PR 合并；请在本回合核对授权边界并收尾。") } else { json!("本回合已确认 CI 全绿。") };
            return Ok(value);
        }
        if ceiling == DeliveryCeiling::ThroughMerge && facts["state"] == "MERGED" && !merged_sync_checks_ok {
            value["state"] = json!("blocked");
            value["observation_error"] = json!("PR synced merge lacks fresh checks for synced head");
            value["next_action"] = json!("PR 同步主线后的新提交缺少自身检查证据，无法确认交付。");
            return Ok(value);
        }
        if facts["state"] == "CLOSED" || facts["mergeable"] == "CONFLICTING" || ci_failed || facts["labels"].as_array().is_some_and(|labels| labels.iter().any(|label| label["name"] == "merge-queue: blocked")) {
            value["state"] = json!("blocked");
            value["next_action"] = json!("PR 已关闭、检查失败、存在冲突或队列拒绝；根据当前结果在本回合诊断，不要报告已交付。");
            return Ok(value);
        }
        if attempt == 5 { break; }
        if let Some(session) = ctx.session_id.as_deref() {
            use crate::agent::turn_view::{self, Actor, TurnView};
            let now = turn_view::now();
            if let Some(view) = TurnView::waiting(format!("等 PR #{number} 的检查或合并结果"), Actor::System, now + 180_000, now) {
                turn_view::progress(session, view);
            }
        }
        tokio::time::sleep(interval).await;
        if !current().await {
            value["observation_error"] = json!("PR observation grant changed");
            break;
        }
        let reply = observe(ctx.cwd.clone(), number_arg.clone()).await;
        if !current().await {
            value["observation_error"] = json!("PR observation grant changed");
            break;
        }
        match reply {
            Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                Ok(facts) if !(recovered || value["commit_sha"].is_string()) || same_recovered_identity(&initial_identity, &facts) => {
                    active_sync_proof = None;
                    value["ci"] = facts;
                }
                Ok(facts)
                    if facts["headRefOid"] != initial_identity["headRefOid"]
                        && same_pr_non_head_identity(&initial_identity, &facts) =>
                {
                    let (Some(head_branch), Some(base_branch), Some(orig_sha), Some(obs_sha)) = (
                        initial_identity["headRefName"].as_str(),
                        initial_identity["baseRefName"].as_str(),
                        initial_identity["headRefOid"].as_str(),
                        facts["headRefOid"].as_str(),
                    ) else {
                        value["observation_error"] = json!("PR identity or queue protection changed");
                        break;
                    };
                    let verified = verify_sync(
                        ctx.cwd.clone(),
                        number as i64,
                        head_branch.to_owned(),
                        base_branch.to_owned(),
                        orig_sha.to_owned(),
                        obs_sha.to_owned(),
                    )
                    .await;
                    if !current().await {
                        value["observation_error"] = json!("PR observation grant changed");
                        break;
                    }
                    match verified {
                        Ok(proof) => {
                            let proof_ok = proof.is_valid_for(&initial_identity, &facts);
                            let checks_fresh = facts["statusCheckRollup"].as_array().is_some_and(|cs| {
                                cs.iter().all(|c| check_belongs_to_synced_head(c, &proof))
                            });
                            if !proof_ok || !checks_fresh {
                                value["observation_error"] = json!("PR identity or queue protection changed");
                                break;
                            }
                            active_sync_proof = Some(proof);
                            value["ci"] = facts;
                        }
                        Err(SyncVerifyError::Deferred(err) | SyncVerifyError::Retryable(err)) => {
                            value["observation_error"] = json!(err);
                            break;
                        }
                        Err(SyncVerifyError::ObservationFailed(err)) => {
                            tracing::warn!(%err, pr = number, "foreground base-sync verification failed");
                            value["observation_error"] = json!("PR base-sync verification failed");
                            break;
                        }
                        Err(SyncVerifyError::Rejected) => {
                            value["observation_error"] = json!("PR identity or queue protection changed");
                            break;
                        }
                    }
                }
                Ok(_) => {
                    value["observation_error"] = json!("PR identity or queue protection changed");
                    break;
                }
                Err(error) => { value["observation_error"] = json!(error.to_string()); break; }
            },
            Err(error) => { value["observation_error"] = json!(error); break; }
        }
    }
    if let Some(proof) = active_sync_proof {
        if let Ok(serialized) = serde_json::to_value(proof) {
            value["sync_proof"] = serialized;
        }
    }
    if value["ci"]["state"] == "OPEN" && value["ci"]["headRefOid"].as_str().is_some_and(|s| s.len()==40)
        && (value["observation_error"].is_null() || value["observation_error"].as_str().is_some_and(|error| {
            crate::util::github_cli::is_local_deferral(error) || (grant.is_some()
                && ceiling == DeliveryCeiling::ThroughMerge
                && (delivery::remote_error_is_rate_limited(error) || is_retryable_git_fetch_error(error)))
        })) {
        value["local_observation_exhausted"] = json!(true);
    } else { value["state"] = json!("blocked"); }
    value["next_action"] = json!(format!("本回合已停止等待 PR #{number}；最后确认的状态见 ci，未确认达到交付目标。GitHub 仍负责已入队的工作；需要再次处理时，应先重新查验该 PR，而不是新建 PR。"));
    Ok(value)
}

pub(in crate::tools) async fn finish_result(result: Result<Value, String>, ctx: &ExecCtx, mut metadata: Value, now: i64, reset: Option<i64>) -> crate::errors::Result<ToolOutput> {
    let output = match result {
        Ok(value) => {
            metadata["delivery"] = value.clone();
            if value["state"] == "waiting" { ToolOutput::waiting(value.to_string()) }
            else if value["state"] == "blocked" { ToolOutput::blocked(value.to_string()) }
            else { ToolOutput::ok(value.to_string()) }
        }
        Err(error) if delivery::remote_error_is_rate_limited(&error) => {
            let resume_at = reset.unwrap_or_else(|| now.saturating_add(300));
            let waiting = super::delivery::wait_for_github_quota(ctx, now, resume_at).await?;
            metadata["quota_wait"] = json!({"resume_at": resume_at});
            tracing::info!(session_id=?ctx.session_id, evidence=%metadata, "thin_delivery deferred by GitHub");
            return Ok(waiting);
        }
        Err(error) => { metadata["error"] = json!(error); ToolOutput::err(error) }
    };
    tracing::info!(session_id=?ctx.session_id, evidence=%metadata, "thin_delivery");
    Ok(output.with_metadata(metadata))
}

#[cfg(test)]
pub(super) fn m232_deliver_fixture(cwd: &Path) -> Value {
    tests::deliver_real_git_fixture(cwd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dot036_vitest_thin_titles() {
        struct Probe<'a>(Local<'a>, Forge);
        impl Commands for Probe<'_> {
            fn git(&mut self, args: &[&str]) -> Result<String, String> {
                match args[0] {
                    "ls-remote" => self.0.git(&["rev-parse", "HEAD"]),
                    "push" | "fetch" => panic!("offline fixture"),
                    _ => self.0.git(args),
                }
            }
            fn stage(&mut self, excludes: &[String]) -> Result<Vec<String>, String> { self.0.stage(excludes) }
            fn staged_title(&mut self, title: String) -> String { self.0.staged_title(title) }
            fn gh(&mut self, args: &[&str]) -> Result<String, String> { self.1.gh(args) }
        }
        for (files, input, expected) in [
            ("src/stores/updater.test.ts", "test(updater): verify", "test(updater): verify"),
            ("src/a.spec.tsx src/b.test.tsx src/c.spec.ts docs/a.md", "test(ui)!: verify", "test(ui)!: verify"),
            ("src/a.test.ts src/a.ts", "test(ui)!: verify", "fix(ui)!: verify"),
            ("src/a.test.ts.bak", "test(ui): verify", "fix(ui): verify"),
            ("lib/a.spec.ts", "test(ui): verify", "fix(ui): verify"),
            ("tools/release/check.py tools/release/test_check.py", "ci(release): verify", "fix(release): verify"),
            ("tools/release/daily_release_decision.py tools/release/test_daily_release_decision.py", "ci(release): verify", "ci(release): verify"),
            ("tools/release/plan_release.py docs/plan.md", "fix(release): plan", "ci(release): plan"),
            ("tools/release/plan_release.py src/main.ts", "ci(release): mixed", "fix(release): mixed"),
            ("tools/release/plan_release.py tools/release/other.py", "ci(release): mixed", "fix(release): mixed"),
            ("tools/release/plan_release.py.bak", "ci(release): verify", "fix(release): verify"),
            ("tools/release/plan_release.py", "ci(release)!: breaking", "fix(release)!: breaking"),
        ] {
            let d = tempfile::tempdir().unwrap();
            let git = |args: &[&str]| delivery::git(d.path(), args).unwrap();
            git(&["init", "-q", "-b", "probe"]);
            git(&["config", "user.name", "Fixture"]);
            git(&["config", "user.email", "fixture@example.invalid"]);
            git(&["commit", "--allow-empty", "-qm", "base"]);
            git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
            for file in files.split_whitespace() {
                let path = d.path().join(file);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, "const value = 1;\n").unwrap();
            }
            let mut probe = Probe(Local(d.path()), Forge { number: Some(43), branch: "probe".into(), ..Default::default() });
            run_guarded(&mut probe, &json!({}), Some(input), DeliveryCeiling::PrOnly, &[], &mut Log::default()).unwrap();
            assert_eq!(git(&["log", "-1", "--pretty=%s"]), expected, "{files}");
            assert_eq!(probe.1.created_title.as_deref(), Some(expected), "{files}");
            if files.starts_with("tools/release/daily_release_decision.py") || files.ends_with("src/main.ts") {
                use crate::util::no_window::NoWindow;
                let plan = std::process::Command::new("python3").no_window()
                    .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("../tools/release/plan_release.py"))
                    .arg("--repo").arg(d.path()).args(["--range", "origin/main..HEAD"])
                    .output().unwrap();
                assert!(plan.status.success(), "{files}: {}", String::from_utf8_lossy(&plan.stderr));
                let plan: Value = serde_json::from_slice(&plan.stdout).unwrap();
                assert_eq!(plan["skip"], expected.starts_with("ci("), "{files}: {plan}");
            }
        }
    }

    pub(super) fn deliver_real_git_fixture(cwd: &Path) -> Value {
        struct Fixture<'a> { cwd: &'a Path, forge: Forge }
        impl Commands for Fixture<'_> {
            fn git(&mut self, args: &[&str]) -> Result<String, String> {
                delivery::git(self.cwd, args)
            }
            fn gh(&mut self, args: &[&str]) -> Result<String, String> {
                self.forge.gh(args)
            }
            fn stage(&mut self, _: &[String]) -> Result<Vec<String>, String> {
                delivery::git(self.cwd, &["add", "second.txt"])?;
                Ok(vec!["second.txt".into()])
            }
        }
        let mut fixture = Fixture { cwd, forge: Forge { number: Some(43),
            branch: delivery::git(cwd, &["branch", "--show-current"]).unwrap(), ..Default::default() } };
        let mut log = Log::default();
        let result = run(&mut fixture, &json!({"title":"fix: deliver second task", "body":"Synthetic second task"}),
            DeliveryCeiling::PrOnly, &[], &mut log).unwrap();
        assert_eq!(fixture.forge.creates, 1);
        assert!(fixture.forge.edited_body.is_none(), "old PR must not be edited");
        assert_eq!(fixture.forge.merges, 0);
        assert_eq!(result["branch"], delivery::git(cwd, &["branch", "--show-current"]).unwrap());
        let sha = delivery::git(cwd, &["rev-parse", "HEAD"]).unwrap();
        let remote = delivery::git(cwd, &["ls-remote", "--heads", "origin", &format!("refs/heads/{}", log.branch)]).unwrap();
        assert_eq!(remote.split_whitespace().next(), Some(sha.as_str()));
        result
    }
    #[test]
    fn m232_wrong_branch_has_actionable_retry_before_side_effects() {
        let mut forge = Forge::default();
        let error = run(&mut forge, &json!({"expect_branch":"previous"}),
            DeliveryCeiling::PrOnly, &[], &mut Log::default()).unwrap_err();
        assert!(error.contains("expect_branch=feature") && error.contains("重试 deliver_changes"), "{error}");
        assert_eq!(forge.pushes, 0);
        assert_eq!(forge.creates, 0);
        assert!(forge.events.is_empty());
    }

    #[test]
    fn m137_session_policy_reaches_created_and_updated_pr_bodies() {
        for policy in ["immediate", "default", "hold"] {
            for existing in [false, true] {
                let args = session_release_args(&json!({"title":"fix: persist release policy", "body":"Synthetic summary"}), policy);
                let mut forge = Forge { pr: existing, ..Default::default() };
                let mut log = Log::default();
                run(&mut forge, &args, DeliveryCeiling::ThroughMerge, &[], &mut log).unwrap();
                let actual = if existing { forge.edited_body.unwrap() } else { forge.created_body.unwrap() };
                if policy == "default" { assert!(!actual.contains("Release-Urgency:")); }
                else { assert!(actual.ends_with(&format!("Release-Urgency: {policy}")), "{actual}"); }
            }
        }
        let coauthored = delivery::append_release_urgency("Summary\n\nCo-Authored-By: Synthetic <synthetic@example.invalid>".into(), Some(ReleaseUrgency::Immediate));
        assert_eq!(coauthored.rsplit("\n\n").next().unwrap(), "Co-Authored-By: Synthetic <synthetic@example.invalid>\nRelease-Urgency: immediate");
        let args = session_release_args(&json!({"release_urgency":null}), "immediate");
        assert_eq!(args["release_urgency"], "immediate");
        let args = session_release_args(&json!({"release_urgency":"immediate"}), "hold");
        assert_eq!(args["release_urgency"], "immediate");
        assert!(super::super::delivery::release_urgency_from_args(&session_release_args(&json!({"release_urgency":"hold"}), "default")).unwrap().is_none());
    }

    #[tokio::test]
    async fn thin_eof_target_and_queue() {
        let row = json!({"number":9,"url":"https://github.com/a/r/pull/9","state":"OPEN",
            "headRefName":"feature","baseRefName":"trunk","headRefOid":"a".repeat(40),
            "isCrossRepository":false,"isDraft":false,"labels":[]});
        for ceiling in [DeliveryCeiling::PrOnly, DeliveryCeiling::ThroughMerge] {
            let mut drift = Forge { drift:true, fault:Some(("GraphQL EOF",json!([row]).to_string())), ..Default::default() };
            assert_eq!(run(&mut drift, &json!({"title":"fix: thin","clear_stale_blocked":true}), ceiling, &[], &mut Log::default()).unwrap_err(), "GraphQL EOF");
            assert_eq!(drift.calls,["list","create","view","list","view"]);
            for (key, value) in [("url",json!("https://github.com/b/r/pull/9")),
                ("isDraft",json!(true)),("isDraft",Value::Null),("headRefName",json!("other")),
                ("baseRefName",json!("other")),("headRefOid",json!("b".repeat(40))),
                ("labels",json!([{"name":"merge-queue: hold"}])),("labels",json!([{"name":"merge-queue: blocked"}])),
                ("labels",Value::Null),("isCrossRepository",json!(true)),("",Value::Null)] {
                let mut observed = row.clone();
                if !key.is_empty() { observed[key] = value; }
                let mut f = Forge { fault:Some(("GraphQL EOF",json!([observed]).to_string())), ..Default::default() };
                let mut log = Log::default();
                let result = run(&mut f, &json!({"title":"fix: thin","clear_stale_blocked":true}), ceiling, &[], &mut log);
                assert_eq!(f.creates,1);
                assert_eq!(log.gh_calls,f.calls.len());
                if !key.is_empty() {
                    assert_eq!(result.unwrap_err(),"GraphQL EOF", "{key}");
                    assert_eq!(f.calls,["list","create","view","list"]);
                    assert!(log.pr_number.is_none());
                    continue;
                }
                let v = result.unwrap();
                assert_eq!(v["effective_ceiling"],ceiling.label());
                assert_eq!(v["pr_number"],9);
                let merge = ceiling == DeliveryCeiling::ThroughMerge;
                assert_eq!((f.armed,f.dispatched),(merge,merge));
                assert_eq!(f.calls, if merge {vec!["list","create","view","list","view","edit","run"]} else {vec!["list","create","view","list","view"]});
                let ctx = ExecCtx::new(".".into(),None);
                let final_value = wait_for_delivery_result_with(Ok(v),&ctx,ceiling,None,|_,pr| {
                    assert_eq!(pr,"https://github.com/a/r/pull/9");
                    std::future::ready(Ok(json!({"state":"CLOSED","headRefOid":"a".repeat(40)}).to_string()))
                },std::time::Duration::ZERO).await.unwrap();
                assert_eq!(final_value["state"],if merge {"blocked"} else {"delivered"});
            }
        }
    }

    #[test]
    fn thin_eof_real_run() {
        let sha = "a".repeat(40);
        let row = json!({"number":9,"url":"https://github.com/a/r/pull/9","state":"OPEN",
            "headRefName":"feature","baseRefName":"trunk","headRefOid":sha,"isCrossRepository":false,"isDraft":false,"labels":[]});
        for (error, response, expected) in [
            ("Post https://api.github.com/graphql: EOF", json!([row]).to_string(), true),
            ("GraphQL EOF", json!([row,row]).to_string(), false),
            ("GraphQL EOF", "[]".into(), false),
            ("GraphQL EOF", "invalid".into(), false),
            ("permission denied", json!([row]).to_string(), false),
        ] {
            let mut f = Forge { fault: Some((error, response)), ..Default::default() };
            let mut log = Log::default();
            let result = run(&mut f, &json!({"title":"fix: thin"}), DeliveryCeiling::PrOnly, &[], &mut log);
            let mut calls = vec!["list", "create"];
            if error.ends_with("EOF") { calls.extend(["view", "list"]); }
            if expected { calls.push("view"); }
            assert_eq!(f.calls, calls);
            assert_eq!(log.gh_calls, calls.len());
            assert_eq!(f.creates, 1);
            assert!(f.edited_title.is_none() && f.edited_body.is_none() && !f.armed && !f.dispatched);
            if expected { assert_eq!(result.unwrap()["pr_number"], 9); }
            else { assert_eq!(result.unwrap_err(), error); assert_eq!(log.pr_number, None); }
        }
    }

    #[test]
    fn thin_eof_create_base() {
        for ceiling in [DeliveryCeiling::PrOnly, DeliveryCeiling::ThroughMerge] {
            for (config, server, base, ok) in [
                ("release", "main", "trunk", false), ("release", "main", "release", true),
                ("", "main", "trunk", false), ("", "main", "main", true),
                ("", "", "trunk", false), ("?", "trunk", "trunk", false),
                ("release", "foreign", "release", false), ("", "foreign", "trunk", false),
            ] {
                let row = json!({"number":9,"url":"https://github.com/a/r/pull/9","state":"OPEN",
                    "headRefName":"feature","baseRefName":base,"headRefOid":"a".repeat(40),
                    "isCrossRepository":false,"isDraft":false,"labels":[]});
                let mut f = Forge { config, server:Some(server), fault:Some(("GraphQL EOF",json!([row]).to_string())), ..Default::default() };
                let result = run(&mut f, &json!({"title":"fix: thin"}), ceiling, &[], &mut Log::default());
                assert_eq!(result.is_ok(), ok, "{config}/{server}/{base}");
                if !ok {
                    assert_eq!(result.unwrap_err(), "GraphQL EOF");
                    assert!(!f.calls.iter().any(|s| matches!(s.as_str(), "edit" | "run")));
                }
                let write = ok && ceiling == DeliveryCeiling::ThroughMerge;
                assert_eq!((f.creates, f.armed, f.dispatched), (1, write, write));
            }
        }
    }

    #[derive(Default)]
    struct Forge {
        config: &'static str,
        server: Option<&'static str>,
        drift: bool,
        fault: Option<(&'static str, String)>, calls: Vec<String>,
        branch: String, number: Option<u64>,
        pushed: bool, pr: bool, armed: bool, fail_label: bool, merged: bool,
        pushes: usize, creates: usize, merges: usize, dispatched: bool,
        // CF-STAGE1-P1: proves the body contract runs between commit and push.
        governance_root: Option<std::path::PathBuf>, governance_error: Option<String>, governance_warnings: Vec<String>,
        scenario_fault: &'static str, body_writes: usize,
        fill_body: bool, reject_body: Option<String>,
        created_body: Option<String>, edited_body: Option<String>, events: Vec<&'static str>,
        // M132: the title the forge actually received, and the commit subjects the
        // branch carries (`git log --format=%s`, newest first).
        subjects: Vec<String>, pr_title: Option<String>,
        changed_paths: String, spec_text: String,
        created_title: Option<String>, edited_title: Option<String>,
        // M147b: the commit message the local commit actually carried.
        commit_message: Option<String>,
    }
    impl Commands for Forge {
        fn precheck_governance(&mut self) -> Result<(Vec<String>, u64), String> {
            self.events.push("governance");
            if let Some(root) = &self.governance_root { return delivery::precheck_thin_governance(root); }
            if let Some(error) = &self.governance_error { return Err(error.clone()); }
            Ok((self.governance_warnings.clone(), 12))
        }
        fn stage(&mut self, _: &[String]) -> Result<Vec<String>,String> { self.events.push("stage"); Ok(vec!["synthetic.rs".into()]) }
        fn reconcile_body(&mut self, _title: &str, body: &str, urgency: Option<ReleaseUrgency>) -> Result<String,String> {
            self.events.push("pr_body");
            let body = delivery::append_release_urgency(body.to_string(), urgency);
            if let Some(error) = self.reject_body.clone() { return Err(error); }
            Ok(if self.fill_body {
                format!("{body}\n\n## README contract\n\nREADME-Update: reviewed\nREADME-Update-Reason: thin delivery derives the required lines before pushing")
            } else { body.to_string() })
        }
        fn git(&mut self, a: &[&str]) -> Result<String,String> {
            Ok(match a[0] {
                "config" => {
                    assert_eq!(a, ["config", "--get", "--default", "", "branch.feature.gh-merge-base"]);
                    if self.config == "?" { return Err("unreadable".into()); }
                    self.config.into()
                }
                "rev-parse" if self.fault.is_some() || self.merged => "a".repeat(40),
                "ls-remote" if self.pushed && self.merged => format!("{}\trefs/heads/feature", "a".repeat(40)),
                "remote" => "git@github.com:a/r.git".into(),
                "symbolic-ref" if self.fault.is_some() => "origin/trunk".into(),
                "branch" => "feature".into(), "rev-parse" => "abc123".into(),
                "ls-remote" if self.pushed => "abc123\trefs/heads/feature".into(),
                "log" => self.subjects.join("\n"),
                "symbolic-ref" => "origin/main".into(),
                "merge-base" => "synthetic-base".into(),
                "diff" => if a.contains(&"--name-only") { self.changed_paths.clone() } else { self.spec_text.clone() },
                "commit" => {
                    self.events.push("commit");
                    self.commit_message = a.iter().position(|arg| *arg == "-m")
                        .and_then(|index| a.get(index + 1)).map(|message| message.to_string());
                    String::new()
                },
                "push" => { self.pushed = true; self.pushes += 1; self.events.push("push"); String::new() },
                _ => String::new(),
            })
        }
        fn gh(&mut self, a: &[&str]) -> Result<String,String> {
            if !self.branch.is_empty() && a.contains(&"--head") {
                assert_eq!(a[a.iter().position(|arg| *arg == "--head").unwrap() + 1], self.branch);
            }
            self.calls.push(a[1].into());
            if let Some((error, response)) = &self.fault {
                if a[1] == "create" {
                    self.creates += 1;
                    self.pr = true;
                    return Err((*error).into());
                }
                if a[0] == "repo" {
                    assert_eq!(a, ["repo", "view", "--json", "url,defaultBranchRef"]);
                    let server = self.server.unwrap_or("trunk");
                    let url = if server == "foreign" { "https://github.com/b/r" } else { "https://github.com/a/r" };
                    return Ok(json!({"url":url,"defaultBranchRef":{"name":server}}).to_string());
                }
                if a[1] == "list" && self.pr {
                    assert!(!a.contains(&"--repo"), "must observe the same implicit target as create");
                    let base = if self.config.is_empty() { self.server.unwrap_or("trunk") } else { self.config };
                    for pair in [["--head","feature"],["--base",base],["--state","open"],["--limit","2"]] {
                        assert!(a.windows(2).any(|w| w == pair), "{a:?}");
                    }
                    return Ok(response.clone());
                }
                if self.pr {
                    assert!(a.windows(2).any(|p| p == ["--repo","github.com/a/r"]),"{a:?}");
                    if a[0] == "pr" { assert_eq!(a[2], "9"); }
                    if a[1] == "edit" { assert!(a.contains(&"--remove-label") || a.contains(&"--add-label")); }
                    if a[1] == "view" {
                        let mut facts = serde_json::from_str::<Vec<Value>>(response).unwrap().remove(0);
                        if self.drift { facts["headRefOid"] = json!("c".repeat(40)); }
                        facts["statusCheckRollup"] = json!([]);
                        return Ok(facts.to_string());
                    }
                }
            }
            let number = self.number.unwrap_or(42);
            let pr = json!({"number":number,"isCrossRepository":self.scenario_fault == "fork","url":format!("https://github.com/a/r/pull/{number}"),
                "title":self.pr_title.clone().unwrap_or_else(|| "fix: thin".to_string()),
                "body":self.edited_body.as_deref().unwrap_or("synthetic"),"state":if self.merged {"MERGED"} else {"OPEN"},"headRefOid":if self.merged { "a".repeat(40) } else { "abc123".into() }});
            if a.contains(&"number,url,body,state,headRefOid") {
                let mut seen = pr.clone();
                match (self.scenario_fault,self.body_writes) {
                    ("race",0) => seen["body"] = json!("人工编辑"),
                    ("unknown",1) => return Err("read failed".into()),
                    ("repo",1) => seen["url"] = json!("https://other.invalid/pr/42"),
                    ("number",1) => seen["number"] = json!(43),
                    ("head",1) => seen["headRefOid"] = json!("different"),
                    ("body",1) => seen["body"] = json!("并发更新"),
                    _ => (),
                }
                return Ok(seen.to_string());
            }
            match a[1] {
                "list" => Ok(if self.pr {json!([pr])} else {json!([])}.to_string()),
                "create" => {
                    self.pr=true; self.creates+=1;
                    self.created_body = recorded_body(a);
                    self.created_title = recorded_title(a);
                    Ok(String::new())
                },
                "edit" if a.contains(&"--add-label") => {
                    if self.fail_label {return Err("label denied".into());}
                    self.armed=true; Ok(String::new())
                },
                "edit" => {
                    if let Some(body) = recorded_body(a) { self.body_writes += 1; self.edited_body = Some(body); }
                    if let Some(title) = recorded_title(a) { self.pr_title = Some(title.clone()); self.edited_title = Some(title); }
                    Ok(String::new())
                },
                "run" => { self.dispatched = true; Ok(String::new()) },
                "view" if self.merged && a.contains(&RECOVERY_FIELDS) => {
                    let mut view = pr.clone();
                    view["headRefName"] = json!("feature");
                    view["baseRefName"] = json!("main");
                    view["isDraft"] = json!(false);
                    view["labels"] = json!([]);
                    view["statusCheckRollup"] = json!([{"conclusion":"SUCCESS"}]);
                    Ok(view.to_string())
                },
                "view" if a.contains(&"labels") => Ok(json!({"labels":if self.armed {vec![json!({"name":"merge-queue: armed"})]} else {vec![]}}).to_string()),
                "view" if a.contains(&"number,url,baseRefName") => {
                    let mut view=pr.clone();
                    view["baseRefName"]=json!("main");
                    Ok(view.to_string())
                },
                "view" => Ok(json!({"state":"OPEN","statusCheckRollup":[{"status":"IN_PROGRESS"}]}).to_string()),
                "merge" => {self.merges+=1; Err("must never merge".into())},
                _ => Err(format!("unexpected {a:?}")),
            }
        }
    }
    fn recorded_body(args: &[&str]) -> Option<String> {
        args.iter().position(|arg| *arg == "--body")
            .and_then(|index| args.get(index + 1))
            .map(|body| body.to_string())
    }
    fn recorded_title(args: &[&str]) -> Option<String> {
        args.iter().position(|arg| *arg == "--title")
            .and_then(|index| args.get(index + 1))
            .map(|title| title.to_string())
    }
    fn deliver(f: &mut Forge) -> Result<Value,String> {
        run(f, &json!({"title":"fix: thin","body":"synthetic"}), DeliveryCeiling::ThroughMerge, &[], &mut Log::default())
    }
    #[test]
    fn thin_explicit_lower_ceiling_reports_authorized_merge_requirement() {
        let mut forge = Forge::default();
        let result = run(&mut forge, &json!({"title":"fix: thin", "body":"synthetic", "ceiling":"through_ci_green"}),
            DeliveryCeiling::ThroughMerge, &[], &mut Log::default()).unwrap();
        assert!(forge.armed);
        assert_eq!(result["effective_ceiling"], "through_merge");
        assert!(result["ceiling_note"].as_str().unwrap().contains("授权"));
    }

    #[test]
    fn pushed_then_interrupted_resumes_without_repush_or_duplicate_pr() {
        let mut forge = Forge { pushed:true, pushes:1, ..Default::default() };
        let first = deliver(&mut forge).unwrap();
        let second = deliver(&mut forge).unwrap();
        assert_eq!(first["pr_number"], second["pr_number"]);
        assert_eq!((forge.pushes,forge.creates,forge.merges), (1,1,0));
    }
    #[test]
    fn reuse_scenario_checked_append() {
        for fault in ["", "fork", "race", "unknown", "repo", "number", "head", "body"] {
            let mut forge = Forge { pushed:true, pr:true, scenario_fault:fault, ..Default::default() };
            for round in 0..2 {
                let input = if round == 0 { "Scenario-Test: SKL-002, HLT-005, SKL-002" } else { "Scenario-Test: HLT-005, SKL-002" };
                let args = json!({"body":input,"update_pr_body":"append"});
                let mut guarded = super::super::sanitize_args(&args);
                super::super::preserve_remote_fields(&args, &mut guarded, &json!({"number":42,"url":"https://github.com/a/r/pull/42","headRefOid":"abc123","body":forge.edited_body.as_deref().unwrap_or("synthetic")}));
                let result = run(&mut forge,&guarded,DeliveryCeiling::PrOnly,&[],&mut Log::default());
                assert_eq!(result.is_ok(),fault.is_empty(),"{fault}: {result:?}");
                assert_eq!(forge.body_writes,usize::from(!matches!(fault,"race" | "fork")));
                if !fault.is_empty() { assert!(!forge.armed); break; }
                assert_eq!(forge.edited_body.as_deref(), Some("synthetic\n\nScenario-Test: HLT-005, SKL-002"));
            }
        }
    }
    #[test]
    fn reuse_scenario_requires_explicit_mode() {
        let args = json!({"body":"说明\nScenario-Test: HLT-005, SKL-002"});
        let mut guarded = super::super::sanitize_args(&args);
        super::super::preserve_remote_fields(&args, &mut guarded, &json!({"number":42,"body":"synthetic"}));
        let mut forge = Forge { pr: true, ..Default::default() };
        let result = run(&mut forge, &guarded, DeliveryCeiling::PrOnly, &[], &mut Log::default());
        assert!(forge.edited_body.is_none() && !forge.armed);
        let error = result.err().expect("missing declarations must block reuse");
        for hint in ["HLT-005", "SKL-002", "update_pr_body", "append", "replace"] {
            assert!(error.contains(hint), "{error}");
        }
    }

    #[test]
    fn existing_pr_and_label_are_reused_while_ci_returns_immediately() {
        let mut forge = Forge { pushed:true, pr:true, armed:true, ..Default::default() };
        let start = std::time::Instant::now();
        let result = deliver(&mut forge).unwrap();
        assert_eq!(result["ci"]["statusCheckRollup"][0]["status"], "IN_PROGRESS");
        assert_eq!(result["state"], "waiting");
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
        assert_eq!((forge.pushes,forge.creates,forge.merges), (0,0,0));
    }
    // Observation only: preserve the reason for the trusted caller to decide
    // whether it can schedule. This is not evidence of a scheduled retry.
    #[tokio::test]
    async fn pending_exact_pr_exhaustion_is_distinct_from_remote_block() {
        let ctx = ExecCtx::new(".".into(), None);
        let facts = json!({"number":42,"url":"https://github.com/a/r/pull/42",
            "state":"OPEN","headRefOid":"a".repeat(40),"headRefName":"topic",
            "headRepository":{"nameWithOwner":"a/r"},"isCrossRepository":false,
            "baseRefName":"main","labels":[{"name":"merge-queue: armed"}],
            "statusCheckRollup":[{"status":"IN_PROGRESS"}]});
        let pending = json!({"state":"waiting","pr_number":42,"pr_url":facts["url"],
            "effective_ceiling":"through_merge","ci":facts});
        let mut calls = 0;
        let unauthorized = wait_for_delivery_result_with(Ok(pending.clone()), &ctx, DeliveryCeiling::ThroughMerge, None, |_, _| {
            std::future::ready(Err("HTTP 401: Bad credentials".into()))
        }, std::time::Duration::ZERO).await.unwrap();
        assert_eq!(unauthorized["state"], "blocked");
        assert_eq!(unauthorized["observation_error"], "HTTP 401: Bad credentials");
        let mut outcomes = Vec::new();
        for error in ["GitHub CLI hourly budget exhausted", "GitHub CLI background budget exhausted"] {
            let observed = wait_for_delivery_result_with(Ok(pending.clone()), &ctx, DeliveryCeiling::ThroughMerge, None, |_, _| {
                std::future::ready(Err(error.into()))
            }, std::time::Duration::ZERO).await.unwrap();
            assert_eq!(observed["ci"], facts);
            outcomes.push((error, observed["state"].clone()));
        }
        let result = wait_for_delivery_result_with(Ok(pending), &ctx, DeliveryCeiling::ThroughMerge, None, |_, pr| {
            assert_eq!(pr, "42");
            calls += 1;
            std::future::ready(Ok(facts.to_string()))
        }, std::time::Duration::ZERO).await.unwrap();
        assert_eq!(calls, 5);
        assert_eq!(result["ci"], facts);
        outcomes.push(("five observations", result["state"].clone()));
        assert!(outcomes.iter().all(|(_, state)| state == "waiting"), "observation layer only: {outcomes:?}");
    }

    #[tokio::test]
    async fn m326_same_turn_ci_stops_on_failure_and_times_out_without_claiming_success() {
        let ctx = ExecCtx::new(std::path::PathBuf::from("."), None);
        let pending = json!({"state":"waiting","pr_number":42,"ci":{"state":"OPEN"}});
        for (check, expected, calls) in [("FAILURE", "blocked", 1), ("SUCCESS", "delivered", 1), ("PENDING", "blocked", 5)] {
            let mut observed = 0;
            let result = wait_for_delivery_result_with(Ok(pending.clone()), &ctx, DeliveryCeiling::ThroughCiGreen, None, |_, pr| {
                observed += 1;
                assert_eq!(pr, "42");
                std::future::ready(Ok(json!({"state":"OPEN","statusCheckRollup":[{"state":check}]}).to_string()))
            }, std::time::Duration::ZERO).await.unwrap();
            assert_eq!(result["state"], expected);
            assert_eq!(result["ci"]["statusCheckRollup"][0]["state"], check);
            assert_eq!(observed, calls);
        }
        assert_eq!(DELIVERY_POLL_INTERVAL.as_secs(), 180);
    }

    #[test]
    fn pending_pr_result_requires_same_turn_observation() {
        let mut forge = Forge { pushed:true, pr:true, armed:true, ..Default::default() };
        let result = deliver(&mut forge).unwrap();
        assert_eq!(result["state"], "waiting");
        let next = result["next_action"].as_str().unwrap();
        assert!(next.contains("当前回合"), "{next}");
        assert!(next.contains("180 秒"), "{next}");
        assert!(result.get("system_watch").is_none());
        assert!(result.get("session_state").is_none());
    }
    #[tokio::test]
    async fn merged_same_head_is_not_ci_or_release_evidence() {
        for (goal, expected) in [(DeliveryCeiling::ThroughCiGreen, "delivered"), (DeliveryCeiling::ThroughRelease, "blocked")] {
            let mut forge = Forge { pushed:true, pr:true, merged:true, fail_label:true, ..Default::default() };
            let pending = run(&mut forge, &json!({"title":"fix: thin","body":"synthetic"}), goal, &[], &mut Log::default()).unwrap();
            assert_eq!(pending["state"], "waiting");
            assert_eq!(pending["ci"]["state"], "MERGED");
            assert_eq!(forge.calls, ["list", "view"]);
            assert_eq!((forge.pushes, forge.creates, forge.merges, forge.armed, forge.dispatched), (0,0,0,false,false));
            for outcome in ["SUCCESS", "FAILURE", "CANCELLED"] {
                let mut result = pending.clone();
                result["ci"]["statusCheckRollup"][0]["conclusion"] = json!(outcome);
                let observed = wait_for_delivery_result_with(Ok(result), &ExecCtx::new(".".into(), None),
                    goal, None, |_, _| async {panic!("terminal evidence already available")},
                    std::time::Duration::ZERO).await.unwrap();
                assert_eq!(observed["state"], if outcome == "SUCCESS" { expected } else { "blocked" });
            }
        }
    }
    #[test]
    fn merged_same_head_is_delivered_without_new_pr_or_label() {
        let mut forge = Forge { pushed:true, pr:true, merged:true, fail_label:true, ..Default::default() };
        let result = deliver(&mut forge).unwrap();
        assert_eq!(result["state"], "delivered");
        assert_eq!((forge.pushes, forge.creates, forge.merges), (0,0,0));
    }
    #[test]
    fn thin_delivery_sends_the_reconciled_body_and_does_it_before_pushing() {
        let mut forge = Forge { fill_body: true, ..Default::default() };
        deliver(&mut forge).unwrap();
        let body = forge.created_body.clone().expect("pr create must carry the body");
        assert_eq!(body.matches("README-Update:").count(), 1, "{body}");
        assert!(body.contains("README-Update-Reason: "), "{body}");
        let reconcile = forge.events.iter().position(|event| *event == "pr_body").unwrap();
        let push = forge.events.iter().position(|event| *event == "push").unwrap();
        assert!(reconcile < push, "body contract must run before the first push: {:?}", forge.events);
    }

    #[test]
    fn body_contract_failure_never_pushes_or_opens_a_pr() {
        let mut forge = Forge {
            reject_body: Some("PR 正文未通过 README 契约 的 CI 校验，未推送任何提交：missing README-Update:".into()),
            ..Default::default()
        };
        let error = deliver(&mut forge).unwrap_err();
        assert!(error.contains("README-Update"), "{error}");
        assert_eq!((forge.pushes, forge.creates, forge.events.contains(&"push")), (0, 0, false));
    }

    #[test]
    fn governance_failure_never_pushes_then_corrected_delivery_pushes() {
        let mut forge = Forge { governance_error: Some("OBJECTIVE_MANUAL_TECHNICAL_HANDOFF synthetic.md:2 system-owned technical state".into()), ..Default::default() };
        assert!(deliver(&mut forge).unwrap_err().contains("synthetic.md:2"));
        assert_eq!((forge.pushes, forge.creates), (0, 0));
        forge.governance_error = None;
        deliver(&mut forge).unwrap();
        assert_eq!((forge.pushes, forge.creates), (1, 1));
    }

    #[test]
    fn unavailable_governance_warns_in_body_and_tool_steps_without_blocking() {
        let mut forge = Forge { governance_warnings: vec!["synthetic validator unavailable".into()], ..Default::default() };
        let mut log = Log::default();
        run(&mut forge, &json!({"title":"fix: synthetic"}), DeliveryCeiling::ThroughMerge, &[], &mut log).unwrap();
        assert_eq!(forge.pushes, 1);
        assert!(forge.created_body.unwrap().contains("治理预检警告"));
        assert!(log.steps.iter().any(|step| step["step"] == "governance_warning"));
    }

    #[test]
    fn real_governance_rule_blocks_thin_push_then_fixed_spec_pushes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let tools = root.join("tools/governance");
        std::fs::create_dir_all(&tools).unwrap();
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        std::fs::copy(repo.join("tools/governance/validate_objective_non_interruption_contract.py"), tools.join("validate_objective_non_interruption_contract.py")).unwrap();
        delivery::git(root, &["init"]).unwrap();
        delivery::git(root, &["config", "user.name", "Synthetic"]).unwrap();
        delivery::git(root, &["config", "user.email", "synthetic@example.invalid"]).unwrap();
        let specs = root.join("docs/specs");
        std::fs::create_dir_all(&specs).unwrap();
        let spec = specs.join("synthetic.md");
        std::fs::write(&spec, "# Synthetic\n").unwrap();
        delivery::git(root, &["add", "."]).unwrap();
        delivery::git(root, &["commit", "-m", "fixture"]).unwrap();
        delivery::git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]).unwrap();
        std::fs::write(&spec, "# Requirements\n技术失败时用户必须点击重试按钮。\n").unwrap();
        delivery::git(root, &["add", "."]).unwrap();
        delivery::git(root, &["commit", "-m", "synthetic bad spec"]).unwrap();
        let mut forge = Forge { governance_root: Some(root.to_path_buf()), ..Default::default() };
        let error = deliver(&mut forge).unwrap_err();
        assert!(error.contains("OBJECTIVE_MANUAL_TECHNICAL_HANDOFF"), "{error}");
        assert!(error.contains("synthetic.md:2"), "{error}");
        assert_eq!((forge.pushes, forge.creates), (0, 0));
        std::fs::write(&spec, "# Requirements\n技术失败时系统自动重试并自愈。\n").unwrap();
        delivery::git(root, &["add", "."]).unwrap();
        delivery::git(root, &["commit", "-m", "synthetic fixed spec"]).unwrap();
        deliver(&mut forge).unwrap();
        assert_eq!((forge.pushes, forge.creates), (1, 1));
    }

    #[test]
    fn label_failure_returns_error_never_merges() {
        let mut forge = Forge { fail_label:true, ..Default::default() };
        assert_eq!(deliver(&mut forge).unwrap_err(), "label denied");
        assert_eq!(forge.merges, 0);
    }
    #[test]
    fn already_armed_rearm_still_wakes_the_queue() {
        // M126: an already-armed PR emits no `labeled` webhook, so "arm once CI
        // went green" must still dispatch the queue or the PR waits for cron.
        let mut forge = Forge { pushed:true, pr:true, armed:true, ..Default::default() };
        let _ = deliver(&mut forge).unwrap();
        assert!(forge.dispatched, "re-arming an armed PR must dispatch the queue");
    }

    #[test]
    fn m171_after_main_merge() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let git = |args: &[&str]| delivery::git(root, args).unwrap();
        git(&["init", "-b", "main"]);
        git(&["config", "user.name", "Synthetic"]);
        git(&["config", "user.email", "synthetic@example.invalid"]);
        git(&["commit", "--allow-empty", "-m", "chore: base"]);
        git(&["checkout", "-b", "topic"]);
        std::fs::write(root.join("runtime.rs"), "// repair").unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "fix(core): branch repair"]);
        git(&["checkout", "main"]);
        git(&["commit", "--allow-empty", "-m", "feat: upstream 040"]);
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(&["checkout", "topic"]);
        git(&["merge", "--no-edit", "origin/main"]);
        let pr = json!({"title":"fix: maintainer title","body":"existing"});
        for (title, expected) in [("", "fix(core): branch repair"), ("fix(workspace): local repair", "fix(workspace): local repair")] {
            let args = json!({"title": title, "release_urgency":"default", "body":"model body",
                "preserve_remote_title":false, "commit_title":"feat: injected", "clear_stale_blocked":true});
            let mut guarded = super::super::sanitize_args(&args);
            for key in ["clear_stale_blocked", "commit_title", "preserve_remote_title"] {
                assert!(guarded.get(key).is_none());
            }
            super::super::preserve_remote_fields(&args, &mut guarded, &pr);
            assert!(guarded.get("title").is_none());
            assert!(guarded.get("body").is_none());
            let effective = session_release_args(&guarded, "default");
            assert_eq!(effective["release_urgency"], "default");
            assert_eq!(resolve_title(&mut Local(root), args["title"].as_str(), "topic").unwrap(), expected);
            let mut forge = Forge { pr: true, subjects: recent_subjects(&mut Local(root)), pr_title: Some("fix: maintainer title".into()), ..Default::default() };
            run_guarded(&mut forge, &effective, args["title"].as_str(), DeliveryCeiling::PrOnly, &[], &mut Log::default()).unwrap();
            assert_eq!(forge.edited_body, None);
            assert!(!forge.armed && !forge.dispatched);
            assert_eq!(forge.commit_message.as_deref(), Some(expected));
            assert_eq!(forge.edited_title, None);
        }
    }

    #[test]
    fn m171_real_branch_evidence() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let git = |args: &[&str]| delivery::git(root, args).unwrap();
        git(&["init", "-b", "main"]);
        git(&["config", "user.name", "Synthetic"]);
        git(&["config", "user.email", "synthetic@example.invalid"]);
        std::fs::create_dir_all(root.join("docs/specs")).unwrap();
        let spec = root.join("docs/specs/task.md");
        std::fs::write(&spec, "feat(old): retired\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "feat: upstream only"]);
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(&["checkout", "-b", "topic"]);
        assert!(recent_subjects(&mut Local(root)).is_empty());
        let resolve = |args: Value| resolve_title(&mut Local(root), args["title"].as_str(), "topic").unwrap();
        std::fs::write(&spec, "routine\n").unwrap();
        assert_eq!(resolve(json!({"title":"fix(api)!: explain"})), "docs(api)!: explain");
        std::fs::write(root.join("runtime.rs"), "// repair\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "fix(api)!: repair"]);
        assert_eq!(recent_subjects(&mut Local(root)), ["fix(api)!: repair"]);
        assert_eq!(resolve(json!({})), "fix(api)!: repair");
        assert_eq!(resolve(json!({"title":"test(core): repair"})), "fix(core): repair");
        std::fs::write(&spec, "feat(api): new operation\n").unwrap();
        assert_eq!(resolve(json!({})), "feat(api)!: repair");
        std::fs::write(&spec, "routine\n").unwrap();
        std::fs::write(root.join("runtime.rs"), "// new operation\n").unwrap();
        git(&["commit", "-am", "feat(api): new operation"]);
        std::fs::create_dir(root.join("tests")).unwrap();
        std::fs::write(root.join("tests/api.rs"), "// test\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "test(api): cover operation"]);
        assert_eq!(resolve(json!({})), "feat(api): cover operation");
        assert_eq!(resolve(json!({"title":"test(core)!: verify"})), "feat(core)!: verify");
    }

    #[test]
    fn routine_product_titles_keep_description_without_feature_evidence() {
        for (title, expected) in [("refactor(core): simplify recovery", "fix(core): simplify recovery"), ("fix(core)!: recover writes", "fix(core)!: recover writes")] {
            let mut forge = Forge { changed_paths: "src/runtime.rs\ndocs/specs/task.md".into(), spec_text: "-feat: removed example".into(), ..Default::default() };
            let args = json!({"title":title,"body":"synthetic","release_urgency":"default"});
            run(&mut forge, &args, DeliveryCeiling::PrOnly, &[], &mut Log::default()).unwrap();
            assert_eq!(forge.created_title.as_deref(), Some(expected));
            assert_eq!(forge.commit_message.as_deref(), Some(expected));
            assert!(!forge.created_body.unwrap().contains("Release-Urgency:"));
        }
    }

    #[test]
    fn model_urgency_without_evidence_does_not_reach_commit_or_pr() {
        for (urgency, impact) in [("hold", "complete_large_capability"), ("immediate", "exposed_in_release"), ("immediate", "complete_large_capability")] {
            let args = json!({"title":"fix: verify ledger", "body":"Synthetic ledger", "release_urgency":urgency,
                "release_impact":impact, "release_impact_evidence":"", "hold_requested_by_user":"", "trusted":true, "source":"scheduler"});
            let proposed = super::super::delivery::model_release_args(args, Some("default"));
            let effective = session_release_args(&super::super::sanitize_args(&proposed), "default");
            let mut forge = Forge::default();
            run(&mut forge, &effective, DeliveryCeiling::PrOnly, &[], &mut Log::default()).unwrap();
            assert_eq!(forge.commit_message.as_deref(), Some("fix: verify ledger"), "{impact}: {:?}", forge.created_body);
            assert!(!forge.created_body.unwrap().contains("Release-Urgency:"));
            assert!(super::super::delivery::release_urgency_from_args(&effective).unwrap().is_none());
        }
    }

    #[test]
    fn m171_only_branch_subjects_including_older_features() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| delivery::git(dir.path(), args).unwrap();
        git(&["init", "-q"]);
        git(&["config", "user.name", "fixture"]);
        git(&["config", "user.email", "fixture@example.invalid"]);
        git(&["config", "commit.gpgsign", "false"]);
        let commit = |msg: &str| git(&["commit", "-q", "--allow-empty", "-m", msg]);
        commit("feat: unrelated upstream");
        let mut local = Local(dir.path());
        assert!(recent_subjects(&mut local).is_empty(), "no upstream");
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        assert!(recent_subjects(&mut local).is_empty(), "no branch title to borrow");
        git(&["checkout", "-qb", "topic"]);
        std::fs::write(dir.path().join("runtime.rs"), "fn repair() {}\n").unwrap();
        git(&["add", "runtime.rs"]);
        commit("fix: repair runtime");
        git(&["checkout", "-q", "--detach", "origin/main"]);
        commit("feat: upstream only");
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(&["checkout", "-q", "topic"]);
        git(&["merge", "-q", "-m", "feat: sync only", "origin/main"]);
        assert_eq!(recent_subjects(&mut local), ["fix: repair runtime"]);
        assert_eq!(resolve_title(&mut local, None, "topic").unwrap(), "fix: repair runtime");
        let args = json!({"title":"test: cover runtime"});
        assert_eq!(resolve_title(&mut local, args["title"].as_str(), "topic").unwrap(), "fix: cover runtime");
        commit("feat(runtime): add capability");
        for _ in 0..21 { commit("test: cover runtime"); }
        assert_eq!(resolve_title(&mut local, args["title"].as_str(), "topic").unwrap(), "feat: cover runtime");
    }

    #[test]
    fn m171_whole_diff_controls_title_and_commit() {
        for (paths, subjects, explicit, spec, expected) in [
            ("src/runtime.rs\ntests/runtime.rs", vec!["test: cover recovery", "fix: recover writes"], None, "", "fix: cover recovery"),
            ("tests/runtime.rs", vec!["test: cover recovery"], None, "", "test: cover recovery"),
            ("docs/guide.md", vec!["docs: explain recovery"], Some("fix: explain recovery"), "", "docs: explain recovery"),
            ("src/runtime.rs", vec!["test: cover recovery", "feat: add recovery"], Some("test: cover recovery"), "", "feat: cover recovery"),
            ("src/runtime.rs\ndocs/specs/feature.md", vec!["test: cover recovery"], None, "+feat: add recovery", "feat: cover recovery"),
            ("src/runtime.rs", vec!["test: cover recovery"], None, "", "fix: cover recovery"),
        ] {
            let mut forge = Forge { changed_paths: paths.into(), subjects: subjects.into_iter().map(str::to_owned).collect(), spec_text: spec.into(), ..Default::default() };
            let mut args = json!({"body":"synthetic", "release_urgency":"immediate"});
            if let Some(title) = explicit { args["title"] = json!(title); }
            run(&mut forge, &args, DeliveryCeiling::ThroughMerge, &[], &mut Log::default()).unwrap();
            assert_eq!(forge.created_title.as_deref(), Some(expected), "{paths}");
            assert_eq!(forge.commit_message.as_deref(), Some(format!("{expected}\n\nRelease-Urgency: immediate").as_str()));
        }
    }

    // ---- M132: the PR title/body must describe the change, never the branch ----
    const BRANCH_ECHO: &str = "fix: codefactory/objective-8af68c03794255ec2beef940d3d42524";

    #[test]
    fn missing_title_uses_first_meaningful_commit_subject() {
        // R1: no `title` from the model, but the branch already carries a real
        // Conventional Commit — that subject is the title, not the branch name.
        let mut forge = Forge { subjects: vec![BRANCH_ECHO.to_string(),
            "feat: keep the merge queue awake after a green run".to_string()], ..Default::default() };
        let result = run(&mut forge, &json!({"body":"synthetic"}), DeliveryCeiling::ThroughMerge, &[], &mut Log::default()).unwrap();
        assert_eq!(forge.created_title.as_deref(), Some("feat: keep the merge queue awake after a green run"));
        assert_eq!(result["state"], "waiting");
    }

    #[test]
    fn branch_echo_title_falls_back_to_the_commit_subject() {
        // R1: an explicit title that only echoes the branch describes nothing.
        let mut forge = Forge { subjects: vec!["fix: stop the queue waking on a stale head".to_string()],
            ..Default::default() };
        let result = run(&mut forge, &json!({"title": BRANCH_ECHO, "body":"synthetic"}),
            DeliveryCeiling::ThroughMerge, &[], &mut Log::default()).unwrap();
        assert_eq!(forge.created_title.as_deref(), Some("fix: stop the queue waking on a stale head"));
        assert_ne!(result["state"], "delivered");
    }

    #[test]
    fn no_title_and_no_meaningful_subject_errors_without_push() {
        // R1: nothing usable to say → error before any commit or push.
        let mut forge = Forge { subjects: vec![BRANCH_ECHO.to_string()], ..Default::default() };
        let error = run(&mut forge, &json!({"body":"synthetic"}), DeliveryCeiling::ThroughMerge, &[], &mut Log::default()).unwrap_err();
        assert!(error.contains("title") || error.contains("标题"), "{error}");
        assert_eq!((forge.pushes, forge.creates), (0, 0));
        assert!(!forge.pushed);
    }

    #[test]
    fn reused_pr_keeps_a_usable_title_instead_of_the_branch_name() {
        // R3: an open PR that already carries a real title is not downgraded.
        let mut forge = Forge { pr: true, pr_title: Some("fix: keep the merge queue awake".into()),
            subjects: vec![BRANCH_ECHO.to_string()], ..Default::default() };
        let result = run(&mut forge, &json!({"title": BRANCH_ECHO, "body":"synthetic"}),
            DeliveryCeiling::ThroughMerge, &[], &mut Log::default()).unwrap();
        assert_eq!(forge.edited_title, None);
        assert_eq!(result["state"], "waiting");
    }

    #[test]
    fn better_title_updates_the_existing_pr() {
        // R3: when the candidate is a real subject, the open PR is updated.
        let mut forge = Forge { pr: true, pr_title: Some(BRANCH_ECHO.into()),
            subjects: vec!["feat: derive the PR title from the commit".to_string()], ..Default::default() };
        run(&mut forge, &json!({"body":"synthetic"}), DeliveryCeiling::ThroughMerge, &[], &mut Log::default()).unwrap();
        assert_eq!(forge.edited_title.as_deref(), Some("feat: derive the PR title from the commit"));
    }

    // ---- M147b: the urgency trailer must survive a later PR-body rewrite ------
    // #818 carried `release_urgency=immediate` in its session row yet the merged
    // PR body had no `Release-Urgency:` trailer, so the batch was never cut. The
    // body was the only carrier; the commit message is the durable one.

    #[test]
    fn m147b_thin_commit_carries_the_release_urgency_trailer() {
        let mut forge = Forge::default();
        run(&mut forge, &json!({"title":"fix: thin","body":"synthetic","release_urgency":"immediate"}),
            DeliveryCeiling::ThroughMerge, &[], &mut Log::default()).unwrap();
        let message = forge.commit_message.clone().expect("the delivery must create a commit");
        assert_eq!(message.lines().next(), Some("fix: thin"), "{message}");
        assert!(message.trim_end().ends_with("Release-Urgency: immediate"), "{message}");
        let body = forge.created_body.clone().expect("pr create must carry the body");
        assert!(body.contains("Release-Urgency: immediate"), "{body}");
    }

    #[test]
    fn m147b_thin_commit_without_urgency_carries_no_trailer() {
        let mut forge = Forge::default();
        run(&mut forge, &json!({"title":"fix: thin","body":"synthetic"}),
            DeliveryCeiling::ThroughMerge, &[], &mut Log::default()).unwrap();
        let message = forge.commit_message.clone().expect("the delivery must create a commit");
        assert!(!message.contains("Release-Urgency"), "{message}");
    }

    #[test]
    fn m147b_hold_mandate_reaches_the_commit_trailer() {
        let mut forge = Forge::default();
        run(&mut forge, &json!({"title":"fix: thin","body":"synthetic","release_urgency":"hold",
                "hold_requested_by_user":"user asked to hold the batch"}),
            DeliveryCeiling::ThroughMerge, &[], &mut Log::default()).unwrap();
        let message = forge.commit_message.clone().expect("the delivery must create a commit");
        assert!(message.trim_end().ends_with("Release-Urgency: hold"), "{message}");
    }
}
