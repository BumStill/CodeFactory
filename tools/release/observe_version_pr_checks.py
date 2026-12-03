#!/usr/bin/env python3
"""Resolve red version-PR checks to their Actions jobs, not to workflow names."""
from __future__ import annotations

import json
import re
import subprocess
import sys
from urllib.parse import urlencode


def api(repo: str, path: str, *, paginate: bool = False):
    flags = ["--paginate", "--slurp"] if paginate else []
    try:
        result = subprocess.run(
            ["gh", "api", *flags, f"repos/{repo}/{path}"],
            check=True, stdout=subprocess.PIPE, encoding="utf-8", timeout=25,
        )
        return json.loads(result.stdout)
    except (subprocess.SubprocessError, OSError, ValueError) as error:
        print(f"Check observation failed for {path}: {error}", file=sys.stderr)
        return None


def job_link(repo: str, url: str) -> tuple[int | None, int | None]:
    match = re.fullmatch(
        rf"https://github\.com/{re.escape(repo)}/actions/runs/(\d+)/(?:job|jobs)/(\d+)(?:[?#].*)?",
        url, re.IGNORECASE,
    )
    return tuple(map(int, match.groups())) if match else (None, None)


def observe(repo: str, sha: str, rollup: list[dict], failed: list[str], requested: list[int]) -> dict:
    evidence: dict = {"runs": [], "annotations": {}, "waiting": {}, "cancelled_run_ids": [],
                      "retry_job_ids": {}}
    run_cache: dict = {}
    for name in failed:
        check = max((item for item in reversed(rollup) if item["name"] == name),
                    key=lambda item: item["startedAt"])
        cancelled = check["conclusion"] == "CANCELLED"
        linked_run, job_id = job_link(repo, check["detailsUrl"])
        if cancelled or job_id is None:
            query = urlencode({"check_name": name, "filter": "all", "per_page": 100})
            pages = api(repo, f"commits/{sha}/check-runs?{query}", paginate=True)
            if pages is None and cancelled:
                evidence["waiting"][name] = "could not confirm whether a replacement exists"
                continue
            matches = [item for page in pages or [] for item in page["check_runs"]
                       if item["head_sha"] == sha and item["name"] == name
                       and item["app"]["slug"] == "github-actions"]
            if not matches:
                # A linked job is sufficient for other failures, but never
                # rerun a cancelled attempt until we can establish freshness.
                if cancelled:
                    evidence["waiting"][name] = "waiting for exact-head Check Runs evidence"
                    continue
            else:
                newest = max(matches, key=lambda item: item["id"])
                if job_id is not None:
                    newer = newest["id"] > job_id
                else:
                    # A queued replacement may have no started_at. An id
                    # greater than the matched cancelled attempt still orders it.
                    same = [item for item in matches
                            if item.get("started_at") == check["startedAt"]
                            and (item.get("conclusion") or "").upper() == check["conclusion"]]
                    newer = (newest["id"] > max(item["id"] for item in same) if same else
                             (newest.get("started_at") or "") > check["startedAt"])
                    if same:
                        job_id = max(item["id"] for item in same)
                if newer:
                    evidence["waiting"][name] = f"newer exact-head check {newest['id']} ({newest['status']}); waiting for PR rollup"
                    continue

        if job_id is None or job_id in requested:
            evidence["waiting"][name] = (f"already reran check {job_id}; waiting for PR rollup"
                                         if job_id in requested else "waiting for its Actions job id")
            continue
        job = api(repo, f"actions/jobs/{job_id}")
        if not job or (job.get("id"), job.get("name"), job.get("head_sha")) != (job_id, name, sha):
            evidence["waiting"][name] = f"waiting for exact Actions job {job_id}"
            continue
        run_id = job.get("run_id")
        if type(run_id) is not int or (linked_run is not None and linked_run != run_id):
            evidence["waiting"][name] = f"waiting for workflow run of job {job_id}"
            continue
        if run_id not in run_cache:
            run_cache[run_id] = api(repo, f"actions/runs/{run_id}")
        run = run_cache[run_id]
        if not run or run.get("id") != run_id or run.get("head_sha") != sha:
            evidence["waiting"][name] = f"waiting for exact-head workflow run {run_id}"
            continue
        # A cancelled job is not a test verdict. Still preserve any steps that
        # actually failed before cancellation (as opposed to interrupted steps).
        if cancelled:
            if run.get("status") != "completed":
                evidence["waiting"][name] = f"workflow run {run_id} is {run.get('status')}"
                continue
            job = {**job, "steps": [step for step in job.get("steps", [])
                                    if step.get("conclusion") != "cancelled"]}
            evidence["cancelled_run_ids"].append(run_id)
        evidence["runs"].append({"run_id": run_id, "jobs": {"jobs": [job]}})
        evidence["retry_job_ids"].setdefault(str(run_id), []).append(job_id)
        annotations = api(repo, f"check-runs/{job_id}/annotations")
        evidence["annotations"][name] = [item["message"] for item in annotations or []]
    return evidence


if __name__ == "__main__":
    repo, sha = sys.argv[1:]
    payload = json.load(sys.stdin)
    print(json.dumps(observe(repo, sha, payload["checks"], payload["failed"], payload["requested"])))
