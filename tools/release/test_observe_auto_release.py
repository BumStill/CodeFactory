"""Exercise saved Auto Release receipts in fresh processes without a forge."""
import json
from pathlib import Path
import subprocess
import sys
import unittest


SCRIPT = Path(__file__).with_name("observe_auto_release.py")
HEAD = "b" * 40
PREVIOUS = "a" * 40
REPO = "fixture/isolated"
NAMES = (
    "Require exact dispatched main head",
    "Reconcile interrupted version release",
    "Determine version slot",
    "Tag verified main and dispatch release build",
)
DISPATCH = f"Dispatched Release for v1.0.1 on the verified main commit {HEAD} (no version PR)"
RECOVER = f"Recovered Release dispatch for v1.0.1 at {HEAD}"


def saved(slot="skipped", tag="skipped", log="", offset=0):
    run = dict(id=51 + offset, run_attempt=1, head_sha=HEAD, head_branch="main",
               repository={"full_name": REPO}, path=".github/workflows/auto-release.yml",
               event="workflow_dispatch", status="completed", conclusion="success")
    steps = [dict(name=name, status="completed", conclusion=result, number=i)
             for i, (name, result) in enumerate(zip(NAMES, ("success", "success", slot, tag)), 2)]
    job = dict(id=71 + offset, name="release", run_id=51 + offset, run_attempt=1, head_sha=HEAD,
               status="completed", conclusion="success", steps=steps)
    return dict(run=run, job=job, log=log)


class TestAutoReleaseObservation(unittest.TestCase):
    def observe(self, snapshot, offset=0):
        p = subprocess.run([sys.executable, "-I", str(SCRIPT),
                            REPO, HEAD, str(51 + offset), "1", str(71 + offset)],
                           input=json.dumps(snapshot), text=True, encoding="utf-8", capture_output=True,
                           timeout=10, check=True)
        return json.loads(p.stdout)

    def test_same_auto_success_and_empty_release_list_can_mask_two_dispatches(self):
        # First the predecessor is busy. Once free, the new tag is dispatched.
        # A late Release listing can then cause dispatch again inside reconcile,
        # which leaves the very same two skipped steps as the first run.
        busy = saved()
        normal = saved("success", "success", "2026-01-01T00:00:00.1234567Z " + DISPATCH, offset=1)
        duplicate = saved(log=RECOVER, offset=2)
        self.assertEqual(busy["job"]["steps"], duplicate["job"]["steps"])
        self.assertEqual(self.observe(busy), {"observation": "reconcile_only"})
        self.assertEqual(self.observe(normal, 1), {"observation": "new_tag_request", "tag": "v1.0.1"})
        self.assertEqual(self.observe(duplicate, 2), {"observation": "recovery_request", "tag": "v1.0.1"})

    def test_recovery_for_another_head_and_frozen_batch(self):
        old = saved(log=RECOVER.replace(HEAD, PREVIOUS).replace("v1.0.1", "v1.0.0"))
        self.assertEqual(self.observe(old), {"observation": "other_head_request", "tag": "v1.0.0"})
        guard = "::warning::Release recovery deferred because the batch is guarded"
        self.assertEqual(self.observe(saved(log=guard)), {"observation": "guarded_recovery"})
        self.assertEqual(self.observe(saved("success")), {"observation": "tag_step_skipped"})

    def test_missing_conflicting_and_unrelated_logs_do_not_prove_dispatch(self):
        for s in [saved("success", "success"), saved("success", "success", RECOVER),
                  saved("success", "success", DISPATCH.replace(HEAD, PREVIOUS)),
                  saved(log=DISPATCH), saved(log=RECOVER + "\n" + RECOVER),
                  saved(log=RECOVER + "\n" + DISPATCH), saved(log=None)]:
            self.assertEqual(self.observe(s), {"observation": "unknown"})
        self.assertEqual(self.observe(saved(log='echo "' + RECOVER + '"')),
                         {"observation": "reconcile_only"})

    def test_exact_attempt_and_ordered_steps_required(self):
        for name, patch in [
            ("run", {"id": 12}), ("run", {"run_attempt": True}), ("run", {"run_attempt": 2}), ("run", {"repository": {}}),
            ("run", {"path": ".github/workflows/release.yml"}), ("run", {"event": "push"}),
            ("run", {"head_branch": "old"}), ("run", {"head_sha": PREVIOUS}),
            ("job", {"run_id": 42}), ("job", {"run_attempt": 2}), ("job", {"id": 81}),
            ("job", {"head_sha": PREVIOUS}), ("job", {"status": "in_progress"}),
            ("job", {"conclusion": "failure"}), ("job", {"steps": []}),
        ]:
            s = saved(log=RECOVER)
            s[name].update(patch)
            self.assertEqual(self.observe(s), {"observation": "unknown"}, patch)
        for change in ("failed", "duplicate", "reversed", "wrong_number"):
            s = saved(log=RECOVER)
            steps = s["job"]["steps"]
            if change == "failed":
                steps[1]["conclusion"] = "failure"
            elif change == "duplicate":
                steps.append(steps[-1])
            elif change == "wrong_number":
                steps[2]["number"] = 1
            else:
                steps.reverse()
            self.assertEqual(self.observe(s), {"observation": "unknown"})

    def test_schedule_event_and_deferred_markers_are_classified_distinctly(self):
        sched = saved("success", "success", DISPATCH)
        sched["run"]["event"] = "schedule"
        self.assertEqual(
            self.observe(sched),
            {"observation": "new_tag_request", "tag": "v1.0.1"},
        )

        in_progress = saved(
            log="Deferred release cut because Release v1.0.1 is still in_progress"
        )
        self.assertEqual(
            self.observe(in_progress),
            {"observation": "deferred_release_in_progress", "tag": "v1.0.1"},
        )

        for reason in (
            "new_tag_request",
            "active_auto_release",
            "other_head_request",
            "non_success_run_dispatched_tag",
        ):
            dup = saved(
                log=f"Deferred duplicate Release dispatch for v1.0.1 at {PREVIOUS} (prior Auto Release run 50: {reason})"
            )
            self.assertEqual(
                self.observe(dup),
                {
                    "observation": "deferred_duplicate_dispatch",
                    "tag": "v1.0.1",
                    "tag_sha": PREVIOUS,
                },
            )

        # Negative cases: run ID 0, wrong step conclusions, conflicting markers, echo spoofing
        bad_run_zero = saved(
            log=f"Deferred duplicate Release dispatch for v1.0.1 at {HEAD} (prior Auto Release run 0: new_tag_request)"
        )
        self.assertEqual(self.observe(bad_run_zero), {"observation": "reconcile_only"})
        spoofed = saved(
            log='echo "Deferred release cut because Release v1.0.1 is still in_progress"'
        )
        self.assertEqual(self.observe(spoofed), {"observation": "reconcile_only"})
        for bad in (
            saved("success", "success", "Deferred release cut because Release v1.0.1 is still in_progress"),
            saved("success", "skipped", f"Deferred duplicate Release dispatch for v1.0.1 at {HEAD} (prior Auto Release run 50: new_tag_request)"),
            saved(log=RECOVER + "\nDeferred release cut because Release v1.0.1 is still in_progress"),
        ):
            self.assertEqual(self.observe(bad), {"observation": "unknown"})


if __name__ == "__main__":
    unittest.main()
