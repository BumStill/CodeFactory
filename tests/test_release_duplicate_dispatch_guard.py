"""Tests for duplicate Release dispatch prevention during Actions visibility lag."""
from __future__ import annotations

import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import unittest


REPO_ROOT = Path(__file__).resolve().parents[1]
WORKFLOW = REPO_ROOT / ".github" / "workflows" / "auto-release.yml"
GUARD_SCRIPT = REPO_ROOT / "tools" / "release" / "guard_duplicate_release_dispatch.py"
REPO = "fixture/isolated"
TAG = "v1.0.1"
HEAD = "b" * 40
OTHER_HEAD = "c" * 40
RUNS_ENDPOINT = f"repos/{REPO}/actions/workflows/auto-release.yml/runs?branch=main&per_page=100"
STEPS = (
    "Require exact dispatched main head",
    "Reconcile interrupted version release",
    "Determine version slot",
    "Tag verified main and dispatch release build",
)


def _extract_reconcile_bash() -> str:
    text = WORKFLOW.read_text(encoding="utf-8")
    marker = "      - name: Reconcile interrupted version release\n"
    after = text.split(marker, 1)[1]
    body = after.split("        run: |\n", 1)[1]
    lines = []
    for line in body.splitlines():
        if line.startswith("          "):
            lines.append(line[10:])
        elif line == "":
            lines.append("")
        else:
            break
    return "\n".join(lines) + "\n"


def _make_auto_run(
    run_id: int,
    *,
    head_sha: str = HEAD,
    status: str = "completed",
    conclusion: str = "success",
    event: str = "workflow_dispatch",
    updated_at: str = "2026-12-30T10:00:00Z",
    run_attempt: int = 1,
) -> dict:
    return {
        "id": run_id,
        "run_attempt": run_attempt,
        "head_sha": head_sha,
        "head_branch": "main",
        "repository": {"full_name": REPO},
        "path": ".github/workflows/auto-release.yml",
        "event": event,
        "status": status,
        "conclusion": conclusion,
        "updated_at": updated_at,
    }


def _make_job(
    run_id: int,
    job_id: int,
    *,
    head_sha: str = HEAD,
    slot: str = "success",
    tag: str = "success",
    completed_at: str = "2026-12-30T10:00:00Z",
    run_attempt: int = 1,
    status: str = "completed",
    conclusion: str = "success",
    steps: list[dict] | None = None,
) -> dict:
    if steps is None:
        steps = [
            {"name": name, "status": "completed", "conclusion": conc, "number": idx}
            for idx, (name, conc) in enumerate(zip(STEPS, ("success", "success", slot, tag)), 2)
        ]
    return {
        "id": job_id,
        "run_id": run_id,
        "run_attempt": run_attempt,
        "name": "release",
        "head_sha": head_sha,
        "status": status,
        "conclusion": conclusion,
        "completed_at": completed_at,
        "steps": steps,
    }


def _write_fake_gh(bin_dir: Path, state_file: Path, log_file: Path, counter_file: Path) -> Path:
    gh_path = bin_dir / "gh"
    script = f"""#!{sys.executable}
import json, sys
from pathlib import Path

state = json.loads(Path({str(state_file)!r}).read_text(encoding="utf-8"))
log_path = Path({str(log_file)!r})
counter_path = Path({str(counter_file)!r})
with log_path.open("a", encoding="utf-8") as fh:
    fh.write(json.dumps(sys.argv[1:]) + "\\n")

args = sys.argv[1:]
if args[:2] == ["release", "view"]:
    rs = state.get("release_view", {{"code": 1, "stderr": "release not found"}})
    if rs.get("stdout"):
        sys.stdout.write(rs["stdout"])
    if rs.get("stderr"):
        sys.stderr.write(rs["stderr"])
    sys.exit(rs.get("code", 0))

if args[:2] == ["run", "list"]:
    runs = state.get("release_runs", [])
    if "--jq" in args:
        tag = state.get("tag", "")
        matched = [r for r in runs if r.get("displayTitle") == f"Release {{tag}}"]
        print(json.dumps(matched[0] if matched else {{}}))
    else:
        print(json.dumps(runs))
    sys.exit(0)

if args[:2] == ["workflow", "run"]:
    sys.exit(0)

if args[:1] == ["api"]:
    endpoint = args[1]
    api_map = state.get("api", {{}})
    if endpoint not in api_map:
        sys.stderr.write(f"unexpected api endpoint: {{endpoint}}\\n")
        sys.exit(1)
    entry = api_map[endpoint]
    if isinstance(entry, list):
        counts = json.loads(counter_path.read_text(encoding="utf-8")) if counter_path.exists() else {{}}
        idx = counts.get(endpoint, 0)
        counts[endpoint] = idx + 1
        counter_path.write_text(json.dumps(counts), encoding="utf-8")
        entry = entry[min(idx, len(entry) - 1)]
    if isinstance(entry, dict) and "__code__" in entry:
        if entry.get("stdout"):
            sys.stdout.write(entry["stdout"])
        if entry.get("stderr"):
            sys.stderr.write(entry["stderr"])
        sys.exit(entry["__code__"])
    if isinstance(entry, str):
        sys.stdout.write(entry)
    else:
        print(json.dumps(entry))
    sys.exit(0)

sys.stderr.write(f"unexpected gh invocation: {{args}}\\n")
sys.exit(1)
"""
    gh_path.write_text(script, encoding="utf-8")
    gh_path.chmod(gh_path.stat().st_mode | stat.S_IXUSR)
    return gh_path


