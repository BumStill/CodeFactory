#!/usr/bin/env python3
"""Tests for nightly smoke receipt build-identity verification and workflow wiring."""
from __future__ import annotations

import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest

REPO_ROOT = Path(__file__).resolve().parents[1]
WORKFLOW_PATH = REPO_ROOT / ".github/workflows/unattended-long-task-nightly.yml"
VERIFIER_SCRIPT = REPO_ROOT / "tools/verify/verify_nightly_smoke_receipt.py"

OTHER_SHA = "b" * 40


def _git(repo: Path, *args: str) -> str:
    proc = subprocess.run(
        ["git", *args],
        cwd=repo,
        text=True,
        encoding="utf-8",
        capture_output=True,
        check=True,
    )
    return proc.stdout.strip()


def _init_temp_git_repo(root: Path) -> str:
    _git(root, "init", "-b", "main")
    _git(root, "config", "user.name", "Synthetic Verifier")
    _git(root, "config", "user.email", "synthetic@example.invalid")
    (root / "README.txt").write_text("hello\n", encoding="utf-8")
    _git(root, "add", "README.txt")
    _git(root, "commit", "-m", "init")
    return _git(root, "rev-parse", "HEAD")


def _valid_unattended_receipt(build_sha: str, **overrides: object) -> dict[str, object]:
    payload: dict[str, object] = {
        "ok": True,
        "scenario_id": "HLT-001",
        "build_git_sha": build_sha,
        "phase_one_was_hard_killed": True,
        "process_restart_observed": True,
        "same_objective": True,
        "user_message_count": 1,
        "human_prompt_count": 0,
        "side_effect_receipt_count": 1,
        "replay_call_link_count": 2,
        "objective_status": "completed",
        "provider_request_count": 5,
        "legacy_incident_converged_to_failed": True,
        "convergence_notice_count": 1,
        "incident_status": "resolved",
        "legacy_convergence_provider_requests": 0,
        "session_order_preserved": True,
        "second_restart_mutations": 0,
        "live_owner_count": 0,
        "claimable_remediation_count": 0,
        "artifact_verified": True,
        "cleanup_ok": True,
    }
    payload.update(overrides)
    return payload


