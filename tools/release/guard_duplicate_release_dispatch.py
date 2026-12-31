#!/usr/bin/env python3
"""Prevent duplicate Release dispatches during GitHub Actions visibility lag.

When `auto-release.yml` sees an unpublished tag whose `release.yml` run is
either not yet visible (`RUN_STATUS=missing`) or only shows an older failed /
cancelled run (`RUN_STATUS=completed`), this read-only guard inspects recent
`auto-release.yml` runs on `main` within a bounded visibility grace window
(default 300s) using `observe_auto_release.py`:

- `defer` (exit 0): another `auto-release.yml` run is active, or a completed
  run within the grace window (and after `--min-dispatch-after` when provided)
  already dispatched `release.yml` for this tag.
- `allow` (exit 0): no active run and no qualifying recent dispatch exist.
- `error` (exit 1): GitHub API / log inspection failed, pagination truncated
  inside the grace window, a recent log was empty/unclassified/ambiguous, or
  arguments were invalid (fail-closed; never double-dispatch).
"""
from __future__ import annotations

import argparse
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import observe_auto_release  # noqa: E402


IN_PROGRESS_STATUSES = {"in_progress"}
QUEUED_STATUSES = {"requested", "waiting", "pending", "queued"}
ACTIVE_STATUSES = IN_PROGRESS_STATUSES | QUEUED_STATUSES
DISPATCH_OBSERVATIONS = {"new_tag_request", "recovery_request", "other_head_request"}
DISPATCH_CAPABLE_STEPS = {
    "Reconcile interrupted version release",
    "Tag verified main and dispatch release build",
}
REPO_RE = re.compile(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$")
TAG_RE = re.compile(r"^v\d+\.\d+\.\d+$")
SHA_RE = re.compile(r"^[a-f0-9]{40}$")
API_TIMEOUT_SECONDS = 20
PER_PAGE = 100
MAX_DETAIL_CHARS = 240


def _valid_repo(repo: object) -> bool:
    if not isinstance(repo, str) or not REPO_RE.fullmatch(repo):
        return False
    owner, name = repo.split("/", 1)
    return owner not in (".", "..") and name not in (".", "..")


def _parse_iso_utc(raw: object) -> datetime | None:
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


def _truncate(text: str) -> str:
    compact = " ".join(text.split())
    if len(compact) <= MAX_DETAIL_CHARS:
        return compact
    return compact[: MAX_DETAIL_CHARS - 3] + "..."


def _gh_api(
    endpoint: str,
    *,
    expect_json: bool = True,
    retries: int = 1,
    retry_delay: float = 0.0,
) -> tuple[bool, object]:
    attempts = max(1, retries)
    last_err = ""
    for attempt in range(1, attempts + 1):
        try:
            proc = subprocess.run(
                ["gh", "api", endpoint],
                text=True,
                encoding="utf-8",
                errors="replace",
                capture_output=True,
                timeout=API_TIMEOUT_SECONDS,
            )
        except (OSError, subprocess.TimeoutExpired) as exc:
            last_err = str(exc)
        else:
            if proc.returncode == 0:
                if not expect_json:
                    return True, proc.stdout
                try:
                    return True, json.loads(proc.stdout)
                except ValueError as exc:
                    return False, f"invalid JSON from {endpoint}: {exc}"
            last_err = proc.stderr.strip() or f"gh api exited {proc.returncode}"
        if attempt < attempts and retry_delay > 0:
            time.sleep(retry_delay * attempt)
    return False, _truncate(last_err)


def _log_dispatched_tag(log: str, tag: str, tag_sha: str) -> tuple[bool, bool]:
    """Return (matched_same_sha, matched_conflicting_sha) for NEW/RECOVER markers."""
    matched_same = False
    matched_conflict = False
    for line in log.splitlines():
        clean = observe_auto_release.STAMP.sub("", line)
        for pattern in (observe_auto_release.NEW, observe_auto_release.RECOVER):
            if m := pattern.fullmatch(clean):
                if m[1] == tag:
                    if m[2] == tag_sha:
                        matched_same = True
                    else:
                        matched_conflict = True
    return matched_same, matched_conflict


def _cancelled_before_dispatch(run: dict, jobs: list[dict]) -> bool:
    """True when a concurrency-cancelled/skipped run never started a dispatch step."""
    if run.get("conclusion") not in ("cancelled", "skipped"):
        return False
    if not jobs:
        return True
    release_jobs = [j for j in jobs if isinstance(j, dict) and j.get("name") == "release"]
    if len(release_jobs) != 1:
        return False
    job = release_jobs[0]
    if job.get("status") != "completed" or job.get("conclusion") not in ("cancelled", "skipped"):
        return False
    steps = job.get("steps")
    if not isinstance(steps, list):
        return False
    if not steps:
        return True
    for step in steps:
        if not isinstance(step, dict):
            return False
        if step.get("name") in DISPATCH_CAPABLE_STEPS:
            # If the step started or wasn't skipped before cancellation, we
            # cannot prove it did not execute `gh workflow run`.
            if step.get("started_at") is not None or step.get("conclusion") not in ("skipped", "cancelled", None):
                return False
            if step.get("conclusion") == "cancelled" and step.get("completed_at") is not None:
                return False
    return True


def _err(reason: str, *, prior_run_id: int | None = None, detail: str | None = None) -> tuple[int, dict]:
    payload: dict[str, object] = {"decision": "error", "reason": reason}
    if prior_run_id is not None:
        payload["prior_run_id"] = prior_run_id
    if detail:
        payload["detail"] = _truncate(detail)
    return 1, payload


def evaluate(
    repo: str,
    tag: str,
    tag_sha: str,
    current_run_id: int,
    grace_seconds: int,
    now_dt: datetime,
    *,
    min_dispatch_after: datetime | None = None,
    log_retries: int = 3,
    log_retry_delay: float = 1.0,
) -> tuple[int, dict]:
    if not _valid_repo(repo) or not TAG_RE.fullmatch(tag) or not SHA_RE.fullmatch(tag_sha):
        return _err("invalid_arguments")
    if current_run_id < 1 or grace_seconds < 0:
        return _err("invalid_arguments")

    ok, runs_payload = _gh_api(
        f"repos/{repo}/actions/workflows/auto-release.yml/runs?branch=main&per_page={PER_PAGE}"
    )
    if not ok or not isinstance(runs_payload, dict) or not isinstance(
        runs_payload.get("workflow_runs"), list
    ):
        return _err("runs_list_unavailable", detail=str(runs_payload))

    workflow_runs = runs_payload["workflow_runs"]
    total_count = runs_payload.get("total_count")
    oldest_dt: datetime | None = None

    for run in workflow_runs:
        if not isinstance(run, dict):
            return _err("malformed_run_record")
        run_id = run.get("id")
        if type(run_id) is not int or run_id < 1:
            return _err("malformed_run_id")

        updated_dt = _parse_iso_utc(run.get("updated_at"))
        created_dt = _parse_iso_utc(run.get("created_at"))
        anchor_dt = updated_dt or created_dt
        if anchor_dt is not None and (oldest_dt is None or anchor_dt < oldest_dt):
            oldest_dt = anchor_dt

        if run_id == current_run_id:
            continue

        status = run.get("status")
        if status in IN_PROGRESS_STATUSES:
            return 0, {
                "decision": "defer",
                "prior_run_id": run_id,
                "reason": "active_auto_release",
            }
        if status in QUEUED_STATUSES:
            run_attempt = run.get("run_attempt")
            if run_id > current_run_id and type(run_attempt) is int and run_attempt == 1:
                continue
            return 0, {
                "decision": "defer",
                "prior_run_id": run_id,
                "reason": "active_auto_release",
            }
        if status != "completed":
            return _err(f"unexpected_run_status:{status}", prior_run_id=run_id)

        if updated_dt is None:
            return _err("missing_run_timestamp", prior_run_id=run_id)
        if (now_dt - updated_dt).total_seconds() > grace_seconds:
            continue
        if min_dispatch_after is not None and updated_dt <= min_dispatch_after:
            continue

        attempt_count = run.get("run_attempt")
        head_sha = run.get("head_sha")
        if (
            type(attempt_count) is not int
            or attempt_count < 1
            or not isinstance(head_sha, str)
            or not SHA_RE.fullmatch(head_sha)
        ):
            return _err("malformed_completed_run", prior_run_id=run_id)

        for attempt in range(attempt_count, 0, -1):
            ok_jobs, jobs_payload = _gh_api(
                f"repos/{repo}/actions/runs/{run_id}/attempts/{attempt}/jobs?per_page=20"
            )
            if not ok_jobs or not isinstance(jobs_payload, dict) or not isinstance(
                jobs_payload.get("jobs"), list
            ):
                return _err("jobs_unavailable", prior_run_id=run_id, detail=str(jobs_payload))

            jobs_list = jobs_payload["jobs"]
            if attempt == attempt_count and _cancelled_before_dispatch(run, jobs_list):
                continue

            release_jobs = [
                j for j in jobs_list if isinstance(j, dict) and j.get("name") == "release"
            ]
            if len(release_jobs) != 1:
                if attempt < attempt_count and not jobs_list:
                    continue
                return _err("release_job_ambiguous_or_missing", prior_run_id=run_id)
            job = release_jobs[0]
            if job.get("status") in ACTIVE_STATUSES:
                return 0, {
                    "decision": "defer",
                    "prior_run_id": run_id,
                    "reason": "active_auto_release",
                }
            if (
                job.get("status") == "completed"
                and job.get("conclusion") in ("cancelled", "skipped")
                and _cancelled_before_dispatch(
                    {"conclusion": job.get("conclusion")}, [job]
                )
            ):
                continue

            job_id = job.get("id")
            if type(job_id) is not int or job_id < 1:
                return _err("malformed_job_id", prior_run_id=run_id)

            completed_dt = _parse_iso_utc(job.get("completed_at"))
            if completed_dt is not None:
                if (now_dt - completed_dt).total_seconds() > grace_seconds:
                    continue
                if min_dispatch_after is not None and completed_dt <= min_dispatch_after:
                    continue

            ok_log, log_text = _gh_api(
                f"repos/{repo}/actions/jobs/{job_id}/logs",
                expect_json=False,
                retries=log_retries,
                retry_delay=log_retry_delay,
            )
            if not ok_log or not isinstance(log_text, str):
                return _err("job_log_unavailable", prior_run_id=run_id, detail=str(log_text))
            if not log_text.strip():
                return _err("empty_job_log", prior_run_id=run_id)

            is_success_attempt = (
                attempt == attempt_count and run.get("conclusion") == "success"
            ) or (attempt < attempt_count and job.get("conclusion") == "success")

            if is_success_attempt:
                run_for_attempt = dict(run, run_attempt=attempt, conclusion="success")
                obs = observe_auto_release.observe(
                    {"run": run_for_attempt, "job": job, "log": log_text},
                    repo,
                    head_sha,
                    run_id,
                    attempt,
                    job_id,
                )
                kind = obs.get("observation")
                if kind == "unknown":
                    return _err("unclassified_recent_auto_release", prior_run_id=run_id)
                if kind == "reconcile_only":
                    return _err("ambiguous_reconcile_only_run", prior_run_id=run_id)
                if kind in DISPATCH_OBSERVATIONS and obs.get("tag") == tag:
                    matched_same, matched_conflict = _log_dispatched_tag(
                        log_text, tag, tag_sha
                    )
                    if matched_conflict:
                        return _err("tag_sha_mismatch", prior_run_id=run_id)
                    if matched_same:
                        return 0, {
                            "decision": "defer",
                            "prior_run_id": run_id,
                            "reason": kind,
                        }
                continue

            # Non-success completed attempt inside the grace window: check whether
            # it already emitted a dispatch marker before failing/cancelling.
            matched_same, matched_conflict = _log_dispatched_tag(log_text, tag, tag_sha)
            if matched_conflict:
                return _err("tag_sha_mismatch", prior_run_id=run_id)
            if matched_same:
                return 0, {
                    "decision": "defer",
                    "prior_run_id": run_id,
                    "reason": "non_success_run_dispatched_tag",
                }

    # If page 1 is truncated while the oldest returned run is still inside the
    # grace window, a dispatching run could have been pushed onto page 2.
    truncated = (
        type(total_count) is int and total_count > len(workflow_runs)
    ) or len(workflow_runs) >= PER_PAGE
    if truncated and (oldest_dt is None or (now_dt - oldest_dt).total_seconds() <= grace_seconds):
        return _err("runs_list_truncated_within_grace_window")

    return 0, {"decision": "allow", "reason": "no_recent_dispatch"}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", required=True)
    parser.add_argument("--tag", required=True)
    parser.add_argument("--tag-sha", required=True)
    parser.add_argument("--current-run-id", type=int, required=True)
    parser.add_argument("--grace-seconds", type=int, default=300)
    parser.add_argument("--min-dispatch-after", default=None)
    parser.add_argument("--log-retries", type=int, default=3)
    parser.add_argument("--log-retry-delay", type=float, default=1.0)
    parser.add_argument("--now", default=None)
    args = parser.parse_args()

    now_raw = args.now or os.environ.get("DUPLICATE_DISPATCH_GUARD_NOW")
    if now_raw:
        now_dt = _parse_iso_utc(now_raw)
        if now_dt is None:
            payload = {"decision": "error", "reason": "invalid_now"}
            print(json.dumps(payload, sort_keys=True))
            print(f"guard_duplicate_release_dispatch: {payload}", file=sys.stderr)
            return 1
    else:
        now_dt = datetime.now(timezone.utc)

    min_after_dt: datetime | None = None
    if args.min_dispatch_after:
        min_after_dt = _parse_iso_utc(args.min_dispatch_after)
        if min_after_dt is None:
            payload = {"decision": "error", "reason": "invalid_min_dispatch_after"}
            print(json.dumps(payload, sort_keys=True))
            print(f"guard_duplicate_release_dispatch: {payload}", file=sys.stderr)
            return 1

    retry_delay = args.log_retry_delay
    if os.environ.get("DUPLICATE_DISPATCH_GUARD_RETRY_DELAY") is not None:
        try:
            retry_delay = float(os.environ["DUPLICATE_DISPATCH_GUARD_RETRY_DELAY"])
        except ValueError:
            pass

    code, payload = evaluate(
        repo=args.repo,
        tag=args.tag,
        tag_sha=args.tag_sha,
        current_run_id=args.current_run_id,
        grace_seconds=args.grace_seconds,
        now_dt=now_dt,
        min_dispatch_after=min_after_dt,
        log_retries=args.log_retries,
        log_retry_delay=retry_delay,
    )
    rendered = json.dumps(payload, sort_keys=True)
    print(rendered)
    if code != 0:
        print(f"guard_duplicate_release_dispatch failed: {rendered}", file=sys.stderr)
    return code


if __name__ == "__main__":
    raise SystemExit(main())