class DuplicateDispatchGuardUnitTests(unittest.TestCase):
    def _run_guard(
        self,
        api_map: dict,
        *,
        current_run_id: int = 99,
        now: str = "2026-12-30T10:02:00Z",
        grace_seconds: int = 300,
        tag_sha: str = HEAD,
        min_dispatch_after: str | None = None,
    ) -> tuple[int, dict, str]:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            state_file = tmp_path / "state.json"
            log_file = tmp_path / "gh.log"
            counter_file = tmp_path / "counts.json"
            state_file.write_text(json.dumps({"api": api_map}), encoding="utf-8")
            _write_fake_gh(tmp_path, state_file, log_file, counter_file)
            env = os.environ.copy()
            env["PATH"] = f"{tmp_path}:{env.get('PATH', '')}"
            cmd = [
                sys.executable,
                str(GUARD_SCRIPT),
                "--repo",
                REPO,
                "--tag",
                TAG,
                "--tag-sha",
                tag_sha,
                "--current-run-id",
                str(current_run_id),
                "--grace-seconds",
                str(grace_seconds),
                "--log-retry-delay",
                "0",
                "--now",
                now,
            ]
            if min_dispatch_after is not None:
                cmd.extend(["--min-dispatch-after", min_dispatch_after])
            proc = subprocess.run(
                cmd,
                env=env,
                text=True,
                capture_output=True,
                timeout=15,
            )
            payload = json.loads(proc.stdout) if proc.stdout.strip() else {}
            return proc.returncode, payload, proc.stderr

    def test_defers_when_recent_workflow_dispatch_already_dispatched_tag(self) -> None:
        run = _make_auto_run(50, updated_at="2026-12-30T10:00:30Z")
        job = _make_job(50, 70, completed_at="2026-12-30T10:00:30Z")
        log = f"2026-12-30T10:00:29Z Dispatched Release for {TAG} on the verified main commit {HEAD} (no version PR)\n"
        api = {
            RUNS_ENDPOINT: {"total_count": 2, "workflow_runs": [_make_auto_run(99, status="in_progress", conclusion=""), run]},
            f"repos/{REPO}/actions/runs/50/attempts/1/jobs?per_page=20": {"jobs": [job]},
            f"repos/{REPO}/actions/jobs/70/logs": log,
        }
        code, payload, _ = self._run_guard(api)
        self.assertEqual(code, 0)
        self.assertEqual(payload["decision"], "defer")
        self.assertEqual(payload["prior_run_id"], 50)
        self.assertEqual(payload["reason"], "new_tag_request")

    def test_defers_when_recent_schedule_run_already_dispatched_tag(self) -> None:
        run = _make_auto_run(51, event="schedule", updated_at="2026-12-30T10:01:00Z")
        job = _make_job(51, 71, completed_at="2026-12-30T10:01:00Z")
        log = f"Dispatched Release for {TAG} on the verified main commit {HEAD} (no version PR)\n"
        api = {
            RUNS_ENDPOINT: {"total_count": 1, "workflow_runs": [run]},
            f"repos/{REPO}/actions/runs/51/attempts/1/jobs?per_page=20": {"jobs": [job]},
            f"repos/{REPO}/actions/jobs/71/logs": log,
        }
        code, payload, _ = self._run_guard(api)
        self.assertEqual(code, 0)
        self.assertEqual(payload["decision"], "defer")
        self.assertEqual(payload["reason"], "new_tag_request")

    def test_defers_when_recent_newer_head_run_recovered_same_tag(self) -> None:
        run = _make_auto_run(52, head_sha=OTHER_HEAD, updated_at="2026-12-30T10:01:10Z")
        job = _make_job(52, 72, head_sha=OTHER_HEAD, slot="skipped", tag="skipped", completed_at="2026-12-30T10:01:10Z")
        log = f"Recovered Release dispatch for {TAG} at {HEAD}\n"
        api = {
            RUNS_ENDPOINT: {"total_count": 1, "workflow_runs": [run]},
            f"repos/{REPO}/actions/runs/52/attempts/1/jobs?per_page=20": {"jobs": [job]},
            f"repos/{REPO}/actions/jobs/72/logs": log,
        }
        code, payload, _ = self._run_guard(api)
        self.assertEqual(code, 0)
        self.assertEqual(payload["decision"], "defer")
        self.assertEqual(payload["reason"], "other_head_request")

    def test_defers_when_another_auto_release_run_is_active(self) -> None:
        active = _make_auto_run(88, status="in_progress", conclusion="")
        api = {
            RUNS_ENDPOINT: {"total_count": 2, "workflow_runs": [_make_auto_run(99, status="in_progress", conclusion=""), active]},
        }
        code, payload, _ = self._run_guard(api)
        self.assertEqual(code, 0)
        self.assertEqual(payload["decision"], "defer")
        self.assertEqual(payload["prior_run_id"], 88)
        self.assertEqual(payload["reason"], "active_auto_release")

    def test_ignores_newer_queued_attempt_one_run_waiting_behind_current_run(self) -> None:
        for queued_status in ("requested", "waiting", "pending", "queued"):
            newer_queued = _make_auto_run(
                105,
                event="schedule",
                status=queued_status,
                conclusion="",
                run_attempt=1,
                updated_at="2026-12-30T10:01:55Z",
            )
            api = {
                RUNS_ENDPOINT: {
                    "total_count": 2,
                    "workflow_runs": [
                        newer_queued,
                        _make_auto_run(99, status="in_progress", conclusion=""),
                    ],
                },
            }
            code, payload, stderr = self._run_guard(api, current_run_id=99)
            self.assertEqual(code, 0, f"{queued_status}: {stderr}")
            self.assertEqual(payload["decision"], "allow", queued_status)

    def test_defers_for_newer_in_progress_or_older_or_rerun_queued_runs(self) -> None:
        cases = [
            ("newer_in_progress", _make_auto_run(105, status="in_progress", conclusion="", run_attempt=1)),
            ("older_queued", _make_auto_run(88, status="queued", conclusion="", run_attempt=1)),
            ("newer_queued_rerun", _make_auto_run(105, status="queued", conclusion="", run_attempt=2)),
            ("newer_queued_missing_attempt", {**_make_auto_run(105, status="queued", conclusion=""), "run_attempt": None}),
            ("newer_queued_bool_attempt", {**_make_auto_run(105, status="queued", conclusion=""), "run_attempt": True}),
        ]
        for label, other_run in cases:
            api = {
                RUNS_ENDPOINT: {
                    "total_count": 2,
                    "workflow_runs": [
                        other_run,
                        _make_auto_run(99, status="in_progress", conclusion=""),
                    ],
                },
            }
            code, payload, stderr = self._run_guard(api, current_run_id=99)
            self.assertEqual(code, 0, f"{label}: {stderr}")
            self.assertEqual(payload["decision"], "defer", label)
            self.assertEqual(payload["prior_run_id"], other_run["id"], label)
            self.assertEqual(payload["reason"], "active_auto_release", label)

    def test_rejects_malformed_repo_argument(self) -> None:
        for bad_repo in ("", "owner", "../evil", "owner/..", "./repo", "owner/repo/extra", "owner/repo?x=1", "owner/repo#frag"):
            proc = subprocess.run(
                [
                    sys.executable,
                    str(GUARD_SCRIPT),
                    "--repo",
                    bad_repo,
                    "--tag",
                    TAG,
                    "--tag-sha",
                    HEAD,
                    "--current-run-id",
                    "99",
                    "--now",
                    "2026-12-30T10:02:00Z",
                ],
                text=True,
                capture_output=True,
                timeout=15,
            )
            self.assertNotEqual(proc.returncode, 0, bad_repo)
            payload = json.loads(proc.stdout)
            self.assertEqual(payload["decision"], "error", bad_repo)
            self.assertEqual(payload["reason"], "invalid_arguments", bad_repo)

    def test_allows_recovery_when_prior_dispatch_is_outside_grace_window(self) -> None:
        old = _make_auto_run(40, updated_at="2026-12-30T09:50:00Z")
        api = {RUNS_ENDPOINT: {"total_count": 1, "workflow_runs": [old]}}
        code, payload, _ = self._run_guard(api, now="2026-12-30T10:02:00Z", grace_seconds=300)
        self.assertEqual(code, 0)
        self.assertEqual(payload["decision"], "allow")

    def test_allows_recovery_when_recent_run_only_deferred_without_dispatching(self) -> None:
        run = _make_auto_run(53, updated_at="2026-12-30T10:01:30Z")
        job = _make_job(53, 73, slot="skipped", tag="skipped", completed_at="2026-12-30T10:01:30Z")
        log = "Deferred release cut because Release v1.0.0 is still in_progress\n"
        api = {
            RUNS_ENDPOINT: {"total_count": 1, "workflow_runs": [run]},
            f"repos/{REPO}/actions/runs/53/attempts/1/jobs?per_page=20": {"jobs": [job]},
            f"repos/{REPO}/actions/jobs/73/logs": log,
        }
        code, payload, _ = self._run_guard(api)
        self.assertEqual(code, 0)
        self.assertEqual(payload["decision"], "allow")

    def test_fails_closed_on_empty_log_and_truncated_reconcile_only(self) -> None:
        run = _make_auto_run(54, updated_at="2026-12-30T10:01:30Z")
        job = _make_job(54, 74, slot="skipped", tag="skipped", completed_at="2026-12-30T10:01:30Z")
        for log_body, expected_reason in (
            ("", "empty_job_log"),
            ("   \n\t ", "empty_job_log"),
            ("2026-12-30T10:01:29Z normal setup output without receipt\n", "ambiguous_reconcile_only_run"),
        ):
            api = {
                RUNS_ENDPOINT: {"total_count": 1, "workflow_runs": [run]},
                f"repos/{REPO}/actions/runs/54/attempts/1/jobs?per_page=20": {"jobs": [job]},
                f"repos/{REPO}/actions/jobs/74/logs": log_body,
            }
            code, payload, stderr = self._run_guard(api)
            self.assertNotEqual(code, 0, log_body)
            self.assertEqual(payload["decision"], "error")
            self.assertEqual(payload["reason"], expected_reason)
            self.assertIn(expected_reason, stderr)

    def test_skips_concurrency_cancelled_runs_that_never_started_dispatch_steps(self) -> None:
        cancelled_no_jobs = _make_auto_run(55, conclusion="cancelled", updated_at="2026-12-30T10:01:40Z")
        cancelled_empty_steps = _make_auto_run(56, conclusion="cancelled", updated_at="2026-12-30T10:01:45Z")
        job_empty = _make_job(
            56,
            76,
            status="completed",
            conclusion="cancelled",
            completed_at="2026-12-30T10:01:45Z",
            steps=[],
        )
        api = {
            RUNS_ENDPOINT: {"total_count": 2, "workflow_runs": [cancelled_no_jobs, cancelled_empty_steps]},
            f"repos/{REPO}/actions/runs/55/attempts/1/jobs?per_page=20": {"jobs": []},
            f"repos/{REPO}/actions/runs/56/attempts/1/jobs?per_page=20": {"jobs": [job_empty]},
            f"repos/{REPO}/actions/jobs/76/logs": {"__code__": 1, "stderr": "HTTP 404: Not Found"},
        }
        code, payload, _ = self._run_guard(api)
        self.assertEqual(code, 0)
        self.assertEqual(payload["decision"], "allow")

    def test_defers_on_non_success_run_that_dispatched_and_ignores_echo_spoofing(self) -> None:
        failed_dispatched = _make_auto_run(57, conclusion="failure", updated_at="2026-12-30T10:01:40Z")
        job_57 = _make_job(57, 77, conclusion="failure", completed_at="2026-12-30T10:01:40Z")
        api_dispatched = {
            RUNS_ENDPOINT: {"total_count": 1, "workflow_runs": [failed_dispatched]},
            f"repos/{REPO}/actions/runs/57/attempts/1/jobs?per_page=20": {"jobs": [job_57]},
            f"repos/{REPO}/actions/jobs/77/logs": f"Recovered Release dispatch for {TAG} at {HEAD}\npost-step failed\n",
        }
        code, payload, _ = self._run_guard(api_dispatched)
        self.assertEqual(code, 0)
        self.assertEqual(payload["decision"], "defer")
        self.assertEqual(payload["reason"], "non_success_run_dispatched_tag")

        api_spoofed = {
            RUNS_ENDPOINT: {"total_count": 1, "workflow_runs": [failed_dispatched]},
            f"repos/{REPO}/actions/runs/57/attempts/1/jobs?per_page=20": {"jobs": [job_57]},
            f"repos/{REPO}/actions/jobs/77/logs": f'echo "Dispatched Release for {TAG} on the verified main commit {HEAD} (no version PR)"\n',
        }
        code2, payload2, _ = self._run_guard(api_spoofed)
        self.assertEqual(code2, 0)
        self.assertEqual(payload2["decision"], "allow")

    def test_fails_closed_on_conflicting_dual_sha_markers(self) -> None:
        failed = _make_auto_run(58, conclusion="failure", updated_at="2026-12-30T10:01:40Z")
        job = _make_job(58, 78, conclusion="failure", completed_at="2026-12-30T10:01:40Z")
        log = (
            f"Recovered Release dispatch for {TAG} at {HEAD}\n"
            f"Recovered Release dispatch for {TAG} at {OTHER_HEAD}\n"
        )
        api = {
            RUNS_ENDPOINT: {"total_count": 1, "workflow_runs": [failed]},
            f"repos/{REPO}/actions/runs/58/attempts/1/jobs?per_page=20": {"jobs": [job]},
            f"repos/{REPO}/actions/jobs/78/logs": log,
        }
        code, payload, _ = self._run_guard(api)
        self.assertNotEqual(code, 0)
        self.assertEqual(payload["decision"], "error")
        self.assertEqual(payload["reason"], "tag_sha_mismatch")

    def test_checks_earlier_rerun_attempt_when_latest_attempt_did_not_dispatch(self) -> None:
        rerun = _make_auto_run(59, run_attempt=2, conclusion="cancelled", updated_at="2026-12-30T10:01:45Z")
        job_attempt2 = _make_job(59, 792, run_attempt=2, conclusion="cancelled", completed_at="2026-12-30T10:01:45Z", steps=[])
        job_attempt1 = _make_job(59, 791, run_attempt=1, conclusion="success", completed_at="2026-12-30T10:01:00Z")
        log_attempt1 = f"Dispatched Release for {TAG} on the verified main commit {HEAD} (no version PR)\n"
        api = {
            RUNS_ENDPOINT: {"total_count": 1, "workflow_runs": [rerun]},
            f"repos/{REPO}/actions/runs/59/attempts/2/jobs?per_page=20": {"jobs": [job_attempt2]},
            f"repos/{REPO}/actions/runs/59/attempts/1/jobs?per_page=20": {"jobs": [job_attempt1]},
            f"repos/{REPO}/actions/jobs/791/logs": log_attempt1,
        }
        code, payload, _ = self._run_guard(api)
        self.assertEqual(code, 0)
        self.assertEqual(payload["decision"], "defer")
        self.assertEqual(payload["prior_run_id"], 59)
        self.assertEqual(payload["reason"], "new_tag_request")

    def test_fails_closed_on_pagination_truncation_within_grace_window_and_zero_run_id(self) -> None:
        recent = _make_auto_run(60, updated_at="2026-12-30T10:01:30Z")
        job = _make_job(60, 80, slot="skipped", tag="skipped", completed_at="2026-12-30T10:01:30Z")
        api = {
            RUNS_ENDPOINT: {"total_count": 150, "workflow_runs": [recent]},
            f"repos/{REPO}/actions/runs/60/attempts/1/jobs?per_page=20": {"jobs": [job]},
            f"repos/{REPO}/actions/jobs/80/logs": "Deferred release cut because Release v1.0.0 is still in_progress\n",
        }
        code, payload, _ = self._run_guard(api)
        self.assertNotEqual(code, 0)
        self.assertEqual(payload["reason"], "runs_list_truncated_within_grace_window")

        # Anomalous total_count > 0 with empty workflow_runs must also fail closed.
        code_empty_trunc, payload_empty_trunc, _ = self._run_guard(
            {RUNS_ENDPOINT: {"total_count": 5, "workflow_runs": []}}
        )
        self.assertNotEqual(code_empty_trunc, 0)
        self.assertEqual(payload_empty_trunc["reason"], "runs_list_truncated_within_grace_window")

        code_zero, payload_zero, _ = self._run_guard({}, current_run_id=0)
        self.assertNotEqual(code_zero, 0)
        self.assertEqual(payload_zero["reason"], "invalid_arguments")

    def test_retries_transient_job_log_404_and_fails_closed_on_persistent_error(self) -> None:
        run = _make_auto_run(61, updated_at="2026-12-30T10:01:30Z")
        job = _make_job(61, 81, completed_at="2026-12-30T10:01:30Z")
        log = f"Dispatched Release for {TAG} on the verified main commit {HEAD} (no version PR)\n"
        api_flaky = {
            RUNS_ENDPOINT: {"total_count": 1, "workflow_runs": [run]},
            f"repos/{REPO}/actions/runs/61/attempts/1/jobs?per_page=20": {"jobs": [job]},
            f"repos/{REPO}/actions/jobs/81/logs": [
                {"__code__": 1, "stderr": "HTTP 404: log not ready"},
                log,
            ],
        }
        code, payload, _ = self._run_guard(api_flaky)
        self.assertEqual(code, 0)
        self.assertEqual(payload["decision"], "defer")

        api_down = {
            RUNS_ENDPOINT: {"__code__": 1, "stderr": "API rate limit exceeded"},
        }
        code_down, payload_down, stderr_down = self._run_guard(api_down)
        self.assertNotEqual(code_down, 0)
        self.assertEqual(payload_down["decision"], "error")
        self.assertIn("rate limit", payload_down.get("detail", ""))
        self.assertIn("runs_list_unavailable", stderr_down)


