import copy
import unittest
from watch import classify, check_tree, verdict


class SyncTests(unittest.TestCase):
    def setUp(self):
        self.record = dict(tags={}, head="a" * 40, tag="v1", stable="v0", pinned_ref="c" * 40,
                           surfaces={"core": "b" * 40, "permission": "d" * 40})

    def test_first_snapshot_requires_acknowledgement(self):
        self.assertEqual(classify(None, self.record), ["baseline"])

    def test_unchanged_is_quiet(self):
        self.assertEqual(classify(self.record, copy.deepcopy(self.record)), [])

    def test_detect_new_stable_without_branch_change(self):
        self.assertEqual(classify(self.record, {**self.record, "stable": "v2"}), ["stable"])

    def test_rewritten_tag_and_deleted_path_are_not_updates_to_trust(self):
        new = copy.deepcopy(self.record)
        del new["surfaces"]["core"]
        new["pinned_ref"] = "f" * 40
        self.assertEqual(classify(self.record, new), ["pinned_ref", "surface:core"])

    def test_no_false_green_if_one_repo_disappears(self):
        self.assertRaises(ValueError, verdict, {"a": self.record, "b": self.record}, {"a": self.record})

    def test_reject_truncated_or_wrong_tree(self):
        for data in ({"truncated":True}, {"sha":"b"*40,"truncated":False,"tree":[]}, {}):
            self.assertRaises(ValueError, check_tree, data, self.record["head"])

    def test_candidate_change_even_if_default_branch_and_latest_release_are_unchanged(self):
        new = {**self.record, "tags": {"dsh-v0.3.0-rc.6": "a" * 40}}
        self.assertEqual(classify(self.record, new), ["tags"])

    def test_changes_persist_until_review(self):
        old = {"one": self.record}
        new = {"one": {**self.record, "head": "2" * 40}}
        for _ in range(2):
            self.assertEqual(verdict(old, new), {"one": ["head"]})


if __name__ == "__main__":
    unittest.main()
