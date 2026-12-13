"""CF-DOT-020: synthetic draft evidence only; no release or installer access."""

import hashlib
import unittest
from copy import deepcopy

from draft_receipt import validate_draft_receipts


class DraftReceiptTest(unittest.TestCase):
    def setUp(self):
        artifact = b"synthetic installer\x00\xff"
        self.identity = {
            "candidate_sha": "a" * 40,
            "platform": "macos",
            "artifact_sha256": hashlib.sha256(artifact).hexdigest(),
        }
        self.baseline = {
            "CF-DOT-001": {"existing": 1, "takeover": 0},
            "CF-DOT-003": {"continuity": 0},
        }
        self.expected = dict(self.identity, artifact=artifact, baseline=self.baseline)
        self.receipts = [
            dict(self.identity, scenario_id=name, failures=counts.copy())
            for name, counts in self.baseline.items()
        ]

    def test_unchanged_old_failure_or_improvement_is_allowed(self):
        self.assertEqual(validate_draft_receipts(self.receipts[::-1], **self.expected), [])
        self.receipts[0]["failures"]["existing"] = 0
        self.assertEqual(validate_draft_receipts(self.receipts, **self.expected), [])

    def test_no_offsetting_new_or_worse_failures(self):
        for index, check in [(0, "takeover"), (1, "continuity"), (0, "existing")]:
            with self.subTest(check=check):
                receipts = deepcopy(self.receipts)
                if check != "existing":
                    receipts[0]["failures"]["existing"] = 0
                receipts[index]["failures"][check] += 1
                errors = validate_draft_receipts(receipts, **self.expected)
                self.assertIn(receipts[index]["scenario_id"], str(errors))
                self.assertIn(check, str(errors))

    def test_missing_duplicate_or_unexpected_scenario_is_not_evidence(self):
        first, second = self.receipts
        for receipts in (None, [], [first], [second], [first, first, second],
                         [first, None], [first, second, dict(first, scenario_id="other")]):
            with self.subTest(receipts=receipts):
                self.assertTrue(validate_draft_receipts(receipts, **self.expected))

    def test_each_receipt_must_match_independent_identity(self):
        for field, replacement in [("candidate_sha", "b" * 40), ("platform", "windows"),
                                   ("artifact_sha256", "c" * 64)]:
            for index in range(len(self.receipts)):
                with self.subTest(index=index, field=field):
                    receipts = deepcopy(self.receipts)
                    receipts[index][field] = replacement
                    self.assertTrue(validate_draft_receipts(receipts, **self.expected))
                    del receipts[index][field]
                    self.assertTrue(validate_draft_receipts(receipts, **self.expected))

    def test_changed_bytes_rejected_even_when_all_receipts_agree(self):
        changed = dict(self.expected, artifact=self.expected["artifact"] + b"!")
        self.assertTrue(validate_draft_receipts(self.receipts, **changed))

    def test_missing_or_invalid_check_cannot_count_as_zero(self):
        for failures in (None, {}, {"other": 0}, {"continuity": False},
                         {"continuity": -1}, {"continuity": "0"}, {"continuity": 0, "new": 1}):
            with self.subTest(failures=failures):
                self.receipts[1]["failures"] = failures
                self.assertTrue(validate_draft_receipts(self.receipts, **self.expected))
        del self.receipts[1]["failures"]
        self.assertTrue(validate_draft_receipts(self.receipts, **self.expected))

    def test_invalid_expectations_do_not_pass_by_equality(self):
        for field, value in [("candidate_sha", "a" * 7), ("candidate_sha", "z" * 40),
                             ("platform", ""), ("artifact_sha256", "bad")]:
            with self.subTest(field=field):
                expected = {**self.expected, field: value}
                receipts = [{**r, field: value} for r in self.receipts]
                self.assertTrue(validate_draft_receipts(receipts, **expected))
        self.assertTrue(validate_draft_receipts([], **dict(self.expected, baseline={})))
        self.baseline["CF-DOT-001"]["existing"] = True
        self.assertTrue(validate_draft_receipts(self.receipts, **self.expected))


if __name__ == "__main__":
    unittest.main()