class AutoReleaseReconcileShellIntegrationTests(unittest.TestCase):
    def _run_reconcile_shell(
        self,
        fake_state: dict,
        *,
        force: str = "false",
        extra_fix_commit: bool = False,
    ) -> tuple[int, str, str, list[list[str]], str]:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            repo_dir = tmp_path / "repo"
            origin_dir = tmp_path / "origin.git"
            bin_dir = tmp_path / "bin"
            bin_dir.mkdir()
            subprocess.run(["git", "init", "--bare", str(origin_dir)], check=True, capture_output=True)
            subprocess.run(["git", "init", "-b", "main", str(repo_dir)], check=True, capture_output=True)
            subprocess.run(["git", "-C", str(repo_dir), "config", "user.email", "test@example.invalid"], check=True)
            subprocess.run(["git", "-C", str(repo_dir), "config", "user.name", "Test"], check=True)
            subprocess.run(["git", "-C", str(repo_dir), "remote", "add", "origin", str(origin_dir)], check=True)
            rel_tools = repo_dir / "tools" / "release"
            rel_tools.mkdir(parents=True)
            for name in (
                "plan_release.py",
                "observe_auto_release.py",
                "guard_duplicate_release_dispatch.py",
            ):
                src = REPO_ROOT / "tools" / "release" / name
                (rel_tools / name).write_text(src.read_text(encoding="utf-8"), encoding="utf-8")
            subprocess.run(["git", "-C", str(repo_dir), "add", "."], check=True)
            subprocess.run(["git", "-C", str(repo_dir), "commit", "-m", "fix: initial"], check=True, capture_output=True)
            subprocess.run(["git", "-C", str(repo_dir), "tag", TAG], check=True)
            tag_sha = subprocess.check_output(["git", "-C", str(repo_dir), "rev-parse", "HEAD"], text=True).strip()
            if extra_fix_commit:
                (repo_dir / "extra.txt").write_text("hotfix\n", encoding="utf-8")
                subprocess.run(["git", "-C", str(repo_dir), "add", "extra.txt"], check=True)
                subprocess.run(["git", "-C", str(repo_dir), "commit", "-m", "fix: follow-up"], check=True, capture_output=True)
            subprocess.run(["git", "-C", str(repo_dir), "push", "origin", "main", "--tags"], check=True, capture_output=True)
            head_sha = subprocess.check_output(["git", "-C", str(repo_dir), "rev-parse", "HEAD"], text=True).strip()

            serialized = json.dumps(fake_state).replace(HEAD, tag_sha)
            state_obj = json.loads(serialized)
            state_obj["tag"] = TAG
            state_file = tmp_path / "state.json"
            gh_log = tmp_path / "gh.log"
            counter_file = tmp_path / "counts.json"
            gh_output = tmp_path / "github_output.txt"
            gh_output.write_text("", encoding="utf-8")
            state_file.write_text(json.dumps(state_obj), encoding="utf-8")
            _write_fake_gh(bin_dir, state_file, gh_log, counter_file)

            env = os.environ.copy()
            env["PATH"] = f"{bin_dir}:{env.get('PATH', '')}"
            env["GITHUB_SHA"] = head_sha
            env["GITHUB_REPOSITORY"] = REPO
            env["GITHUB_RUN_ID"] = "99"
            env["GITHUB_OUTPUT"] = str(gh_output)
            env["GH_TOKEN"] = "fake-release-pat"
            env["ACTIONS_TOKEN"] = "fake-actions-token"
            env["FORCE"] = force
            env["ALLOW_GUARDED_BATCH"] = "false"
            env["DUPLICATE_DISPATCH_GUARD_NOW"] = "2026-12-30T10:02:00Z"
            env["DUPLICATE_DISPATCH_GUARD_RETRY_DELAY"] = "0"

            proc = subprocess.run(
                ["bash", "-euo", "pipefail", "-c", _extract_reconcile_bash()],
                cwd=repo_dir,
                env=env,
                text=True,
                capture_output=True,
                timeout=20,
            )
            calls = [
                json.loads(line)
                for line in gh_log.read_text(encoding="utf-8").splitlines()
                if line.strip()
            ] if gh_log.exists() else []
            return proc.returncode, proc.stdout, proc.stderr, calls, gh_output.read_text(encoding="utf-8")

    def test_workflow_shell_blocks_duplicate_even_with_force_or_newer_fix_commit(self) -> None:
        run = _make_auto_run(50, updated_at="2026-12-30T10:01:00Z")
        job = _make_job(50, 70, completed_at="2026-12-30T10:01:00Z")
        log = f"Dispatched Release for {TAG} on the verified main commit {HEAD} (no version PR)\n"
        state = {
            "release_view": {"code": 1, "stderr": "release not found"},
            "release_runs": [],
            "api": {
                RUNS_ENDPOINT: {"total_count": 1, "workflow_runs": [run]},
                f"repos/{REPO}/actions/runs/50/attempts/1/jobs?per_page=20": {"jobs": [job]},
                f"repos/{REPO}/actions/jobs/70/logs": log,
            },
        }
        for force, extra_fix in (("false", False), ("true", False), ("false", True)):
            code, stdout, stderr, calls, outputs = self._run_reconcile_shell(
                state, force=force, extra_fix_commit=extra_fix
            )
            self.assertEqual(code, 0, stderr)
            self.assertIn("Deferred duplicate Release dispatch", stdout)
            self.assertIn("recovered=true", outputs)
            self.assertNotIn("abandoned_tag=", outputs)
            self.assertEqual([c for c in calls if c[:2] == ["workflow", "run"]], [])

    def test_workflow_shell_guards_lagging_recovery_and_allows_fast_fail_post_checkout_race(self) -> None:
        # Case A: Visible Release v1.0.1 failed/timed_out at 09:50; Auto Release 50 dispatched recovery at 10:01.
        run = _make_auto_run(50, updated_at="2026-12-30T10:01:04Z")
        job = _make_job(50, 70, slot="skipped", tag="skipped", completed_at="2026-12-30T10:01:04Z")
        log = f"Recovered Release dispatch for {TAG} at {HEAD}\n"
        for conclusion in ("failure", "timed_out"):
            state_lagging = {
                "release_view": {"code": 0, "stdout": json.dumps({"isDraft": True})},
                "release_runs": [{
                    "displayTitle": f"Release {TAG}",
                    "status": "completed",
                    "conclusion": conclusion,
                    "createdAt": "2026-12-30T09:49:00Z",
                    "updatedAt": "2026-12-30T09:50:00Z",
                }],
                "api": {
                    RUNS_ENDPOINT: {"total_count": 1, "workflow_runs": [run]},
                    f"repos/{REPO}/actions/runs/50/attempts/1/jobs?per_page=20": {"jobs": [job]},
                    f"repos/{REPO}/actions/jobs/70/logs": log,
                },
            }
            code, stdout, stderr, calls, outputs = self._run_reconcile_shell(state_lagging)
            self.assertEqual(code, 0, stderr)
            self.assertIn("Deferred duplicate Release dispatch", stdout)
            self.assertIn("recovered=true", outputs)
            self.assertEqual([c for c in calls if c[:2] == ["workflow", "run"]], [])

        # Case B: Post actions/checkout@v4 race on a fast-failing Release:
        # Auto Release 50 dispatched Release at 10:00:01 (R1.createdAt), finished Post checkout at 10:00:04 (Run50.updated_at),
        # and R1 failed fast at 10:00:40 (R1.updatedAt). Because Run50.updated_at <= R1.updatedAt, immediate recovery proceeds!
        fast_run = _make_auto_run(50, updated_at="2026-12-30T10:00:04Z")
        fast_job = _make_job(50, 70, completed_at="2026-12-30T10:00:04Z")
        fast_log = f"Dispatched Release for {TAG} on the verified main commit {HEAD} (no version PR)\n"
        state_fast_fail = {
            "release_view": {"code": 0, "stdout": json.dumps({"isDraft": True})},
            "release_runs": [{
                "displayTitle": f"Release {TAG}",
                "status": "completed",
                "conclusion": "failure",
                "createdAt": "2026-12-30T10:00:01Z",
                "updatedAt": "2026-12-30T10:00:40Z",
            }],
            "api": {
                RUNS_ENDPOINT: {"total_count": 1, "workflow_runs": [fast_run]},
                f"repos/{REPO}/actions/runs/50/attempts/1/jobs?per_page=20": {"jobs": [fast_job]},
                f"repos/{REPO}/actions/jobs/70/logs": fast_log,
            },
        }
        code2, stdout2, stderr2, calls2, _ = self._run_reconcile_shell(state_fast_fail)
        self.assertEqual(code2, 0, stderr2)
        self.assertIn(f"Recovered Release dispatch for {TAG}", stdout2)
        self.assertEqual(len([c for c in calls2 if c[:2] == ["workflow", "run"]]), 1)

    def test_workflow_shell_surfaces_clear_error_when_guard_fails_closed(self) -> None:
        state = {
            "release_view": {"code": 1, "stderr": "release not found"},
            "release_runs": [],
            "api": {RUNS_ENDPOINT: {"__code__": 1, "stderr": "502 Bad Gateway"}},
        }
        code, stdout, stderr, calls, _ = self._run_reconcile_shell(state)
        self.assertNotEqual(code, 0)
        self.assertIn("::error::duplicate release dispatch guard failed", stdout)
        self.assertIn("runs_list_unavailable", stdout + stderr)
        self.assertEqual([c for c in calls if c[:2] == ["workflow", "run"]], [])

    def test_workflow_shell_emits_deferred_marker_when_release_is_in_progress(self) -> None:
        state = {
            "release_view": {"code": 0, "stdout": json.dumps({"isDraft": True})},
            "release_runs": [{
                "displayTitle": f"Release {TAG}",
                "status": "in_progress",
                "conclusion": "",
                "updatedAt": "2026-12-30T10:00:00Z",
            }],
            "api": {},
        }
        code, stdout, stderr, calls, outputs = self._run_reconcile_shell(state)
        self.assertEqual(code, 0, stderr)
        self.assertIn(f"Deferred release cut because Release {TAG} is still in_progress", stdout)
        self.assertIn("recovered=true", outputs)
        self.assertEqual([c for c in calls if c[:2] == ["workflow", "run"]], [])

    def test_workflow_shell_still_recovers_when_no_recent_dispatch_exists(self) -> None:
        old = _make_auto_run(40, updated_at="2026-12-30T09:40:00Z")
        state = {
            "release_view": {"code": 1, "stderr": "release not found"},
            "release_runs": [],
            "api": {RUNS_ENDPOINT: {"total_count": 1, "workflow_runs": [old]}},
        }
        code, stdout, stderr, calls, outputs = self._run_reconcile_shell(state)
        self.assertEqual(code, 0, stderr)
        self.assertIn(f"Recovered Release dispatch for {TAG}", stdout)
        self.assertIn("recovered=true", outputs)
        self.assertEqual(len([c for c in calls if c[:2] == ["workflow", "run"]]), 1)


if __name__ == "__main__":
    unittest.main()
