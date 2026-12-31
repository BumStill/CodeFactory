"""Read one saved Auto Release attempt. No network, mutation or replay decision.

Usage: python3 observe_auto_release.py OWNER/REPO SHA RUN ATTEMPT JOB < receipt.json
Input: {"run": <Actions run>, "job": <Actions job>, "log": <that job's text log>}.
Obtain the expected IDs independently. Logs are diagnostic evidence, never
authorization. A request marker proves neither publication nor uniqueness.
Reconciliation may itself dispatch a build even when both later steps skip.
"""
from __future__ import annotations

import argparse
import json
import re
import sys


STEPS = (
    "Require exact dispatched main head",
    "Reconcile interrupted version release",
    "Determine version slot",
    "Tag verified main and dispatch release build",
)
STAMP = re.compile(r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d+)?Z ")
NEW = re.compile(r"Dispatched Release for (v\d+\.\d+\.\d+) on the verified main commit "
                 r"([a-f0-9]{40}) \(no version PR\)")
RECOVER = re.compile(r"Recovered Release dispatch for (v\d+\.\d+\.\d+) at ([a-f0-9]{40})")
GUARDED = re.compile(r"(?:::warning::|##\[warning\])Release recovery deferred because the batch is guarded")
DEFERRED_IN_PROGRESS = re.compile(
    r"Deferred release cut because Release (v\d+\.\d+\.\d+) is still "
    r"(?:requested|waiting|pending|queued|in_progress)"
)
DEFERRED_DUPLICATE = re.compile(
    r"Deferred duplicate Release dispatch for (v\d+\.\d+\.\d+) at ([a-f0-9]{40}) "
    r"\(prior Auto Release run [1-9]\d*: [a-z_]+\)"
)


def observe(snapshot, repo: str, sha: str, run_id: int, attempt: int, job_id: int) -> dict:
    unknown = {"observation": "unknown"}
    if not isinstance(snapshot, dict) or not isinstance(snapshot.get("log"), str):
        return unknown
    run, job = snapshot.get("run"), snapshot.get("job")
    if not re.fullmatch("[a-f0-9]{40}", sha) or not repo or min(run_id, attempt, job_id) < 1:
        return unknown
    for row, expected_id in ((run, run_id), (job, job_id)):
        if (not isinstance(row, dict) or row.get("head_sha") != sha
                or row.get("status") != "completed" or row.get("conclusion") != "success"
                or type(row.get("id")) is not int or type(row.get("run_attempt")) is not int
                or row["id"] != expected_id or row["run_attempt"] != attempt):
            return unknown
    if (not isinstance(run.get("repository"), dict) or run["repository"].get("full_name") != repo
            or run.get("path") != ".github/workflows/auto-release.yml"
            or run.get("head_branch") != "main"
            or run.get("event") not in ("workflow_dispatch", "schedule")
            or job.get("name") != "release" or type(job.get("run_id")) is not int
            or job["run_id"] != run_id
            or not isinstance(job.get("steps"), list)):
        return unknown

    steps = [s for s in job["steps"] if isinstance(s, dict) and s.get("name") in STEPS]
    numbers = [s.get("number") for s in steps]
    if (tuple(s["name"] for s in steps) != STEPS
            or any(type(n) is not int or n <= 0 for n in numbers)
            or numbers != sorted(set(numbers))
            or any(s.get("status") != "completed" for s in steps)
            or any(s.get("conclusion") != "success" for s in steps[:2])):
        return unknown
    results = tuple(s.get("conclusion") for s in steps[2:])
    markers = []
    for line in snapshot["log"].splitlines():
        line = STAMP.sub("", line)
        for pattern in (NEW, RECOVER, GUARDED, DEFERRED_IN_PROGRESS, DEFERRED_DUPLICATE):
            if match := pattern.fullmatch(line):
                markers.append(match)
    if len(markers) > 1:
        return unknown
    marker = markers[0] if markers else None
    if results == ("skipped", "skipped"):
        if not marker:
            # No receipt could also mean a truncated log. Never infer non-delivery.
            return {"observation": "reconcile_only"}
        if marker.re is GUARDED:
            return {"observation": "guarded_recovery"}
        if marker.re is DEFERRED_IN_PROGRESS:
            return {"observation": "deferred_release_in_progress", "tag": marker[1]}
        if marker.re is DEFERRED_DUPLICATE:
            return {"observation": "deferred_duplicate_dispatch", "tag": marker[1], "tag_sha": marker[2]}
        if marker.re is RECOVER:
            kind = "recovery_request" if marker[2] == sha else "other_head_request"
            return {"observation": kind, "tag": marker[1]}
    if results == ("success", "skipped") and not marker:
        return {"observation": "tag_step_skipped"}
    if results == ("success", "success") and marker and marker.re is NEW and marker[2] == sha:
        return {"observation": "new_tag_request", "tag": marker[1]}
    return unknown


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("repo")
    parser.add_argument("sha")
    parser.add_argument("run_id", type=int)
    parser.add_argument("attempt", type=int)
    parser.add_argument("job_id", type=int)
    args = parser.parse_args()
    try:
        snapshot = json.load(sys.stdin)
    except (ValueError, OSError):
        snapshot = None
    print(json.dumps(observe(snapshot, **vars(args))))
