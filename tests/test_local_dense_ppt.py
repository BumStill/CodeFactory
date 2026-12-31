"""Routing and equivalence of the local dense-slide supplemental checks."""
import json
import os
import re
from pathlib import Path
import importlib.util
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
FLOW = ROOT / ".github/workflows/ppt-dense-acceptance.yml"
SCRIPT = ROOT / "tools/qa/local_dense_ppt.py"
spec = importlib.util.spec_from_file_location("ppt", SCRIPT)
ppt = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ppt)


class LocalMac(unittest.TestCase):
    def test_prepare_from_subdirectory_uses_checkout_fixture(self):
        head = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
        with tempfile.TemporaryDirectory() as tmp:
            subprocess.run([sys.executable, "-IB", str(SCRIPT), "--ci", "prepare"],
                           cwd=ROOT / "tools", check=True, capture_output=True,
                           env=dict(os.environ, EXPECTED_HEAD=head, RUNNER_TEMP=tmp))
            receipt = json.loads((Path(tmp) / "ppt-dense-evidence/identity.json").read_bytes())
            self.assertEqual(receipt["head_sha"], head)
            self.assertEqual(receipt["native_elements"], 201)

    def test_matrix_before_runner_allocation(self):
        text = FLOW.read_text()
        self.assertNotIn("os: [windows-latest, macos-15]", text)
        self.assertIn('os: $'+'{{ fromJSON(', text)
        self.assertIn("""github.event_name == 'workflow_dispatch' && '["macos-15"]'""", text)
        self.assertIn("""github.event.pull_request.head.repo.full_name == github.repository && '["windows-latest"]'""", text)
        self.assertIn("""|| '["windows-latest","macos-15"]'""", text)
        self.assertRegex(text, r"(?s)workflow_dispatch:.*head_sha:.*required: true")
        self.assertIn("github.event.inputs.head_sha", text)
        self.assertIn("persist-credentials: false", text)
        self.assertNotIn("pull_request_target", text)
        self.assertNotIn("self-hosted", text)

    def test_runner_preserves_all_five_tests(self):
        text = SCRIPT.read_text()
        names = re.findall(r"'((?:tools::pptx_edit|agent::model_transport)::tests::\w+)'", text)
        self.assertEqual(len(set(names)), 5)
        self.assertEqual(sum("real_render" in name for name in names), 3)
        self.assertIn("2576a6cb2d044e65791360ea4e73152ddfb328b7d83ff7371189385fd197fbf6", text)
        flow = FLOW.read_text()
        self.assertIn("tools/qa/local_dense_ppt.py", flow)
        self.assertIn("if: always()", flow)
        self.assertIn("contents: read", flow)

    def test_scoped_check_requires_matching_candidate(self):
        self.assertTrue(ppt.in_scope(["src-tauri/crates/agent-loop/src/run.rs"]))
        self.assertTrue(ppt.in_scope(["tools/qa/local_dense_ppt.py"]))
        self.assertFalse(ppt.in_scope(["docs/notes.md", "src-tauri/src/tools/pptx/nested.rs"]))
        self.assertFalse(ppt.in_scope(["src-tauri/crates/agent-core/src/lib.rs"]))

    def write_receipt(self, out, expected):
        versions = {n: dict(exit_code=0, version="synthetic")
                    for n in ("soffice", "pdftoppm", "cargo", "rustc")}
        (out / "runtime.json").write_text(json.dumps(versions))
        rows = []
        for i, (name, native) in enumerate(ppt.TESTS, 1):
            log = ppt.log_path(out, i, name)
            self.assertIn("--exact", ppt.args_for(name, native, True))
            self.assertEqual("--ignored" in ppt.args_for(name, native, True), native)
            self.assertEqual(ppt.args_for(name, native, True)[3:], ppt.args_for(name, native, False)[1:])
            log.write_text(f"test {name} ... ok\n" + (
                "ppt-native-acceptance: slides=1 native_elements=201 cached_partial=0 source_unchanged=true "
                "structure_reread=true synthetic_provider=true real_gui=false renderer=libreoffice png_bytes=7100\n"
                if native else "") + "test result: ok. 1 passed; 0 failed; 0 ignored;\n")
            rows.append(dict(ppt.verdict(name, native, log, 0), command=ppt.args_for(name, native, True)))
        file = out / ppt.RECEIPT
        receipt = dict(expected, tests=rows, passed=True, runtime_sha256=ppt.sha(out/"runtime.json"),
                       real_provider=False, real_powerpoint_gui=False)
        file.write_text(json.dumps(receipt))
        return receipt

    def test_base_advance_keeps_both_receipts_and_reuses_only_matching_pair(self):
        # Both main revisions are ancestors of the same reviewed head.
        head, first, second = ("a"*40, "b"*40, "c"*40)
        with tempfile.TemporaryDirectory() as tmp:
            cache = Path(tmp) / "ppt-dense-local"

            def git(*args):
                return {("rev-parse", "HEAD"): head, ("rev-parse", "origin/main"): base,
                        ("merge-base", head, base): base, ("status", "--porcelain"): "",
                        ("diff", "--name-only", "--no-renames", "-z", base, head):
                            "tools/qa/local_dense_ppt.py",
                        ("rev-parse", "--path-format=absolute", "--git-common-dir"): tmp}[args]

            def run(out, info, local):
                self.assertTrue(local)
                self.write_receipt(out, info)

            with (mock.patch.object(ppt, "git", side_effect=git),
                  mock.patch.object(ppt, "identity", return_value={"head_sha": head}),
                  mock.patch.object(ppt, "in_scope", return_value=True),
                  mock.patch.object(ppt, "run_checks", side_effect=run) as checks,
                  mock.patch.object(sys, "platform", "darwin"),
                  mock.patch.object(ppt.platform, "machine", return_value="arm64"),
                  mock.patch.dict(sys.modules, fcntl=mock.Mock()),
                  mock.patch("builtins.print")):
                base = first
                ppt.local_check(head, first, False)
                base = second
                with self.assertRaises((FileNotFoundError, ValueError)):
                    ppt.local_check(head, second, True)
                ppt.local_check(head, second, False)
                for base in (second, first):
                    ppt.local_check(head, base, True)
                    ppt.local_check(head, base, False)
                self.assertEqual(checks.call_count, 2)
                self.assertEqual(len(list(cache.glob("*.lock"))), 2)

    def test_local_receipt_must_match_and_never_stands_in_for_ci(self):
        expected = dict(head_sha="a" * 40, base="b" * 40, tree="c" * 40,
                        canonical_scenario_receipt=False, runner_os="macOS")
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            receipt = self.write_receipt(out, expected)
            versions = json.loads((out / "runtime.json").read_bytes())
            rows, file = receipt["tests"], out / ppt.RECEIPT
            for change in (dict(head_sha='d'*40), dict(base="e"*40), dict(tree="f"*40),
                           dict(canonical_scenario_receipt=True), dict(passed=False),
                           dict(real_provider=True), dict(real_powerpoint_gui=True),
                           dict(tests=rows[:-1]), dict(tests=rows[::-1]), dict(runner_os="Windows")):
                file.write_text(json.dumps(dict(receipt, **change)))
                with self.assertRaises(ValueError):
                    ppt.verify_local(out, expected)
            file.write_text(json.dumps(receipt))
            ppt.verify_local(out, expected)
            (out / "runtime.json").write_text("{}")
            file.write_text(json.dumps(dict(receipt, runtime_sha256=ppt.sha(out/"runtime.json"))))
            with self.assertRaises(ValueError):
                ppt.verify_local(out, expected)
            (out / "runtime.json").write_text(json.dumps(versions))
            file.write_text(json.dumps(receipt))
            log = out / rows[0]['log']
            log.write_text(log.read_text().replace("source_unchanged=true", "source_unchanged=false"))
            self.assertFalse(ppt.verdict(rows[0]["test"], True, log, 0)["passed"])
            with self.assertRaises(ValueError):
                ppt.verify_local(out, expected)

    def test_missing_or_wrong_head_stops_before_tools(self):
        p = subprocess.run([sys.executable, "-IB", str(SCRIPT), "--head", "0"*40,
                            "--base", "1"*40, "--verify-only"], cwd=ROOT,
                           capture_output=True, timeout=10)
        self.assertNotEqual(p.returncode, 0)
        self.assertNotIn(b'5/5', p.stdout)