class NightlySmokeBuildIdentityVerifierTests(unittest.TestCase):
    def _run_verifier(
        self,
        args: list[str],
        *,
        env_extra: dict[str, str | None] | None = None,
    ) -> tuple[int, dict, str]:
        env = os.environ.copy()
        env.pop("CODEFACTORY_BUILD_GIT_SHA", None)
        if env_extra:
            for key, value in env_extra.items():
                if value is None:
                    env.pop(key, None)
                else:
                    env[key] = value
        proc = subprocess.run(
            [sys.executable, str(VERIFIER_SCRIPT), *args],
            env=env,
            text=True,
            encoding="utf-8",
            capture_output=True,
            timeout=15,
        )
        payload = json.loads(proc.stdout) if proc.stdout.strip() else {}
        return proc.returncode, payload, proc.stderr

    def test_verify_checkout_passes_when_expected_head_and_env_match(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            repo.mkdir()
            head = _init_temp_git_repo(repo)
            code, payload, stderr = self._run_verifier(
                [
                    "verify-checkout",
                    "--repo",
                    str(repo),
                    "--expected-sha",
                    head,
                    "--build-env",
                    "CODEFACTORY_BUILD_GIT_SHA",
                ],
                env_extra={"CODEFACTORY_BUILD_GIT_SHA": head},
            )
            self.assertEqual(code, 0, stderr)
            self.assertTrue(payload["ok"])
            self.assertEqual(payload["expected_sha"], head)
            self.assertEqual(payload["checkout_head_sha"], head)

    def test_verify_checkout_rejects_mismatched_head_dirty_tree_or_bad_build_env(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            repo.mkdir()
            head = _init_temp_git_repo(repo)

            # Wrong expected SHA vs HEAD
            code, payload, _ = self._run_verifier(
                [
                    "verify-checkout",
                    "--repo",
                    str(repo),
                    "--expected-sha",
                    OTHER_SHA,
                    "--build-env",
                    "CODEFACTORY_BUILD_GIT_SHA",
                ],
                env_extra={"CODEFACTORY_BUILD_GIT_SHA": OTHER_SHA},
            )
            self.assertNotEqual(code, 0)
            self.assertEqual(payload["reason"], "checkout_head_mismatch")

            # Missing build env
            code, payload, _ = self._run_verifier(
                [
                    "verify-checkout",
                    "--repo",
                    str(repo),
                    "--expected-sha",
                    head,
                    "--build-env",
                    "CODEFACTORY_BUILD_GIT_SHA",
                ],
            )
            self.assertNotEqual(code, 0)
            self.assertEqual(payload["reason"], "build_env_missing_or_mismatch")

            # Wrong build env
            code, payload, _ = self._run_verifier(
                [
                    "verify-checkout",
                    "--repo",
                    str(repo),
                    "--expected-sha",
                    head,
                    "--build-env",
                    "CODEFACTORY_BUILD_GIT_SHA",
                ],
                env_extra={"CODEFACTORY_BUILD_GIT_SHA": OTHER_SHA},
            )
            self.assertNotEqual(code, 0)
            self.assertEqual(payload["reason"], "build_env_missing_or_mismatch")

            # Invalid expected SHA (uppercase / short / unknown / trailing newline)
            for bad_sha in ("", "unknown", head.upper(), head[:12], f"{head}\n"):
                code, payload, _ = self._run_verifier(
                    ["verify-checkout", "--repo", str(repo), "--expected-sha", bad_sha],
                )
                self.assertNotEqual(code, 0, repr(bad_sha))
                self.assertEqual(payload["reason"], "invalid_expected_sha", repr(bad_sha))

            # Empty --build-env and --repo must fail closed
            code, payload, _ = self._run_verifier(
                ["verify-checkout", "--repo", str(repo), "--expected-sha", head, "--build-env", ""],
            )
            self.assertNotEqual(code, 0)
            self.assertEqual(payload["reason"], "invalid_build_env_name")

            code, payload, _ = self._run_verifier(
                ["verify-checkout", "--repo", "", "--expected-sha", head],
            )
            self.assertNotEqual(code, 0)
            self.assertEqual(payload["reason"], "repo_not_found")

            # GIT_DIR / GIT_WORK_TREE override env vars must be scrubbed so foreign repos cannot spoof HEAD
            other_repo = Path(tmp) / "other_repo"
            other_repo.mkdir()
            _init_temp_git_repo(other_repo)
            (other_repo / "other.txt").write_text("distinct\n", encoding="utf-8")
            _git(other_repo, "add", "other.txt")
            _git(other_repo, "commit", "-m", "distinct commit")
            other_head = _git(other_repo, "rev-parse", "HEAD")
            self.assertNotEqual(other_head, head)
            code, payload, stderr = self._run_verifier(
                ["verify-checkout", "--repo", str(repo), "--expected-sha", head],
                env_extra={"GIT_DIR": str(other_repo / ".git"), "GIT_WORK_TREE": str(other_repo)},
            )
            self.assertEqual(code, 0, stderr)
            self.assertEqual(payload["checkout_head_sha"], head)

            # Untracked build artifact is allowed, but modified tracked file is rejected
            (repo / "untracked.tmp").write_text("build cache\n", encoding="utf-8")
            code, payload, stderr = self._run_verifier(
                ["verify-checkout", "--repo", str(repo), "--expected-sha", head],
            )
            self.assertEqual(code, 0, stderr)

            (repo / "README.txt").write_text("mutated\n", encoding="utf-8")
            code, payload, _ = self._run_verifier(
                ["verify-checkout", "--repo", str(repo), "--expected-sha", head],
            )
            self.assertNotEqual(code, 0)
            self.assertEqual(payload["reason"], "checkout_dirty_tracked_files")

    def test_verify_receipt_accepts_exact_match_and_rejects_missing_unknown_malformed_or_wrong_sha(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            repo = tmp_path / "repo"
            repo.mkdir()
            head = _init_temp_git_repo(repo)
            receipt = tmp_path / "receipt.json"

            # Empty --receipt fails closed
            code, payload, _ = self._run_verifier(
                ["verify-receipt", "--receipt", "", "--expected-sha", head],
            )
            self.assertNotEqual(code, 0)
            self.assertEqual(payload["reason"], "receipt_missing")

            # Exact valid match
            receipt.write_text(json.dumps(_valid_unattended_receipt(head)), encoding="utf-8")
            code, payload, stderr = self._run_verifier(
                [
                    "verify-receipt",
                    "--receipt",
                    str(receipt),
                    "--repo",
                    str(repo),
                    "--expected-sha",
                    head,
                    "--build-env",
                    "CODEFACTORY_BUILD_GIT_SHA",
                    "--entry",
                    "unattended-windows",
                ],
                env_extra={"CODEFACTORY_BUILD_GIT_SHA": head},
            )
            self.assertEqual(code, 0, stderr)
            self.assertTrue(payload["ok"])
            self.assertEqual(payload["receipt_build_git_sha"], head)

            # Missing build_git_sha
            missing_obj = _valid_unattended_receipt(head)
            del missing_obj["build_git_sha"]
            receipt.write_text(json.dumps(missing_obj), encoding="utf-8")
            code, payload, _ = self._run_verifier(
                ["verify-receipt", "--receipt", str(receipt), "--expected-sha", head],
            )
            self.assertNotEqual(code, 0)
            self.assertEqual(payload["reason"], "receipt_build_sha_missing")

            # Unknown build_git_sha
            receipt.write_text(json.dumps(_valid_unattended_receipt("unknown")), encoding="utf-8")
            code, payload, _ = self._run_verifier(
                ["verify-receipt", "--receipt", str(receipt), "--expected-sha", head],
            )
            self.assertNotEqual(code, 0)
            self.assertEqual(payload["reason"], "receipt_build_sha_unknown")

            # Wrong commit SHA
            wrong = OTHER_SHA if head != OTHER_SHA else "c" * 40
            receipt.write_text(json.dumps(_valid_unattended_receipt(wrong)), encoding="utf-8")
            code, payload, _ = self._run_verifier(
                ["verify-receipt", "--receipt", str(receipt), "--expected-sha", head],
            )
            self.assertNotEqual(code, 0)
            self.assertEqual(payload["reason"], "receipt_build_sha_mismatch")

            # Malformed values (null, int, uppercase, short, whitespace, newline)
            for bad_val in (None, 123, "", head.upper(), head[:8], f" {head} ", f"{head}\n"):
                receipt.write_text(json.dumps(_valid_unattended_receipt(bad_val)), encoding="utf-8")
                code, payload, _ = self._run_verifier(
                    ["verify-receipt", "--receipt", str(receipt), "--expected-sha", head],
                )
                self.assertNotEqual(code, 0, repr(bad_val))
                self.assertEqual(payload["reason"], "receipt_build_sha_invalid", repr(bad_val))

            # Duplicate JSON key spoofing
            receipt.write_text(
                f'{{"ok": true, "build_git_sha": "unknown", "build_git_sha": "{head}"}}',
                encoding="utf-8",
            )
            code, payload, _ = self._run_verifier(
                ["verify-receipt", "--receipt", str(receipt), "--expected-sha", head],
            )
            self.assertNotEqual(code, 0)
            self.assertEqual(payload["reason"], "receipt_invalid_json")

            # Non-object JSON
            receipt.write_text("[]", encoding="utf-8")
            code, payload, _ = self._run_verifier(
                ["verify-receipt", "--receipt", str(receipt), "--expected-sha", head],
            )
            self.assertNotEqual(code, 0)
            self.assertEqual(payload["reason"], "receipt_not_object")

            # Symlink receipt rejected (tolerate WinError 1314 only on non-elevated Windows dev machines)
            real_receipt = tmp_path / "real.json"
            real_receipt.write_text(json.dumps(_valid_unattended_receipt(head)), encoding="utf-8")
            link_receipt = tmp_path / "link.json"
            try:
                link_receipt.symlink_to(real_receipt)
            except OSError as exc:
                if not (os.name == "nt" and getattr(exc, "winerror", None) == 1314):
                    raise
            else:
                code, payload, _ = self._run_verifier(
                    ["verify-receipt", "--receipt", str(link_receipt), "--expected-sha", head],
                )
                self.assertNotEqual(code, 0)
                self.assertEqual(payload["reason"], "receipt_symlink_rejected")


class NightlyWorkflowContractAndShellTests(unittest.TestCase):
    def _find_step(self, job_name: str, step_id: str) -> dict[str, object]:
        lines = WORKFLOW_PATH.read_text(encoding="utf-8").splitlines()
        in_job = False
        job_lines: list[str] = []
        for line in lines:
            if line.startswith("  ") and not line.startswith("    ") and line.strip().endswith(":"):
                current_job = line.strip()[:-1]
                if in_job:
                    break
                if current_job == job_name:
                    in_job = True
                continue
            if in_job:
                job_lines.append(line)
        self.assertTrue(in_job, f"job {job_name!r} not found")

        steps: list[list[str]] = []
        current: list[str] | None = None
        for line in job_lines:
            if line.startswith("      - "):
                if current is not None:
                    steps.append(current)
                current = [line]
            elif current is not None:
                current.append(line)
        if current is not None:
            steps.append(current)

        for block in steps:
            found_id = None
            env_map: dict[str, str] = {}
            run_lines: list[str] = []
            idx = 0
            while idx < len(block):
                stripped = block[idx].strip()
                if stripped.startswith("id:"):
                    found_id = stripped.partition(":")[2].strip()
                elif stripped == "env:":
                    idx += 1
                    while idx < len(block):
                        env_line = block[idx]
                        if not env_line.strip():
                            idx += 1
                            continue
                        if len(env_line) - len(env_line.lstrip(" ")) <= 8:
                            break
                        key, _, val = env_line.strip().partition(":")
                        env_map[key.strip()] = val.strip().strip("'\"")
                        idx += 1
                    continue
                elif stripped == "run: |":
                    idx += 1
                    while idx < len(block):
                        run_line = block[idx]
                        if run_line.strip() and len(run_line) - len(run_line.lstrip(" ")) < 10:
                            break
                        run_lines.append(run_line[10:] if len(run_line) >= 10 else "")
                        idx += 1
                    continue
                idx += 1
            if found_id == step_id:
                return {"id": found_id, "env": env_map, "run": "\n".join(run_lines) + "\n"}
        raise AssertionError(f"step {step_id!r} not found in job {job_name!r}")

    def test_all_four_nightly_smoke_entries_bind_expected_checkout_compile_and_receipt_sha(self) -> None:
        entries = [
            (
                "historical-scenario-matrix",
                "unattended_smoke",
                "--unattended-long-task-smoke",
                ["$smoke.ok", 'HLT-001', "$smoke.phase_one_was_hard_killed", "$smoke.cleanup_ok"],
            ),
            (
                "historical-scenario-matrix",
                "delivery_recovery_smoke",
                "--delivery-recovery-smoke",
                ["$smoke.ok", "E2E-011", "$smoke.claim_epoch_plateau", "$smoke.cleanup_ok"],
            ),
            (
                "historical-scenario-matrix",
                "history_session_smoke",
                "--history-session-smoke",
                ["$smoke.ok", "$smoke.stop_request_was_hard_killed", "$smoke.second_restart_stayed_cancelled", "$smoke.cleanup_ok"],
            ),
            (
                "macos-unattended-smoke",
                "unattended_smoke_macos",
                "--unattended-long-task-smoke",
                ["assert '.ok'", 'HLT-001', "assert '.phase_one_was_hard_killed'", "assert '.cleanup_ok'"],
            ),
        ]
        for job_name, step_id, flag, business_markers in entries:
            step = self._find_step(job_name, step_id)
            step_env = step.get("env") or {}
            self.assertEqual(
                step_env.get("EXPECTED_BUILD_SHA"),
                "${{ github.sha }}",
                f"{job_name}/{step_id} must bind EXPECTED_BUILD_SHA to github.sha",
            )
            self.assertEqual(
                step_env.get("CODEFACTORY_BUILD_GIT_SHA"),
                "${{ github.sha }}",
                f"{job_name}/{step_id} must bind CODEFACTORY_BUILD_GIT_SHA to github.sha",
            )
            run_script = step["run"]
            self.assertNotIn("${{", run_script, f"{job_name}/{step_id} must pass github context via env, not run interpolation")
            verify_checkout_pos = run_script.find("verify_nightly_smoke_receipt.py verify-checkout")
            cargo_run_pos = run_script.find(flag)
            verify_receipt_pos = run_script.find("verify_nightly_smoke_receipt.py verify-receipt")
            self.assertGreaterEqual(verify_checkout_pos, 0, f"{job_name}/{step_id} missing verify-checkout")
            self.assertGreater(cargo_run_pos, verify_checkout_pos, f"{job_name}/{step_id} must verify checkout before cargo run")
            self.assertGreater(verify_receipt_pos, cargo_run_pos, f"{job_name}/{step_id} must verify receipt after cargo run")
            for marker in business_markers:
                self.assertIn(marker, run_script, f"{job_name}/{step_id} dropped business assertion {marker}")

    def test_macos_workflow_step_shell_executes_and_enforces_build_sha_and_business_assertions(self) -> None:
        if (
            os.name != "posix"
            or shutil.which("bash") is None
            or shutil.which("jq") is None
            or shutil.which("python3") is None
        ):
            self.skipTest("POSIX bash, jq, and python3 are required to execute the macOS workflow step script")

        step = self._find_step("macos-unattended-smoke", "unattended_smoke_macos")
        run_script = step["run"]

        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            repo = tmp_path / "repo"
            repo.mkdir()
            (repo / "tools" / "verify").mkdir(parents=True)
            shutil.copy2(VERIFIER_SCRIPT, repo / "tools" / "verify" / "verify_nightly_smoke_receipt.py")
            head = _init_temp_git_repo(repo)

            bin_dir = tmp_path / "bin"
            bin_dir.mkdir()
            runner_temp = tmp_path / "runner_temp"
            runner_temp.mkdir()

            receipt_spec = tmp_path / "receipt_spec.json"
            fake_cargo = bin_dir / "cargo"
            fake_cargo.write_text(
                f"""#!{sys.executable}
import json, os, sys
from pathlib import Path
args = sys.argv[1:]
idx = args.index("--unattended-long-task-smoke")
receipt_path = Path(args[idx + 1])
spec = json.loads(Path({str(receipt_spec)!r}).read_text(encoding="utf-8"))
if spec.get("use_env_build_sha"):
    spec["payload"]["build_git_sha"] = os.environ.get("CODEFACTORY_BUILD_GIT_SHA", "unknown")
receipt_path.write_text(json.dumps(spec["payload"]), encoding="utf-8")
""",
                encoding="utf-8",
            )
            fake_cargo.chmod(fake_cargo.stat().st_mode | stat.S_IXUSR)

            def run_step(spec: dict, *, expected_sha: str = head, compile_sha: str | None = None) -> subprocess.CompletedProcess[str]:
                receipt_spec.write_text(json.dumps(spec), encoding="utf-8")
                env = os.environ.copy()
                env["PATH"] = f"{bin_dir}{os.pathsep}{env.get('PATH', '')}"
                env["RUNNER_TEMP"] = str(runner_temp)
                env["EXPECTED_BUILD_SHA"] = expected_sha
                if compile_sha is None:
                    env["CODEFACTORY_BUILD_GIT_SHA"] = expected_sha
                else:
                    env["CODEFACTORY_BUILD_GIT_SHA"] = compile_sha
                return subprocess.run(
                    ["bash", "-c", run_script],
                    cwd=repo,
                    env=env,
                    text=True,
                    encoding="utf-8",
                    capture_output=True,
                    timeout=20,
                )

            # 1. Exact compiled build_git_sha + valid business fields -> PASS
            res_ok = run_step({"use_env_build_sha": True, "payload": _valid_unattended_receipt("placeholder")})
            self.assertEqual(res_ok.returncode, 0, res_ok.stdout + res_ok.stderr)

            # 2. Receipt reports "unknown" -> FAIL
            res_unknown = run_step({"use_env_build_sha": False, "payload": _valid_unattended_receipt("unknown")})
            self.assertNotEqual(res_unknown.returncode, 0)
            self.assertIn("receipt_build_sha_unknown", res_unknown.stdout + res_unknown.stderr)

            # 3. Receipt omits build_git_sha -> FAIL
            missing_payload = _valid_unattended_receipt(head)
            del missing_payload["build_git_sha"]
            res_missing = run_step({"use_env_build_sha": False, "payload": missing_payload})
            self.assertNotEqual(res_missing.returncode, 0)
            self.assertIn("receipt_build_sha_missing", res_missing.stdout + res_missing.stderr)

            # 4. Receipt reports wrong commit SHA -> FAIL
            wrong = OTHER_SHA if head != OTHER_SHA else "c" * 40
            res_wrong = run_step({"use_env_build_sha": False, "payload": _valid_unattended_receipt(wrong)})
            self.assertNotEqual(res_wrong.returncode, 0)
            self.assertIn("receipt_build_sha_mismatch", res_wrong.stdout + res_wrong.stderr)

            # 5. Receipt has valid build_git_sha, but business assertion fails -> FAIL
            res_biz = run_step({"use_env_build_sha": True, "payload": _valid_unattended_receipt("placeholder", human_prompt_count=1)})
            self.assertNotEqual(res_biz.returncode, 0)
            self.assertIn("human participation", res_biz.stdout + res_biz.stderr)

            # 6. Checkout mismatch vs EXPECTED_BUILD_SHA -> FAIL before cargo runs
            res_checkout = run_step(
                {"use_env_build_sha": True, "payload": _valid_unattended_receipt("placeholder")},
                expected_sha=wrong,
            )
            self.assertNotEqual(res_checkout.returncode, 0)
            self.assertIn("checkout_head_mismatch", res_checkout.stdout + res_checkout.stderr)


if __name__ == "__main__":
    unittest.main()
