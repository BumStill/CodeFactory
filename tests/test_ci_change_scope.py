"""Docs-only PRs skip the Rust suite and the whole-app GUI build.

The `Change scope` step in `rust-scope` (ci.yml) and `remote-real-app-gui`
(lock-independent-desktop-acceptance.yml) decides whether the expensive steps
run. These tests execute the exact script from each workflow against a
synthetic git repository, so the fail-open contract is checked on behaviour,
not on the YAML text:

- only a pull_request whose every changed path is under docs/ (outside
  docs/agent-task-template.md and docs/testing/) may skip;
- push events, an unreadable base, an empty diff, mixed changes and a rename
  out of a code path all run the full job;
- a docs-only PR still gets a successful required check, even though the
  Rust build and shards or the heavy GUI steps are skipped.
"""
from __future__ import annotations

import os
import re
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path


REPO_ROOT = Path(__file__).resolve().parents[1]
WORKFLOWS = {
    "rust-scope": REPO_ROOT / ".github/workflows/ci.yml",
    "remote-real-app-gui": REPO_ROOT / ".github/workflows/lock-independent-desktop-acceptance.yml",
}
GATE = "steps.scope.outputs.run != 'false'"


def _bash() -> str:
    if os.name != "nt":
        return "bash"
    git_executable = shutil.which("git")
    if git_executable is None:
        raise RuntimeError("Git for Windows is required for workflow tests")
    return str(Path(git_executable).resolve().parent.parent / "bin" / "bash.exe")


def _job_block(workflow: str, job: str) -> str:
    body = workflow.split(f"\n  {job}:\n", 1)[1]
    end = re.search(r"\n  [A-Za-z0-9_-]+:\n", body)
    return body[: end.start()] if end else body


def _steps(job_block: str) -> list[str]:
    return ["      - " + part for part in job_block.split("\n      - ")[1:]]


def _scope_script(job_block: str) -> str:
    step = next(s for s in _steps(job_block) if s.startswith("      - name: Change scope"))
    lines = step.split("\n")
    start = lines.index("        run: |") + 1
    script = []
    for line in lines[start:]:
        if line and not line.startswith("          "):
            break
        script.append(line[10:])
    return "\n".join(script).strip() + "\n"


def _git(repo: Path, *args: str) -> str:
    return subprocess.run(
        ["git", *args], cwd=repo, check=True, capture_output=True, text=True
    ).stdout.strip()


