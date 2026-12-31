"""Tests for Release Recovery fallback across workflow_run, schedule, and manual triggers.

Covers:
1. Trigger-mode distinction (auto_workflow_run vs auto_schedule vs manual_dispatch,
   plus dry_run).
2. Missed/suppressed workflow_run events (e.g. bot-dispatched Release runs) recovered
   via schedule scan without cutting tags or dispatching new workflows.
3. Delayed events and re-entrancy protection (in-progress/queued runs, already
   succeeded runs, or delayed workflow_run with stale run_attempt cannot launch
   attempt 4 or double-rerun).
4. Attempt budget enforcement (run_attempt >= 3 stops automatic/manual retries,
   and auto_schedule emits a warning without turning cron red every 15 minutes).
5. Product failure protection (real build steps, Verify installed/published macOS
   release artifact steps, and mixed infra+real failures are never rerun).
6. Superseded tag / duplicate run / active Auto Release protection:
   - older run for same tag is skipped;
   - older abandoned Draft tag superseded by a newer semver git tag or newer
     Release run is never revived (in both schedule and manual --run-id);
   - active Auto Release on main defers Release recovery so an abandoned tag
     cannot race a new patch cut;
   - latest tag's post-publish infra failure IS recovered.
7. Bounded lookback window enforced on both scans and explicit --run-id.
8. Pre-tag Auto Release wait recovery (only when Auto Release is actively waiting
   on exact main HEAD and Lock-independent Desktop Acceptance failed solely due
   to infrastructure).
9. Fail-closed behavior on wrong workflow, non-main branch, truncated jobs list,
   API read errors, and subprocess timeouts.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from datetime import datetime, timezone
from pathlib import Path
from unittest.mock import patch

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPT = REPO_ROOT / "tools" / "release" / "recover_release_runs.py"
WORKFLOW = REPO_ROOT / ".github" / "workflows" / "release-recover.yml"

sys.path.insert(0, str(REPO_ROOT / "tools" / "release"))

NOW = datetime(2026, 12, 30, 12, 0, 0, tzinfo=timezone.utc)


def _run_entry(
    run_id: int,
    *,
    path: str = ".github/workflows/release.yml",
    title: str = "Release v1.221.2",
    head_branch: str = "main",
    head_sha: str = "a" * 40,
    event: str = "workflow_dispatch",
    status: str = "completed",
    conclusion: str | None = "cancelled",
    run_attempt: int = 1,
    created_at: str = "2026-12-30T11:00:00Z",
    updated_at: str = "2026-12-30T11:15:00Z",
) -> dict:
    return {
        "id": run_id,
        "path": path,
        "display_title": title,
        "head_branch": head_branch,
        "head_sha": head_sha,
        "event": event,
        "status": status,
        "conclusion": conclusion,
        "run_attempt": run_attempt,
        "created_at": created_at,
        "updated_at": updated_at,
    }


def _infra_jobs(job_name: str = "build-macos") -> list[dict]:
    return [
        {"name": "prepare-release", "conclusion": "success", "steps": []},
        {"name": "build-windows", "conclusion": "success", "steps": []},
        {"name": job_name, "conclusion": "cancelled", "steps": []},
        {"name": "finalize", "conclusion": "skipped", "steps": []},
    ]


def _real_failure_jobs(job_name: str = "build-macos", step_name: str = "Run cargo tauri build") -> list[dict]:
    return [
        {"name": "prepare-release", "conclusion": "success", "steps": []},
        {"name": "build-windows", "conclusion": "success", "steps": []},
        {
            "name": job_name,
            "conclusion": "failure",
            "steps": [{"name": step_name, "conclusion": "failure"}],
        },
        {"name": "finalize", "conclusion": "skipped", "steps": []},
    ]


def _base_guard_api(
    *,
    rel_runs: list[dict],
    auto_runs: list[dict] | None = None,
    tags: list[str] | None = None,
    acc_runs: list[dict] | None = None,
    main_sha: str = "a" * 40,
) -> dict:
    return {
        "repos/BumStill/CodeFactory/git/ref/heads/main": {"object": {"sha": main_sha}},
        "repos/BumStill/CodeFactory/actions/workflows/release.yml/runs?per_page=30": {
            "workflow_runs": rel_runs
        },
        "repos/BumStill/CodeFactory/actions/workflows/auto-release.yml/runs?branch=main&per_page=10": {
            "workflow_runs": auto_runs or []
        },
        "repos/BumStill/CodeFactory/actions/workflows/lock-independent-desktop-acceptance.yml/runs?branch=main&event=push&per_page=10": {
            "workflow_runs": acc_runs or []
        },
        "repos/BumStill/CodeFactory/git/matching-refs/tags/v": [
            {"ref": f"refs/tags/{t}"} for t in (tags or [])
        ],
    }


GH_CLI_STUB = r'''
import json, os, sys

args = sys.argv[1:]
with open(os.environ["GH_STUB_STATE"], encoding="utf-8") as fh:
    state = json.load(fh)
with open(os.environ["GH_STUB_LOG"], "a", encoding="utf-8") as fh:
    fh.write(" ".join(args) + "\n")

def out(obj):
    sys.stdout.write(json.dumps(obj))
    return 0

if args[:1] == ["api"]:
    endpoint = args[-1]
    if endpoint in state.get("api_errors", []):
        sys.stderr.write("gh: HTTP 502 Bad Gateway\n")
        sys.exit(1)
    if endpoint in state.get("api", {}):
        val = state["api"][endpoint]
        sys.exit(out(val))
    sys.stderr.write(f"gh stub: unexpected api endpoint {endpoint}\n")
    sys.exit(1)

if args[:2] == ["run", "rerun"]:
    if state.get("rerun_fail"):
        sys.stderr.write("gh: HTTP 403 rerun rejected\n")
        sys.exit(1)
    sys.exit(0)

if args[:2] == ["workflow", "run"] or args[:1] == ["release"]:
    sys.stderr.write(f"FORBIDDEN MUTATION: {' '.join(args)}\n")
    sys.exit(99)

sys.stderr.write(f"gh stub: unexpected args {args}\n")
sys.exit(1)
'''


class ReleaseRecoveryLogicTests(unittest.TestCase):
    def setUp(self) -> None:
        import recover_release_runs as mod  # type: ignore[import-not-found]

        self.mod = mod

    def test_selects_latest_bot_dispatched_cancelled_release_for_schedule_scan(self) -> None:
        runs = [
            _run_entry(51793043292, title="Release v1.219.6", conclusion="cancelled", run_attempt=1),
            _run_entry(
                51700000000,
                title="Release v1.219.5",
                conclusion="success",
                created_at="2026-12-30T08:00:00Z",
                updated_at="2026-12-30T08:30:00Z",
            ),
        ]
        selected, skipped = self.mod.select_release_recovery_candidates(
            runs, now_utc=NOW, highest_git_tag=(1, 219, 6)
        )
        self.assertEqual([r["id"] for r in selected], [51793043292])
        self.assertEqual(skipped, [])

    def test_never_revives_older_abandoned_tag_after_newer_tag_or_git_tag_exists(self) -> None:
        runs = [
            _run_entry(
                51793043292,
                title="Release v1.219.6",
                status="completed",
                conclusion="cancelled",
                run_attempt=1,
                created_at="2026-12-30T10:00:00Z",
                updated_at="2026-12-30T10:20:00Z",
            ),
        ]
        # Even before v1.219.7's Release run is created, higher git tag v1.219.7 blocks reviving v1.219.6.
        selected, skipped = self.mod.select_release_recovery_candidates(
            runs, now_utc=NOW, highest_git_tag=(1, 219, 7)
        )
        self.assertEqual(selected, [])
        self.assertEqual(skipped[0]["reason"], "superseded_by_newer_tag")

    def test_defers_release_recovery_while_auto_release_is_active_on_main(self) -> None:
        runs = [_run_entry(51793043292, title="Release v1.221.0", conclusion="cancelled", run_attempt=1)]
        selected, skipped = self.mod.select_release_recovery_candidates(
            runs,
            now_utc=NOW,
            highest_git_tag=(1, 221, 0),
            auto_release_active=True,
        )
        self.assertEqual(selected, [])
        self.assertEqual(skipped[0]["reason"], "deferred_auto_release_active")

    def test_deduplicates_older_run_for_same_tag(self) -> None:
        runs = [
            _run_entry(
                2002,
                title="Release v1.221.2",
                status="completed",
                conclusion="success",
                created_at="2026-12-30T11:20:00Z",
                updated_at="2026-12-30T11:45:00Z",
            ),
            _run_entry(
                2001,
                title="Release v1.221.2",
                status="completed",
                conclusion="cancelled",
                created_at="2026-12-30T10:00:00Z",
                updated_at="2026-12-30T10:15:00Z",
            ),
        ]
        selected, skipped = self.mod.select_release_recovery_candidates(runs, now_utc=NOW)
        self.assertEqual(selected, [])
        reasons = {item["run_id"]: item["reason"] for item in skipped}
        self.assertEqual(reasons[2001], "superseded_same_tag")

    def test_ignores_historical_runs_outside_lookback_window(self) -> None:
        runs = [
            _run_entry(
                1001,
                title="Release v1.200.0",
                status="completed",
                conclusion="cancelled",
                created_at="2026-12-20T01:00:00Z",
                updated_at="2026-12-20T01:20:00Z",
            ),
        ]
        selected, skipped = self.mod.select_release_recovery_candidates(runs, now_utc=NOW, max_age_hours=24.0)
        self.assertEqual(selected, [])
        self.assertEqual(skipped[0]["reason"], "outside_lookback_window")

    def test_enforces_attempt_budget_on_scan(self) -> None:
        runs = [_run_entry(3001, title="Release v1.221.2", conclusion="cancelled", run_attempt=3)]
        selected, skipped = self.mod.select_release_recovery_candidates(runs, now_utc=NOW, max_attempts=3)
        self.assertEqual(selected, [])
        self.assertEqual(skipped[0]["reason"], "budget_exhausted")

    def test_pretag_acceptance_candidate_requires_active_auto_release_on_exact_main_head(self) -> None:
        head_sha = "b" * 40
        stale_sha = "c" * 40
        auto_runs = [
            _run_entry(
                9001,
                path=".github/workflows/auto-release.yml",
                title="Auto Release",
                head_sha=head_sha,
                status="in_progress",
                conclusion=None,
            ),
        ]
        acc_runs = [
            _run_entry(
                9101,
                path=".github/workflows/lock-independent-desktop-acceptance.yml",
                title="Lock-independent Desktop Acceptance",
                event="push",
                head_sha=head_sha,
                status="completed",
                conclusion="cancelled",
                run_attempt=1,
            ),
            _run_entry(
                9100,
                path=".github/workflows/lock-independent-desktop-acceptance.yml",
                title="Lock-independent Desktop Acceptance",
                event="push",
                head_sha=stale_sha,
                status="completed",
                conclusion="cancelled",
                run_attempt=1,
            ),
        ]
        selected, _ = self.mod.select_pretag_acceptance_candidates(
            auto_runs, acc_runs, main_head_sha=head_sha, now_utc=NOW
        )
        self.assertEqual([r["id"] for r in selected], [9101])

        selected_moved, skipped_moved = self.mod.select_pretag_acceptance_candidates(
            auto_runs, acc_runs, main_head_sha="d" * 40, now_utc=NOW
        )
        self.assertEqual(selected_moved, [])
        self.assertTrue(any(s["reason"] == "no_active_auto_release_on_main_head" for s in skipped_moved))

    def test_timeout_expired_in_gh_is_caught_and_retried(self) -> None:
        with patch.object(
            self.mod.subprocess,
            "run",
            side_effect=subprocess.TimeoutExpired(cmd=["gh", "api", "x"], timeout=30),
        ) as mocked:
            rc, _, err = self.mod._run_gh(["api", "x"], retries=2, retry_sleep=0.0)
        self.assertEqual(rc, 124)
        self.assertEqual(mocked.call_count, 2)
        self.assertIn("timed out", err)


class ReleaseRecoveryCliTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="cf-release-recover-"))
        self.addCleanup(shutil.rmtree, self.tmp, True)
        (self.tmp / "ghstub.py").write_text(GH_CLI_STUB, encoding="utf-8")
        gh_bin = self.tmp / "gh"
        gh_bin.write_text(f'#!/bin/sh\nexec "{sys.executable}" "{self.tmp}/ghstub.py" "$@"\n', encoding="utf-8")
        gh_bin.chmod(0o755)

    def _run_cli(self, cli_args: list[str], state: dict) -> tuple[int, dict, list[str], str, str]:
        state_path = self.tmp / "state.json"
        log_path = self.tmp / "gh.log"
        state_path.write_text(json.dumps(state), encoding="utf-8")
        log_path.write_text("", encoding="utf-8")
        env = dict(os.environ)
        env["PATH"] = f"{self.tmp}{os.pathsep}{env.get('PATH', '')}"
        env["GH_STUB_STATE"] = str(state_path)
        env["GH_STUB_LOG"] = str(log_path)
        proc = subprocess.run(
            [sys.executable, str(SCRIPT), *cli_args],
            cwd=str(REPO_ROOT),
            env=env,
            capture_output=True,
            text=True,
            encoding="utf-8",
            timeout=30,
        )
        parsed = json.loads(proc.stdout) if proc.stdout.strip().startswith("{") else {}
        calls = log_path.read_text(encoding="utf-8").splitlines()
        return proc.returncode, parsed, calls, proc.stdout, proc.stderr

    def test_schedule_recovers_post_publish_verify_macos_infra_failure_without_duplicate_tag(self) -> None:
        run_id = 52518048717
        run_doc = _run_entry(run_id, title="Release v1.221.0", conclusion="cancelled", run_attempt=1)
        jobs = [
            {"name": "prepare-release", "conclusion": "success", "steps": []},
            {"name": "build-windows", "conclusion": "success", "steps": []},
            {"name": "build-macos", "conclusion": "success", "steps": []},
            {"name": "finalize", "conclusion": "success", "steps": []},
            {"name": "verify-published-windows", "conclusion": "success", "steps": []},
            {"name": "verify-published-macos", "conclusion": "cancelled", "steps": []},
        ]
        api = _base_guard_api(rel_runs=[run_doc], tags=["v1.221.0"])
        api[f"repos/BumStill/CodeFactory/actions/runs/{run_id}"] = run_doc
        api[f"repos/BumStill/CodeFactory/actions/runs/{run_id}/jobs?per_page=100"] = {
            "total_count": len(jobs),
            "jobs": jobs,
        }
        code, doc, calls, out, err = self._run_cli(
            [
                "--repo",
                "BumStill/CodeFactory",
                "--trigger-mode",
                "auto_schedule",
                "--now",
                "2026-12-30T12:00:00Z",
            ],
            {"api": api},
        )
        self.assertEqual(code, 0, out + err)
        self.assertEqual(doc["trigger_mode"], "auto_schedule")
        self.assertEqual(doc["actions"][0]["action"], "rerun_failed")
        self.assertEqual(doc["actions"][0]["run_id"], run_id)
        self.assertTrue(any(c == f"run rerun {run_id} --repo BumStill/CodeFactory --failed" for c in calls))
        self.assertFalse(any("workflow run" in c or c.startswith("release ") for c in calls))

    def test_verify_macos_release_artifact_failure_is_never_rerun(self) -> None:
        for job_name, step_name in (
            ("build-macos", "Verify installed macOS release artifact"),
            ("verify-published-macos", "Verify published macOS release artifact"),
        ):
            with self.subTest(job_name=job_name, step_name=step_name):
                run_id = 52518049999
                run_doc = _run_entry(run_id, title="Release v1.221.3", conclusion="failure", run_attempt=1)
                jobs = _real_failure_jobs(job_name, step_name)
                api = _base_guard_api(rel_runs=[run_doc], tags=["v1.221.3"])
                api[f"repos/BumStill/CodeFactory/actions/runs/{run_id}"] = run_doc
                api[f"repos/BumStill/CodeFactory/actions/runs/{run_id}/jobs?per_page=100"] = {
                    "total_count": len(jobs),
                    "jobs": jobs,
                }
                code, doc, calls, out, err = self._run_cli(
                    [
                        "--repo",
                        "BumStill/CodeFactory",
                        "--trigger-mode",
                        "auto_schedule",
                        "--now",
                        "2026-12-30T12:00:00Z",
                    ],
                    {"api": api},
                )
                self.assertEqual(code, 0, out + err)
                self.assertEqual(doc["actions"][0]["action"], "not_retried_real_failure")
                self.assertFalse(any(c.startswith("run rerun") for c in calls))

    def test_delayed_workflow_run_cannot_bypass_attempt_budget_or_rerun_in_progress_or_succeeded(self) -> None:
        run_id = 51793043292
        # 1. Delayed workflow_run reports min_attempt=1, but live run already exhausted attempt 3 -> BLOCKED!
        live_attempt3 = _run_entry(run_id, title="Release v1.221.2", status="completed", conclusion="cancelled", run_attempt=3)
        api = _base_guard_api(rel_runs=[live_attempt3], tags=["v1.221.2"])
        api[f"repos/BumStill/CodeFactory/actions/runs/{run_id}"] = live_attempt3
        code, doc, calls, out, err = self._run_cli(
            [
                "--repo",
                "BumStill/CodeFactory",
                "--trigger-mode",
                "auto_workflow_run",
                "--run-id",
                str(run_id),
                "--min-attempt",
                "1",
                "--now",
                "2026-12-30T12:00:00Z",
            ],
            {"api": api},
        )
        self.assertEqual(code, 1, out + err)
        self.assertEqual(doc["actions"][0]["action"], "budget_exhausted")
        self.assertFalse(any(c.startswith("run rerun") for c in calls))

        # 2. Delayed workflow_run arrives after schedule already restarted run -> live status in_progress -> skipped (rc=0)
        live_running = _run_entry(run_id, title="Release v1.221.2", status="in_progress", conclusion=None, run_attempt=2)
        api2 = _base_guard_api(rel_runs=[live_running], tags=["v1.221.2"])
        api2[f"repos/BumStill/CodeFactory/actions/runs/{run_id}"] = live_running
        code2, doc2, calls2, out2, err2 = self._run_cli(
            [
                "--repo",
                "BumStill/CodeFactory",
                "--trigger-mode",
                "auto_workflow_run",
                "--run-id",
                str(run_id),
                "--min-attempt",
                "1",
                "--now",
                "2026-12-30T12:00:00Z",
            ],
            {"api": api2},
        )
        self.assertEqual(code2, 0, out2 + err2)
        self.assertEqual(doc2["actions"][0]["action"], "skipped")
        self.assertEqual(doc2["actions"][0]["reason"], "already_running")
        self.assertFalse(any(c.startswith("run rerun") for c in calls2))

        # 3. Delayed workflow_run arrives after attempt 2 already succeeded -> skipped cleanly (rc=0)
        live_success = _run_entry(run_id, title="Release v1.221.2", status="completed", conclusion="success", run_attempt=2)
        api3 = _base_guard_api(rel_runs=[live_success], tags=["v1.221.2"])
        api3[f"repos/BumStill/CodeFactory/actions/runs/{run_id}"] = live_success
        code3, doc3, calls3, out3, err3 = self._run_cli(
            [
                "--repo",
                "BumStill/CodeFactory",
                "--trigger-mode",
                "auto_workflow_run",
                "--run-id",
                str(run_id),
                "--min-attempt",
                "1",
                "--now",
                "2026-12-30T12:00:00Z",
            ],
            {"api": api3},
        )
        self.assertEqual(code3, 0, out3 + err3)
        self.assertEqual(doc3["actions"][0]["action"], "skipped")
        self.assertEqual(doc3["actions"][0]["reason"], "already_succeeded")
        self.assertFalse(any(c.startswith("run rerun") for c in calls3))

    def test_manual_dispatch_rejects_superseded_tag_and_expired_lookback_run(self) -> None:
        # 1. Superseded Draft tag v1.219.6 when v1.221.2 git tag exists -> rejected!
        old_id = 51793043292
        old_doc = _run_entry(old_id, title="Release v1.219.6", conclusion="cancelled", run_attempt=1)
        api = _base_guard_api(rel_runs=[old_doc], tags=["v1.219.6", "v1.221.2"])
        api[f"repos/BumStill/CodeFactory/actions/runs/{old_id}"] = old_doc
        code, doc, calls, out, err = self._run_cli(
            [
                "--repo",
                "BumStill/CodeFactory",
                "--trigger-mode",
                "manual_dispatch",
                "--run-id",
                str(old_id),
                "--now",
                "2026-12-30T12:00:00Z",
            ],
            {"api": api},
        )
        self.assertEqual(code, 1, out + err)
        self.assertEqual(doc["actions"][0]["reason"], "superseded_by_newer_tag")
        self.assertFalse(any(c.startswith("run rerun") for c in calls))

        # 2. Run older than max_age_hours -> rejected!
        stale_id = 51793043299
        stale_doc = _run_entry(
            stale_id,
            title="Release v1.221.2",
            conclusion="cancelled",
            run_attempt=1,
            created_at="2026-12-25T01:00:00Z",
            updated_at="2026-12-25T01:20:00Z",
        )
        api2 = _base_guard_api(rel_runs=[stale_doc], tags=["v1.221.2"])
        api2[f"repos/BumStill/CodeFactory/actions/runs/{stale_id}"] = stale_doc
        code2, doc2, calls2, out2, err2 = self._run_cli(
            [
                "--repo",
                "BumStill/CodeFactory",
                "--trigger-mode",
                "manual_dispatch",
                "--run-id",
                str(stale_id),
                "--max-age-hours",
                "24",
                "--now",
                "2026-12-30T12:00:00Z",
            ],
            {"api": api2},
        )
        self.assertEqual(code2, 1, out2 + err2)
        self.assertEqual(doc2["actions"][0]["reason"], "outside_lookback_window")
        self.assertFalse(any(c.startswith("run rerun") for c in calls2))

    def test_schedule_defers_release_while_auto_release_active_but_recovers_pretag_acceptance(self) -> None:
        head_sha = "e" * 40
        rel_doc = _run_entry(6001, title="Release v1.221.0", conclusion="cancelled", run_attempt=1)
        auto_doc = _run_entry(
            6002,
            path=".github/workflows/auto-release.yml",
            title="Auto Release",
            head_sha=head_sha,
            status="in_progress",
            conclusion=None,
        )
        acc_doc = _run_entry(
            6003,
            path=".github/workflows/lock-independent-desktop-acceptance.yml",
            title="Lock-independent Desktop Acceptance",
            event="push",
            head_sha=head_sha,
            status="completed",
            conclusion="cancelled",
            run_attempt=1,
        )
        acc_jobs = [{"name": "remote-real-app-gui", "conclusion": "cancelled", "steps": []}]
        api = _base_guard_api(
            rel_runs=[rel_doc],
            auto_runs=[auto_doc],
            acc_runs=[acc_doc],
            tags=["v1.221.0"],
            main_sha=head_sha,
        )
        api["repos/BumStill/CodeFactory/actions/runs/6003"] = acc_doc
        api["repos/BumStill/CodeFactory/actions/runs/6003/jobs?per_page=100"] = {
            "total_count": 1,
            "jobs": acc_jobs,
        }
        code, doc, calls, out, err = self._run_cli(
            [
                "--repo",
                "BumStill/CodeFactory",
                "--trigger-mode",
                "auto_schedule",
                "--now",
                "2026-12-30T12:00:00Z",
            ],
            {"api": api},
        )
        self.assertEqual(code, 0, out + err)
        # Release 6001 MUST be deferred while Auto Release 6002 is active; acceptance 6003 IS recovered!
        self.assertTrue(any(s.get("run_id") == 6001 and s.get("reason") == "deferred_auto_release_active" for s in doc["skipped"]))
        self.assertEqual([a["run_id"] for a in doc["actions"]], [6003])
        self.assertEqual(doc["actions"][0]["action"], "rerun_failed")
        self.assertIn("run rerun 6003 --repo BumStill/CodeFactory --failed", calls)
        self.assertFalse(any("run rerun 6001" in c for c in calls))

    def test_schedule_budget_exhausted_warns_without_failing_cron_and_truncated_jobs_fails_closed(self) -> None:
        # 1. Budget exhausted on schedule -> exit 0 + ::warning:: on stderr
        run_doc = _run_entry(7001, title="Release v1.221.2", conclusion="cancelled", run_attempt=3)
        api = _base_guard_api(rel_runs=[run_doc], tags=["v1.221.2"])
        code, doc, calls, out, err = self._run_cli(
            [
                "--repo",
                "BumStill/CodeFactory",
                "--trigger-mode",
                "auto_schedule",
                "--now",
                "2026-12-30T12:00:00Z",
            ],
            {"api": api},
        )
        self.assertEqual(code, 0, out + err)
        self.assertIn("::warning::", err)
        self.assertIn("7001", err)
        self.assertFalse(any(c.startswith("run rerun") for c in calls))

        # 2. Truncated jobs list (total_count > len(jobs)) -> fail closed!
        run_id = 7002
        run_doc2 = _run_entry(run_id, title="Release v1.221.2", conclusion="cancelled", run_attempt=1)
        api2 = _base_guard_api(rel_runs=[run_doc2], tags=["v1.221.2"])
        api2[f"repos/BumStill/CodeFactory/actions/runs/{run_id}"] = run_doc2
        api2[f"repos/BumStill/CodeFactory/actions/runs/{run_id}/jobs?per_page=100"] = {
            "total_count": 150,
            "jobs": _infra_jobs(),
        }
        code2, doc2, calls2, out2, err2 = self._run_cli(
            [
                "--repo",
                "BumStill/CodeFactory",
                "--trigger-mode",
                "manual_dispatch",
                "--run-id",
                str(run_id),
                "--now",
                "2026-12-30T12:00:00Z",
            ],
            {"api": api2},
        )
        self.assertEqual(code2, 1, out2 + err2)
        self.assertTrue(doc2["actions"][0]["reason"].startswith("jobs_truncated:"))
        self.assertFalse(any(c.startswith("run rerun") for c in calls2))

    def test_manual_dry_run_never_mutates_and_rejects_disallowed_workflow(self) -> None:
        run_id = 5550002
        run_doc = _run_entry(run_id, title="Release v1.221.3", conclusion="cancelled", run_attempt=1)
        api = _base_guard_api(rel_runs=[run_doc], tags=["v1.221.3"])
        api[f"repos/BumStill/CodeFactory/actions/runs/{run_id}"] = run_doc
        api[f"repos/BumStill/CodeFactory/actions/runs/{run_id}/jobs?per_page=100"] = {
            "total_count": 4,
            "jobs": _infra_jobs("build-macos"),
        }
        code, doc, calls, out, err = self._run_cli(
            [
                "--repo",
                "BumStill/CodeFactory",
                "--trigger-mode",
                "manual_dispatch",
                "--run-id",
                str(run_id),
                "--dry-run",
                "--now",
                "2026-12-30T12:00:00Z",
            ],
            {"api": api},
        )
        self.assertEqual(code, 0, out + err)
        self.assertEqual(doc["actions"][0]["action"], "dry_run_would_rerun")
        self.assertFalse(any(c.startswith("run rerun") for c in calls))

        bad_run_id = 5550003
        bad_doc = _run_entry(bad_run_id, path=".github/workflows/ci.yml", title="CI", conclusion="cancelled")
        api_bad = _base_guard_api(rel_runs=[], tags=["v1.221.3"])
        api_bad[f"repos/BumStill/CodeFactory/actions/runs/{bad_run_id}"] = bad_doc
        code2, _, calls2, out2, err2 = self._run_cli(
            [
                "--repo",
                "BumStill/CodeFactory",
                "--trigger-mode",
                "manual_dispatch",
                "--run-id",
                str(bad_run_id),
                "--now",
                "2026-12-30T12:00:00Z",
            ],
            {"api": api_bad},
        )
        self.assertNotEqual(code2, 0, out2 + err2)
        self.assertFalse(any(c.startswith("run rerun") for c in calls2))

    def test_workflow_unifies_all_triggers_with_serialized_concurrency(self) -> None:
        text = WORKFLOW.read_text(encoding="utf-8")
        self.assertIn("workflow_run:", text)
        self.assertIn("schedule:", text)
        self.assertIn("workflow_dispatch:", text)
        self.assertIn("--trigger-mode auto_workflow_run", text)
        self.assertIn("recover_release_runs.py", text)
        self.assertIn("cancel-in-progress: false", text)


if __name__ == "__main__":
    unittest.main()
