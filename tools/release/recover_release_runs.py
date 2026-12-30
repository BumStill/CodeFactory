#!/usr/bin/env python3
"""Recover infrastructure-cancelled Release and pre-tag main Desktop Acceptance runs.

Why this exists alongside ``workflow_run``:
GitHub Actions suppresses cascading ``workflow_run`` events for workflows
dispatched using ``GITHUB_TOKEN`` (which ``auto-release.yml`` uses to dispatch
``release.yml``), and ``workflow_run`` events can also be delayed or dropped.
Running one unified recovery engine across ``workflow_run`` (``auto_workflow_run``),
``schedule`` (``auto_schedule``), and explicit operator ``workflow_dispatch``
(``manual_dispatch``) closes that gap while preserving every safety boundary:

- Strictly distinguishes automatic vs manual triggers in output and logs.
- Never cuts a new tag, dispatches a new workflow, or publishes a release; the
  only mutation allowed is ``gh run rerun <run_id> --repo <repo> --failed``.
- Never retries product failures: every red job must be positively classified
  as infrastructure-only by ``tools/release/classify_ci_infra.py``.
- Enforces the finite attempt budget (``max(live_attempt, min_attempt) < max_attempts``,
  default 3) across every trigger mode, preventing delayed-event budget bypass.
- Re-reads live run state right before calling ``gh run rerun`` to prevent
  re-entrancy races when another trigger already restarted the run.
- Never revives an older tag once a newer semver git tag or newer semver
  Release run exists, defers Release recovery while ``auto-release.yml`` is
  actively running on ``main``, and enforces the bounded lookback window across
  both scans and explicit ``--run-id`` invocations.
- Least-privilege boundary: ``release-recover.yml`` keeps ``contents: read`` and
  ``actions: write`` without adding ``checks: read``, so check-run annotations
  are intentionally not fetched (jobs marked ``conclusion: failure`` with zero
  steps fail closed rather than broadening workflow token scope).
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
import time
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import classify_ci_infra  # noqa: E402

RELEASE_WORKFLOW_PATH = ".github/workflows/release.yml"
AUTO_RELEASE_WORKFLOW_PATH = ".github/workflows/auto-release.yml"
ACCEPTANCE_WORKFLOW_PATH = ".github/workflows/lock-independent-desktop-acceptance.yml"

ALLOWED_RECOVERY_WORKFLOWS = frozenset({
    RELEASE_WORKFLOW_PATH,
    ACCEPTANCE_WORKFLOW_PATH,
})

ACTIVE_STATUSES = frozenset({
    "queued",
    "in_progress",
    "waiting",
    "requested",
    "pending",
})

RECOVERABLE_CONCLUSIONS = frozenset({
    "failure",
    "cancelled",
    "timed_out",
})

RED_JOB_CONCLUSIONS = frozenset({
    "failure",
    "cancelled",
    "timed_out",
    "startup_failure",
})

RELEASE_TITLE_RE = re.compile(r"^Release (v(\d+)\.(\d+)\.(\d+))$")
TAG_REF_RE = re.compile(r"^(?:refs/tags/)?v(\d+)\.(\d+)\.(\d+)$")
REPO_RE = re.compile(r"^[\w.-]+/[\w.-]+$")
SHA_RE = re.compile(r"^[0-9a-f]{40}$")


def parse_semver_tag(raw: str | None) -> tuple[int, int, int] | None:
    if not isinstance(raw, str):
        return None
    match = TAG_REF_RE.fullmatch(raw.strip())
    if not match:
        return None
    return (int(match.group(1)), int(match.group(2)), int(match.group(3)))


def parse_release_tag(display_title: str | None) -> tuple[str, tuple[int, int, int]] | None:
    if not isinstance(display_title, str):
        return None
    match = RELEASE_TITLE_RE.fullmatch(display_title.strip())
    if not match:
        return None
    tag = match.group(1)
    semver = (int(match.group(2)), int(match.group(3)), int(match.group(4)))
    return tag, semver


def highest_semver_from_refs(tag_refs: list[dict[str, Any]]) -> tuple[int, int, int] | None:
    highest: tuple[int, int, int] | None = None
    for entry in tag_refs:
        if not isinstance(entry, dict):
            continue
        semver = parse_semver_tag(entry.get("ref"))
        if semver is not None and (highest is None or semver > highest):
            highest = semver
    return highest


def has_active_auto_release(auto_release_runs: list[dict[str, Any]]) -> bool:
    for run in auto_release_runs:
        if (
            isinstance(run, dict)
            and run.get("path") == AUTO_RELEASE_WORKFLOW_PATH
            and run.get("head_branch") == "main"
            and str(run.get("status") or "") in ACTIVE_STATUSES
        ):
            return True
    return False


def parse_iso_utc(raw: str | None) -> datetime | None:
    if not isinstance(raw, str) or not raw.strip():
        return None
    text = raw.strip()
    if text.endswith("Z"):
        text = text[:-1] + "+00:00"
    try:
        dt = datetime.fromisoformat(text)
    except ValueError:
        return None
    if dt.tzinfo is None:
        return None
    return dt.astimezone(timezone.utc)


def is_within_lookback(timestamp_iso: str | None, now_utc: datetime, max_age_hours: float) -> bool:
    if max_age_hours <= 0:
        return False
    dt = parse_iso_utc(timestamp_iso)
    if dt is None:
        return False
    age = now_utc - dt
    if age < timedelta(minutes=-5):
        # Reject absurd future timestamps fail-closed.
        return False
    return age <= timedelta(hours=max_age_hours)


def _run_sort_key(run: dict[str, Any]) -> tuple[datetime, int]:
    created = parse_iso_utc(run.get("created_at")) or datetime(1970, 1, 1, tzinfo=timezone.utc)
    run_id = run.get("id")
    return created, run_id if type(run_id) is int else -1


def _is_valid_release_branch(run: dict[str, Any], tag: str) -> bool:
    branch = run.get("head_branch")
    return branch == "main" or branch == tag


def select_release_recovery_candidates(
    runs: list[dict[str, Any]],
    *,
    now_utc: datetime,
    max_age_hours: float = 24.0,
    max_attempts: int = 3,
    highest_git_tag: tuple[int, int, int] | None = None,
    auto_release_active: bool = False,
) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
    """Select eligible ``release.yml`` runs for automatic/scan recovery.

    Returns ``(selected_runs, skipped_records)``.
    """
    skipped: list[dict[str, Any]] = []
    by_semver: dict[tuple[int, int, int], list[tuple[str, dict[str, Any]]]] = {}

    for run in runs:
        if not isinstance(run, dict) or type(run.get("id")) is not int:
            continue
        if run.get("path") != RELEASE_WORKFLOW_PATH:
            skipped.append({"run_id": run["id"], "workflow": run.get("path"), "reason": "wrong_workflow"})
            continue
        parsed = parse_release_tag(run.get("display_title"))
        if parsed is None:
            skipped.append({"run_id": run["id"], "workflow": RELEASE_WORKFLOW_PATH, "reason": "unrecognized_release_title"})
            continue
        tag, semver = parsed
        if not _is_valid_release_branch(run, tag):
            skipped.append({"run_id": run["id"], "workflow": RELEASE_WORKFLOW_PATH, "tag": tag, "reason": "disallowed_branch"})
            continue
        by_semver.setdefault(semver, []).append((tag, run))

    if not by_semver:
        return [], skipped

    highest_run_semver = max(by_semver.keys())
    highest_semver = max(highest_run_semver, highest_git_tag) if highest_git_tag is not None else highest_run_semver
    selected: list[dict[str, Any]] = []

    for semver in sorted(by_semver.keys(), reverse=True):
        entries = sorted(by_semver[semver], key=lambda item: _run_sort_key(item[1]), reverse=True)
        newest_tag, newest_run = entries[0]
        for older_tag, older_run in entries[1:]:
            skipped.append({
                "run_id": older_run["id"],
                "workflow": RELEASE_WORKFLOW_PATH,
                "tag": older_tag,
                "reason": "superseded_same_tag",
            })

        if semver < highest_semver:
            if newest_run.get("conclusion") != "success":
                skipped.append({
                    "run_id": newest_run["id"],
                    "workflow": RELEASE_WORKFLOW_PATH,
                    "tag": newest_tag,
                    "reason": "superseded_by_newer_tag",
                })
            continue

        status = str(newest_run.get("status") or "")
        conclusion = str(newest_run.get("conclusion") or "")
        attempt = newest_run.get("run_attempt")
        if status != "completed":
            skipped.append({
                "run_id": newest_run["id"],
                "workflow": RELEASE_WORKFLOW_PATH,
                "tag": newest_tag,
                "reason": "already_running" if status in ACTIVE_STATUSES else f"non_completed_status:{status}",
            })
            continue
        if conclusion == "success":
            continue
        if conclusion not in RECOVERABLE_CONCLUSIONS:
            skipped.append({
                "run_id": newest_run["id"],
                "workflow": RELEASE_WORKFLOW_PATH,
                "tag": newest_tag,
                "reason": f"non_recoverable_conclusion:{conclusion}",
            })
            continue
        ts = newest_run.get("updated_at") or newest_run.get("created_at")
        if not is_within_lookback(ts, now_utc, max_age_hours):
            skipped.append({
                "run_id": newest_run["id"],
                "workflow": RELEASE_WORKFLOW_PATH,
                "tag": newest_tag,
                "reason": "outside_lookback_window",
            })
            continue
        if auto_release_active:
            skipped.append({
                "run_id": newest_run["id"],
                "workflow": RELEASE_WORKFLOW_PATH,
                "tag": newest_tag,
                "reason": "deferred_auto_release_active",
            })
            continue
        if type(attempt) is not int or attempt < 1 or attempt >= max_attempts:
            skipped.append({
                "run_id": newest_run["id"],
                "workflow": RELEASE_WORKFLOW_PATH,
                "tag": newest_tag,
                "run_attempt": attempt,
                "reason": "budget_exhausted",
            })
            continue
        selected.append(newest_run)

    return selected, skipped


def select_pretag_acceptance_candidates(
    auto_release_runs: list[dict[str, Any]],
    acceptance_runs: list[dict[str, Any]],
    *,
    main_head_sha: str,
    now_utc: datetime,
    max_age_hours: float = 24.0,
    max_attempts: int = 3,
) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
    """Select an infra-failed main Desktop Acceptance run while Auto Release waits on exact main HEAD."""
    skipped: list[dict[str, Any]] = []
    if not SHA_RE.fullmatch(main_head_sha or ""):
        return [], [{"reason": "invalid_main_head_sha"}]

    active_auto = [
        r
        for r in auto_release_runs
        if isinstance(r, dict)
        and r.get("path") == AUTO_RELEASE_WORKFLOW_PATH
        and r.get("head_branch") == "main"
        and r.get("head_sha") == main_head_sha
        and str(r.get("status") or "") in ACTIVE_STATUSES
    ]
    if not active_auto:
        return [], [{"reason": "no_active_auto_release_on_main_head"}]

    matching_acc = [
        r
        for r in acceptance_runs
        if isinstance(r, dict)
        and type(r.get("id")) is int
        and r.get("path") == ACCEPTANCE_WORKFLOW_PATH
        and r.get("head_branch") == "main"
        and r.get("event") == "push"
        and r.get("head_sha") == main_head_sha
    ]
    if not matching_acc:
        return [], [{"reason": "no_main_acceptance_run_for_head"}]

    matching_acc.sort(key=_run_sort_key, reverse=True)
    newest = matching_acc[0]
    status = str(newest.get("status") or "")
    conclusion = str(newest.get("conclusion") or "")
    attempt = newest.get("run_attempt")

    if status != "completed":
        skipped.append({
            "run_id": newest["id"],
            "workflow": ACCEPTANCE_WORKFLOW_PATH,
            "reason": "already_running" if status in ACTIVE_STATUSES else f"non_completed_status:{status}",
        })
        return [], skipped
    if conclusion == "success":
        return [], skipped
    if conclusion not in RECOVERABLE_CONCLUSIONS:
        skipped.append({
            "run_id": newest["id"],
            "workflow": ACCEPTANCE_WORKFLOW_PATH,
            "reason": f"non_recoverable_conclusion:{conclusion}",
        })
        return [], skipped
    ts = newest.get("updated_at") or newest.get("created_at")
    if not is_within_lookback(ts, now_utc, max_age_hours):
        skipped.append({
            "run_id": newest["id"],
            "workflow": ACCEPTANCE_WORKFLOW_PATH,
            "reason": "outside_lookback_window",
        })
        return [], skipped
    if type(attempt) is not int or attempt < 1 or attempt >= max_attempts:
        skipped.append({
            "run_id": newest["id"],
            "workflow": ACCEPTANCE_WORKFLOW_PATH,
            "run_attempt": attempt,
            "reason": "budget_exhausted",
        })
        return [], skipped

    return [newest], skipped


def _run_gh(args: list[str], *, retries: int = 3, retry_sleep: float = 0.0) -> tuple[int, str, str]:
    last_rc = 1
    last_out = ""
    last_err = ""
    for attempt in range(1, max(1, retries) + 1):
        try:
            proc = subprocess.run(
                ["gh", *args],
                capture_output=True,
                text=True,
                encoding="utf-8",
                timeout=30,
            )
            last_rc, last_out, last_err = proc.returncode, proc.stdout, proc.stderr
        except subprocess.TimeoutExpired:
            last_rc, last_out, last_err = 124, "", f"gh {' '.join(args)} timed out after 30s"
        if last_rc == 0:
            return last_rc, last_out, last_err
        if attempt < retries and retry_sleep > 0:
            time.sleep(retry_sleep * attempt)
    return last_rc, last_out, last_err


def _gh_api_json(endpoint: str, *, retries: int = 3, retry_sleep: float = 0.0) -> Any:
    rc, out, err = _run_gh(["api", endpoint], retries=retries, retry_sleep=retry_sleep)
    if rc != 0:
        raise RuntimeError(f"gh api {endpoint} failed (rc={rc}): {err.strip()}")
    try:
        return json.loads(out)
    except json.JSONDecodeError as exc:
        raise RuntimeError(f"gh api {endpoint} returned invalid JSON: {exc}") from exc


def _gh_api_dict(endpoint: str, *, retries: int = 3, retry_sleep: float = 0.0) -> dict[str, Any]:
    doc = _gh_api_json(endpoint, retries=retries, retry_sleep=retry_sleep)
    if not isinstance(doc, dict):
        raise RuntimeError(f"gh api {endpoint} returned non-object JSON")
    return doc


def _gh_api_list(endpoint: str, *, retries: int = 3, retry_sleep: float = 0.0) -> list[dict[str, Any]]:
    doc = _gh_api_json(endpoint, retries=retries, retry_sleep=retry_sleep)
    if not isinstance(doc, list):
        raise RuntimeError(f"gh api {endpoint} returned non-list JSON")
    return [item for item in doc if isinstance(item, dict)]


def _normalize_job(job: dict[str, Any]) -> dict[str, Any]:
    steps_raw = job.get("steps")
    steps = []
    if isinstance(steps_raw, list):
        for step in steps_raw:
            if isinstance(step, dict):
                steps.append({
                    "name": step.get("name") or "",
                    "conclusion": step.get("conclusion") or "",
                })
    return {
        "name": job.get("name") or "",
        "conclusion": job.get("conclusion") or "",
        "startedAt": job.get("startedAt") or job.get("started_at") or "",
        "steps": steps,
    }


def _fetch_release_guards(
    repo: str,
    *,
    api_retries: int,
    retry_sleep: float,
) -> tuple[list[dict[str, Any]], list[dict[str, Any]], tuple[int, int, int] | None, bool]:
    """Fetch recent release runs, auto-release runs, highest git semver tag, and auto-release activity."""
    rel_doc = _gh_api_dict(
        f"repos/{repo}/actions/workflows/release.yml/runs?per_page=30",
        retries=api_retries,
        retry_sleep=retry_sleep,
    )
    rel_runs = rel_doc.get("workflow_runs")
    if not isinstance(rel_runs, list):
        raise RuntimeError("release.yml runs response missing workflow_runs list")

    auto_doc = _gh_api_dict(
        f"repos/{repo}/actions/workflows/auto-release.yml/runs?branch=main&per_page=10",
        retries=api_retries,
        retry_sleep=retry_sleep,
    )
    auto_runs = auto_doc.get("workflow_runs")
    if not isinstance(auto_runs, list):
        raise RuntimeError("auto-release.yml runs response missing workflow_runs list")

    tag_refs = _gh_api_list(
        f"repos/{repo}/git/matching-refs/tags/v",
        retries=api_retries,
        retry_sleep=retry_sleep,
    )
    highest_git_tag = highest_semver_from_refs(tag_refs)
    auto_active = has_active_auto_release(auto_runs)
    return rel_runs, auto_runs, highest_git_tag, auto_active


def _highest_release_semver(
    rel_runs: list[dict[str, Any]],
    highest_git_tag: tuple[int, int, int] | None,
) -> tuple[int, int, int] | None:
    highest = highest_git_tag
    for run in rel_runs:
        if not isinstance(run, dict) or run.get("path") != RELEASE_WORKFLOW_PATH:
            continue
        parsed = parse_release_tag(run.get("display_title"))
        if parsed is None:
            continue
        tag, semver = parsed
        if not _is_valid_release_branch(run, tag):
            continue
        if highest is None or semver > highest:
            highest = semver
    return highest


def _has_newer_run_for_same_tag(rel_runs: list[dict[str, Any]], target_run: dict[str, Any], tag: str) -> bool:
    target_key = _run_sort_key(target_run)
    target_id = target_run.get("id")
    for run in rel_runs:
        if not isinstance(run, dict) or run.get("id") == target_id:
            continue
        if run.get("path") != RELEASE_WORKFLOW_PATH:
            continue
        parsed = parse_release_tag(run.get("display_title"))
        if parsed is None or parsed[0] != tag or not _is_valid_release_branch(run, tag):
            continue
        if _run_sort_key(run) > target_key:
            return True
    return False


def evaluate_and_recover_run(
    *,
    repo: str,
    run_id: int,
    trigger_mode: str,
    max_attempts: int,
    dry_run: bool,
    now_utc: datetime,
    max_age_hours: float = 24.0,
    min_attempt: int | None = None,
    rel_runs: list[dict[str, Any]] | None = None,
    highest_git_tag: tuple[int, int, int] | None = None,
    auto_release_active: bool = False,
    enforce_workflow_allowlist: bool = True,
    api_retries: int = 3,
    retry_sleep: float = 0.0,
) -> tuple[dict[str, Any], int]:
    """Live-verify one run, classify red jobs via classify_ci_infra, and rerun if infra-only.

    Returns ``(record, exit_code)``.
    """
    run_doc = _gh_api_dict(
        f"repos/{repo}/actions/runs/{run_id}",
        retries=api_retries,
        retry_sleep=retry_sleep,
    )
    workflow_path = str(run_doc.get("path") or "")
    head_branch = str(run_doc.get("head_branch") or "")
    display_title = str(run_doc.get("display_title") or "")
    status = str(run_doc.get("status") or "")
    conclusion = str(run_doc.get("conclusion") or "")
    live_attempt = run_doc.get("run_attempt")
    effective_attempt: int | None = live_attempt if type(live_attempt) is int else None
    if effective_attempt is not None and min_attempt is not None:
        effective_attempt = max(effective_attempt, min_attempt)

    base_record: dict[str, Any] = {
        "run_id": run_id,
        "workflow": workflow_path,
        "display_title": display_title,
        "head_branch": head_branch,
        "run_attempt": live_attempt,
        "effective_attempt": effective_attempt,
        "max_attempts": max_attempts,
        "trigger_mode": trigger_mode,
    }

    if enforce_workflow_allowlist and workflow_path not in ALLOWED_RECOVERY_WORKFLOWS:
        return {**base_record, "action": "rejected", "reason": f"disallowed_workflow:{workflow_path}"}, 1

    parsed_release: tuple[str, tuple[int, int, int]] | None = None
    if workflow_path == RELEASE_WORKFLOW_PATH:
        parsed_release = parse_release_tag(display_title)
        if parsed_release is None:
            return {**base_record, "action": "rejected", "reason": "unrecognized_release_title"}, 1
        tag, semver = parsed_release
        if not _is_valid_release_branch(run_doc, tag):
            return {**base_record, "action": "rejected", "reason": f"disallowed_branch:{head_branch}"}, 1
    elif workflow_path == ACCEPTANCE_WORKFLOW_PATH:
        if head_branch != "main" or run_doc.get("event") != "push":
            return {**base_record, "action": "rejected", "reason": "acceptance_requires_main_push"}, 1

    if status != "completed":
        reason = "already_running" if status in ACTIVE_STATUSES else f"non_completed_status:{status}"
        return {**base_record, "action": "skipped", "reason": reason}, 0

    if conclusion == "success":
        return {**base_record, "action": "skipped", "reason": "already_succeeded"}, 0

    if conclusion not in RECOVERABLE_CONCLUSIONS:
        return {**base_record, "action": "skipped", "reason": f"non_recoverable_conclusion:{conclusion}"}, 0

    ts = run_doc.get("updated_at") or run_doc.get("created_at")
    if not is_within_lookback(ts, now_utc, max_age_hours):
        rc = 1 if trigger_mode == "manual_dispatch" else 0
        action = "rejected" if rc else "skipped"
        return {**base_record, "action": action, "reason": "outside_lookback_window"}, rc

    if parsed_release is not None:
        tag, semver = parsed_release
        highest_semver = _highest_release_semver(rel_runs or [], highest_git_tag)
        if highest_semver is not None and semver < highest_semver:
            rc = 1 if trigger_mode == "manual_dispatch" else 0
            action = "rejected" if rc else "skipped"
            return {**base_record, "action": action, "tag": tag, "reason": "superseded_by_newer_tag"}, rc
        if rel_runs and _has_newer_run_for_same_tag(rel_runs, run_doc, tag):
            rc = 1 if trigger_mode == "manual_dispatch" else 0
            action = "rejected" if rc else "skipped"
            return {**base_record, "action": action, "tag": tag, "reason": "superseded_same_tag"}, rc
        if auto_release_active:
            return {**base_record, "action": "skipped", "tag": tag, "reason": "deferred_auto_release_active"}, 0

    if effective_attempt is None or effective_attempt < 1 or effective_attempt >= max_attempts:
        print(
            f"::error::[{trigger_mode}] Release run {run_id} exhausted its two infrastructure retries; "
            f"recovery failed and the Draft remains unpublished (attempt {effective_attempt}/{max_attempts}). "
            "系统自动重试/自愈预算已耗尽。",
            file=sys.stderr,
        )
        return {**base_record, "action": "budget_exhausted", "reason": "attempt_budget_exhausted"}, 1

    jobs_doc = _gh_api_dict(
        f"repos/{repo}/actions/runs/{run_id}/jobs?per_page=100",
        retries=api_retries,
        retry_sleep=retry_sleep,
    )
    raw_jobs = jobs_doc.get("jobs")
    if not isinstance(raw_jobs, list):
        return {**base_record, "action": "error", "reason": "missing_jobs_list"}, 1
    total_count = jobs_doc.get("total_count")
    if type(total_count) is int and total_count > len(raw_jobs):
        return {
            **base_record,
            "action": "error",
            "reason": f"jobs_truncated:{len(raw_jobs)}/{total_count}",
        }, 1

    normalized_jobs = [_normalize_job(j) for j in raw_jobs if isinstance(j, dict)]
    red_jobs = [j["name"] for j in normalized_jobs if j["conclusion"].lower() in RED_JOB_CONCLUSIONS and j["name"]]
    if not red_jobs:
        return {**base_record, "action": "skipped", "reason": "no_red_jobs"}, 0

    checks = [
        {"name": j["name"], "conclusion": j["conclusion"], "startedAt": j["startedAt"]}
        for j in normalized_jobs
        if j["name"]
    ]
    payload = {
        "checks": checks,
        "runs": [{"run_id": run_id, "jobs": {"jobs": normalized_jobs}}],
        "retry_run_ids": [run_id],
        "required": red_jobs,
        "infra_retries_used": 0,
        "max_infra_retries": 1,
    }
    decision = classify_ci_infra.classify(payload)
    verdict = decision.get("decision")
    reason = str(decision.get("reason") or "")

    if verdict != "retry_infra":
        print(
            f"::warning::[{trigger_mode}] {reason} -- leaving release run {run_id} red; "
            "a real failure must not be rerun away",
            file=sys.stderr,
        )
        return {
            **base_record,
            "action": "not_retried_real_failure",
            "classifier_decision": verdict,
            "reason": reason,
            "red_jobs": red_jobs,
        }, 0

    if dry_run:
        return {
            **base_record,
            "action": "dry_run_would_rerun",
            "classifier_decision": verdict,
            "reason": reason,
            "red_jobs": red_jobs,
        }, 0

    rc, _, err = _run_gh(["run", "rerun", str(run_id), "--repo", repo, "--failed"], retries=1)
    if rc != 0:
        print(
            f"::error::[{trigger_mode}] run {run_id} failed for infrastructure reasons ({reason}) "
            f"but the rerun request was rejected: {err.strip()}",
            file=sys.stderr,
        )
        return {
            **base_record,
            "action": "rerun_rejected",
            "classifier_decision": verdict,
            "reason": reason,
            "stderr": err.strip(),
        }, 1

    print(
        f"::warning::[{trigger_mode}] {reason} -- reran the failed jobs of release run {run_id} "
        f"(attempt {effective_attempt} of {max_attempts})",
        file=sys.stderr,
    )
    return {
        **base_record,
        "action": "rerun_failed",
        "classifier_decision": verdict,
        "reason": reason,
        "red_jobs": red_jobs,
    }, 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", required=True, help="GitHub owner/repo")
    parser.add_argument(
        "--trigger-mode",
        required=True,
        choices=("auto_workflow_run", "auto_schedule", "manual_dispatch"),
    )
    parser.add_argument("--run-id", type=int, default=None, help="Specific run ID to inspect/recover")
    parser.add_argument(
        "--min-attempt",
        type=int,
        default=None,
        help="Optional floor for attempt count (e.g. from workflow_run event)",
    )
    parser.add_argument("--max-attempts", type=int, default=3)
    parser.add_argument("--max-age-hours", type=float, default=24.0)
    parser.add_argument("--dry-run", action="store_true")
    parser.add_argument("--now", default=None, help="Override UTC ISO timestamp for deterministic tests")
    parser.add_argument("--api-retries", type=int, default=3)
    parser.add_argument("--retry-sleep", type=float, default=0.0)
    args = parser.parse_args(argv)

    if not REPO_RE.fullmatch(args.repo):
        print(f"::error::invalid repo format: {args.repo}", file=sys.stderr)
        return 2
    if args.max_attempts < 1:
        print("::error::--max-attempts must be >= 1", file=sys.stderr)
        return 2
    if args.min_attempt is not None and args.min_attempt < 1:
        print("::error::--min-attempt must be >= 1", file=sys.stderr)
        return 2

    if args.now:
        now_utc = parse_iso_utc(args.now)
        if now_utc is None:
            print(f"::error::invalid --now timestamp: {args.now}", file=sys.stderr)
            return 2
    else:
        now_utc = datetime.now(timezone.utc)

    actions: list[dict[str, Any]] = []
    skipped: list[dict[str, Any]] = []
    exit_code = 0

    try:
        if args.run_id is not None:
            if args.run_id <= 0:
                print(f"::error::invalid --run-id: {args.run_id}", file=sys.stderr)
                return 2
            rel_runs, _, highest_git_tag, auto_active = _fetch_release_guards(
                args.repo,
                api_retries=args.api_retries,
                retry_sleep=args.retry_sleep,
            )
            record, rc = evaluate_and_recover_run(
                repo=args.repo,
                run_id=args.run_id,
                trigger_mode=args.trigger_mode,
                max_attempts=args.max_attempts,
                dry_run=args.dry_run,
                now_utc=now_utc,
                max_age_hours=args.max_age_hours,
                min_attempt=args.min_attempt,
                rel_runs=rel_runs,
                highest_git_tag=highest_git_tag,
                auto_release_active=auto_active,
                api_retries=args.api_retries,
                retry_sleep=args.retry_sleep,
            )
            actions.append(record)
            exit_code = max(exit_code, rc)
        else:
            main_ref = _gh_api_dict(
                f"repos/{args.repo}/git/ref/heads/main",
                retries=args.api_retries,
                retry_sleep=args.retry_sleep,
            )
            main_head_sha = str((main_ref.get("object") or {}).get("sha") or "")

            rel_runs, auto_runs, highest_git_tag, auto_active = _fetch_release_guards(
                args.repo,
                api_retries=args.api_retries,
                retry_sleep=args.retry_sleep,
            )

            rel_candidates, rel_skipped = select_release_recovery_candidates(
                rel_runs,
                now_utc=now_utc,
                max_age_hours=args.max_age_hours,
                max_attempts=args.max_attempts,
                highest_git_tag=highest_git_tag,
                auto_release_active=auto_active,
            )
            skipped.extend(rel_skipped)

            acc_doc = _gh_api_dict(
                f"repos/{args.repo}/actions/workflows/lock-independent-desktop-acceptance.yml/runs?branch=main&event=push&per_page=10",
                retries=args.api_retries,
                retry_sleep=args.retry_sleep,
            )
            acc_runs = acc_doc.get("workflow_runs")
            if not isinstance(acc_runs, list):
                raise RuntimeError("desktop acceptance runs response missing workflow_runs list")

            acc_candidates, acc_skipped = select_pretag_acceptance_candidates(
                auto_runs,
                acc_runs,
                main_head_sha=main_head_sha,
                now_utc=now_utc,
                max_age_hours=args.max_age_hours,
                max_attempts=args.max_attempts,
            )
            skipped.extend(acc_skipped)

            for entry in skipped:
                if entry.get("reason") == "budget_exhausted":
                    print(
                        f"::warning::[{args.trigger_mode}] run {entry.get('run_id')} "
                        f"({entry.get('workflow')}) exhausted its infrastructure retry budget "
                        f"(attempt {entry.get('run_attempt')}/{args.max_attempts}); manual intervention required.",
                        file=sys.stderr,
                    )

            seen_ids: set[int] = set()
            for cand in (*rel_candidates, *acc_candidates):
                cid = cand["id"]
                if cid in seen_ids:
                    continue
                seen_ids.add(cid)
                record, rc = evaluate_and_recover_run(
                    repo=args.repo,
                    run_id=cid,
                    trigger_mode=args.trigger_mode,
                    max_attempts=args.max_attempts,
                    dry_run=args.dry_run,
                    now_utc=now_utc,
                    max_age_hours=args.max_age_hours,
                    rel_runs=rel_runs,
                    highest_git_tag=highest_git_tag,
                    auto_release_active=auto_active,
                    api_retries=args.api_retries,
                    retry_sleep=args.retry_sleep,
                )
                actions.append(record)
                exit_code = max(exit_code, rc)
    except RuntimeError as exc:
        print(f"::error::[{args.trigger_mode}] {exc}", file=sys.stderr)
        print(json.dumps({
            "trigger_mode": args.trigger_mode,
            "repo": args.repo,
            "dry_run": args.dry_run,
            "error": str(exc),
            "actions": actions,
            "skipped": skipped,
        }))
        return 1

    print(json.dumps({
        "trigger_mode": args.trigger_mode,
        "repo": args.repo,
        "dry_run": args.dry_run,
        "actions": actions,
        "skipped": skipped,
    }))
    return exit_code


if __name__ == "__main__":
    raise SystemExit(main())