class ChangeScopeTests(unittest.TestCase):
    def _repo(self) -> tuple[Path, str]:
        repo = Path(tempfile.mkdtemp(prefix="change-scope-"))
        self.addCleanup(shutil.rmtree, repo, ignore_errors=True)
        _git(repo, "init", "-q", "-b", "main")
        _git(repo, "config", "user.email", "ci@example.invalid")
        _git(repo, "config", "user.name", "ci")
        for path in ("src-tauri/src/lib.rs", "docs/pdh/README.md", "docs/testing/scenario-registry.json",
                     "docs/agent-task-template.md", "README.md"):
            target = repo / path
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text("base\n", encoding="utf-8")
        _git(repo, "add", "-A")
        _git(repo, "commit", "-q", "-m", "base")
        return repo, _git(repo, "rev-parse", "HEAD")

    def _change(self, repo: Path, *, write: tuple[str, ...] = (), move: tuple[str, str] | None = None) -> None:
        for path in write:
            target = repo / path
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text("changed\n", encoding="utf-8")
        if move:
            (repo / move[1]).parent.mkdir(parents=True, exist_ok=True)
            _git(repo, "mv", *move)
        _git(repo, "add", "-A")
        _git(repo, "commit", "-q", "--allow-empty", "-m", "change")

    def _run(self, job: str, repo: Path, *, event: str = "pull_request", base: str = "") -> str:
        script = _scope_script(_job_block(WORKFLOWS[job].read_text(encoding="utf-8"), job))
        out_dir = Path(tempfile.mkdtemp(prefix="change-scope-out-"))
        self.addCleanup(shutil.rmtree, out_dir, ignore_errors=True)
        output, summary = out_dir / "output", out_dir / "summary"
        env = {**os.environ, "EVENT_NAME": event, "BASE_SHA": base,
               "GITHUB_OUTPUT": str(output), "GITHUB_STEP_SUMMARY": str(summary)}
        # Actions runs `shell: bash` as `bash --noprofile --norc -eo pipefail`.
        subprocess.run([_bash(), "--noprofile", "--norc", "-eo", "pipefail", "-c", script],
                       cwd=repo, env=env, check=True, capture_output=True, text=True)
        values = dict(line.split("=", 1) for line in output.read_text(encoding="utf-8").splitlines())
        return values["run"]

    def _decide(self, job: str, **change) -> str:
        repo, base = self._repo()
        self._change(repo, **change)
        return self._run(job, repo, base=base)

    def test_docs_only_pull_request_skips(self) -> None:
        for job in WORKFLOWS:
            with self.subTest(job=job):
                self.assertEqual(self._decide(job, write=("docs/pdh/README.md", "docs/pdh/new.png")), "false")

    def test_anything_beyond_safe_docs_runs(self) -> None:
        cases = {
            "rust source": dict(write=("src-tauri/src/lib.rs",)),
            "docs plus code": dict(write=("docs/pdh/README.md", "src-tauri/src/lib.rs")),
            "top-level markdown": dict(write=("README.md",)),
            "include_str! template": dict(write=("docs/agent-task-template.md",)),
            "scenario registry": dict(write=("docs/testing/scenario-registry.json",)),
            "rename out of code into docs": dict(move=("src-tauri/src/lib.rs", "docs/lib.rs")),
            "empty diff": dict(),
        }
        for job in WORKFLOWS:
            for name, change in cases.items():
                with self.subTest(job=job, case=name):
                    self.assertEqual(self._decide(job, **change), "true")

    def test_push_and_unreadable_base_fail_open(self) -> None:
        for job in WORKFLOWS:
            repo, base = self._repo()
            self._change(repo, write=("docs/pdh/README.md",))
            with self.subTest(job=job, case="push"):
                self.assertEqual(self._run(job, repo, event="push", base=base), "true")
            with self.subTest(job=job, case="missing base"):
                self.assertEqual(self._run(job, repo, base=""), "true")
            with self.subTest(job=job, case="unknown base"):
                self.assertEqual(self._run(job, repo, base="0" * 40), "true")

    def test_job_still_reports_and_every_heavy_step_is_gated(self) -> None:
        for job, path in WORKFLOWS.items():
            block = _job_block(path.read_text(encoding="utf-8"), job)
            # A job-level skip reports `skipped`, which the merge queue reads
            # as a failed required check; the job must run and gate its steps.
            header = block.split("\n    steps:\n", 1)[0]
            self.assertNotIn("\n    if:", header, f"{job} must not be skipped as a whole")
            self.assertNotIn("\n    needs:", header, f"{job} must not wait on another job")
            steps = _steps(block)
            names = [s.split("\n", 1)[0] for s in steps]
            self.assertTrue(steps[0].startswith("      - uses: actions/checkout@v4"), job)
            self.assertIn("fetch-depth: 0", steps[0], f"{job} needs the base SHA to diff")
            self.assertTrue(steps[1].startswith("      - name: Change scope"), f"{job}: {names[:3]}")
            for step in steps[2:]:
                title = step.split("\n", 1)[0]
                with self.subTest(job=job, step=title):
                    self.assertIn(GATE, step, f"{title} runs even on a docs-only change")

    def test_rust_required_check_fails_closed(self) -> None:
        workflow = WORKFLOWS["rust-scope"].read_text(encoding="utf-8")
        scope = _job_block(workflow, "rust-scope")
        build = _job_block(workflow, "rust-build")
        gate = _job_block(workflow, "check-rust")
        self.assertIn("run: ${{ steps.scope.outputs.run }}", scope)
        self.assertIn("\n    if: ${{ needs.rust-scope.outputs.run == 'true' }}", build)
        self.assertIn("\n    if: ${{ always() }}", gate)
        job_results, *coverage_steps = _steps(gate)
        for step in coverage_steps:
            self.assertIn("if: ${{ needs.rust-scope.outputs.run == 'true' }}", step)
        self.assertIn("check_rust_shards.py", coverage_steps[-1])
        script = job_results.split("        run: |\n", 1)[1]
        script = "\n".join(line[10:] for line in script.splitlines() if line.strip())
        for scope_result, run, build_result, shard_result, expect in (
            ("success", "true", "success", "success", 0),
            ("success", "false", "skipped", "skipped", 0),
            ("success", "true", "success", "failure", 1),
            ("success", "true", "success", "cancelled", 1),
            ("success", "true", "success", "skipped", 1),
            ("success", "true", "failure", "skipped", 1),
            ("success", "false", "failure", "skipped", 1),
            ("success", "", "skipped", "skipped", 1),
            ("failure", "false", "skipped", "skipped", 1),
        ):
            env = dict(os.environ, SCOPE_RESULT=scope_result, RUN_RUST=run,
                       BUILD_RESULT=build_result, SHARD_RESULT=shard_result)
            with self.subTest(scope=scope_result, run=run, build=build_result, shard=shard_result):
                result = subprocess.run([_bash(), "-eo", "pipefail", "-c", script],
                                        env=env, capture_output=True, text=True)
                self.assertEqual(result.returncode, expect, result.stdout + result.stderr)


if __name__ == "__main__":
    unittest.main()
