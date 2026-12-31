"""Portable examples and negative controls for task delivery v1."""
import copy
import json
from pathlib import Path
import unittest

from tools.git.task_delivery import reconcile


class DeliveryTest(unittest.TestCase):
    def setUp(self):
        self.vector = json.loads(Path(__file__).with_name("task_delivery_vectors.json").read_text(encoding="utf-8"))
        self.data = self.vector["input"]
        self.goal, self.feature, self.task = self.data["issues"]

    def result(self):
        return reconcile(self.data)

    def test_cross_platform_vector_and_replay(self):
        before = copy.deepcopy(self.data)
        out = self.result()
        self.assertEqual(out, self.vector["expected"])
        self.assertEqual(self.data, before)
        self.data["issues"].reverse()
        self.assertEqual(self.result(), out)

    def test_acceptance_requires_correct_build_and_every_part(self):
        piece = self.task["parts"][0]
        self.task["closed"] = "completed"
        self.task["boardStatus"] = self.task["status"] = "Done"
        self.assertIn("unverified_done", self.result()["rows"][2]["gaps"])
        piece["accept"] = ["earlier", "test"]
        self.assertNotEqual(self.result()["accepted"], 1)
        piece["accept"] = ["r2", "test"]
        self.assertEqual(self.result()["accepted"], 1)
        self.task["parts"].append({"revision": "next", "work": "commit"})
        self.assertEqual(self.result()["accepted"], 0)
        self.assertEqual(self.result()["rows"][2]["stage"], "开发中")
        self.assertFalse(self.result()["rows"][1]["complete"])

    def test_parent_needs_own_receipt(self):
        self.task["parts"][0]["accept"] = ["r2", "test"]
        self.assertFalse(self.result()["rows"][1]["complete"])
        self.feature["rollupAcceptance"] = "feature-check"
        self.assertTrue(self.result()["rows"][1]["complete"])
        self.assertFalse(self.result()["rows"][0]["complete"])

    def test_installation_cannot_replace_publication_or_ci(self):
        p = self.task["parts"][0]
        p.update(install=["r2","installed"], accept=["r2","test"])
        del p["publish"]
        self.assertEqual(self.result()["rows"][2]["stage"], "已合待发")
        del p["ci"]
        self.assertIsNone(self.result()["rows"][2]["stage"])

    def test_expired_run_and_unmatched_status(self):
        self.task["run"]["at"] = 1
        self.task["boardStatus"] = "Todo"
        row = self.result()["rows"][2]
        self.assertEqual(row["execution"], "未知")
        self.assertIn("status_difference", row["gaps"])
        self.assertEqual(self.result()["preview"], [])

    def test_membership_and_missing_access(self):
        self.task["member"] = False
        self.assertEqual(self.result()["preview"], [["add", "demo/tasks", "3"]])
        self.task["member"] = None
        self.assertEqual(self.result()["preview"], [])
        self.assertEqual(self.result()["boarded"], 0)

    def test_identity_and_conflicts(self):
        self.data["issues"].append(copy.deepcopy(self.task))
        with self.assertRaises(ValueError):
            self.result()
        self.data["issues"][-1]["repo"] = "other/tasks"
        self.assertEqual(self.result()["active"], 2)
        self.task["parent"] = ["demo/tasks", "1"]
        self.assertEqual(self.result()["classified"], 1)
        self.assertIn("parent", self.result()["rows"][2]["gaps"])

    def test_exclusions_and_lag(self):
        self.task["closed"] = "duplicate"
        self.assertEqual(self.result()["active"], 0)
        self.assertEqual(self.result()["accepted"], 0)
        self.assertFalse(self.result()["rows"][1]["complete"])
        self.data["events"] = [["e", 2, 1000], ["e", 2, 1000], ["f", 1, None]]
        out = self.result()
        self.assertEqual((out["samples"], out["p95"], out["late"]), (1, 998, ["e","f"]))

    def test_invalid_inputs(self):
        for key, val in (("version","2.0"),("now",False),("events",[["e",1,0]])):
            with self.subTest(key=key), self.assertRaises(ValueError):
                reconcile({**self.data,key:val})

    def test_excluded_tasks_not_readded(self):
        for scope in ("historical", "non_delivery"):
            self.task.update(scope=scope, member=False, basis="archived")
            self.assertEqual(self.result()["preview"], [])
            self.assertEqual(self.result()["active"], 0)

    def test_sample_window_and_pending(self):
        self.data["events"] = [["a", 0, 250], ["b", 300, None]]
        result = self.result()
        self.assertEqual((result["window"], result["pending"]), ([0, 1000], 1))

    def test_reopened_task_cannot_use_old_acceptance(self):
        self.task.update(cycle="revision-3")
        self.task["parts"][0].update(cycle="revision-2",accept=["r2", "test"])
        self.assertFalse(self.result()["rows"][2]["complete"])

    def test_no_release_needs_approved_basis(self):
        self.task["parts"][0] = {"mode":"direct", "revision":"d1", "verify":["d1","v"],
                                  "accept":["d1","a"]}
        self.assertEqual(self.result()["accepted"], 0)
        self.task["parts"][0]["basis"] = "original-scope"
        self.assertEqual(self.result()["accepted"], 1)

    def test_nullable_fields_are_portable(self):
        self.data["events"] = self.task["kind"] = None
        self.task["parts"] = [dict(revision="w", work="commit", mode=None, merge=None,
                                   publish=None, accept=None)]
        self.assertEqual(self.result()["rows"][2]["stage"], "开发中")

    def test_partial_receipts_stay_local(self):
        for part in (None, {}, "0", {"revision": ""}):
            with self.subTest(part=part):
                self.task["parts"] = [part]
                self.assertIn("evidence", self.result()["rows"][2]["gaps"])
                self.assertEqual(self.result()["boarded"], 1)

    def test_cancelled_without_parent_and_wrong_done(self):
        for why in ("not_planned", "duplicate"):
            self.task.update(closed=why, status=None, boardStatus=None, parent=None)
            self.assertEqual(self.result()["rows"][2]["gaps"], [])
            self.task.update(boardStatus="Done")
            self.assertIn("unverified_done", self.result()["rows"][2]["gaps"])

    def test_unknown_state_cannot_propose_writes(self):
        self.task.update(status="custom", member=False)
        self.assertEqual(self.result()["preview"], [])

    def test_no_release_merged_needs_acceptance(self):
        piece = self.task["parts"][0]
        del piece["publish"]
        piece.update(releaseRequired=False, basis="docs only")
        self.assertEqual(self.result()["accepted"], 0)
        piece.update(accept=["r2", "docs verification"])
        self.assertEqual(self.result()["accepted"], 1)

    def test_cli(self):
        import subprocess
        import sys

        command = [sys.executable, "-IB", str(Path(__file__).with_name("task_delivery.py"))]
        raw = subprocess.check_output(command, input=json.dumps(self.data).encode("utf-8"), timeout=10)
        self.assertEqual(json.loads(raw), self.vector["expected"])
        bad = subprocess.run(command, input=b"{}", capture_output=True, timeout=10, check=False)
        self.assertNotEqual(bad.returncode, 0)
        self.assertEqual(bad.stdout, b"")
