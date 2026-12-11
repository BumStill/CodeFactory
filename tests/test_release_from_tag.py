import unittest
import tempfile
from pathlib import Path
from tools.release.stamp_tag_version import MANIFESTS, stamp
from tools.release.require_main_checks import live_rules_violate_baseline, missing_checks

ROOT = Path(__file__).resolve().parents[1]
SHA = 'a' * 40


class TagReleaseTests(unittest.TestCase):
    def test_all_required_checks_must_pass_on_exact_commit(self):
        required = {'check-rust': 15368, 'scenario-gate-pr': 15368}
        rust = dict(id=1, name='check-rust', head_sha=SHA, app={'id': 15368}, status='completed', conclusion='success')
        scenario = dict(rust, id=2, name='scenario-gate-pr')
        self.assertEqual(missing_checks(required, [rust, scenario], SHA), [])
        for incompatible in (dict(scenario, head_sha='b' * 40), dict(scenario, app={'id': 1}),
                             dict(scenario, conclusion='skipped'), dict(scenario, status='in_progress')):
            self.assertEqual(missing_checks(required, [rust, incompatible], SHA), ['scenario-gate-pr'])
        self.assertEqual(missing_checks(required, [rust, scenario, dict(scenario, id=3, conclusion='failure')], SHA), ['scenario-gate-pr'])

    def test_only_the_scenario_gate_may_be_removed_from_live_rules(self):
        baseline = {('check-rust', 15368), ('scenario-gate-pr', 15368), ('check-frontend', 15368)}
        self.assertFalse(live_rules_violate_baseline(baseline, set(baseline)))
        self.assertFalse(live_rules_violate_baseline(baseline, baseline - {('scenario-gate-pr', 15368)}))
        self.assertFalse(live_rules_violate_baseline(baseline, baseline | {('extra', 15368)}))
        self.assertTrue(live_rules_violate_baseline(baseline, baseline - {('check-rust', 15368)}))
        self.assertTrue(live_rules_violate_baseline(
            baseline, baseline - {('scenario-gate-pr', 15368), ('check-frontend', 15368)}))
        self.assertTrue(live_rules_violate_baseline(set(), {('check-rust', 15368)}))
        self.assertTrue(live_rules_violate_baseline(baseline, set(baseline) | {('check-rust', None)}))
        self.assertTrue(live_rules_violate_baseline(baseline, set(baseline) | {('check-rust', 1)}))

    def test_all_four_manifests_are_stamped_without_touching_other_bytes(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / 'src-tauri').mkdir()
            originals = {name: (ROOT / name).read_bytes() for name in MANIFESTS}
            for name, original in originals.items():
                (root / name).write_bytes(original)
            stamp(root, 'v9.876.543')
            for name, original in originals.items():
                stamped = (root / name).read_bytes()
                self.assertEqual(stamped.count(b'9.876.543'), 1, name)
                original_version = __import__('json').loads(originals['package.json'])['version'].encode()
                self.assertEqual(original, stamped.replace(b'9.876.543', original_version), name)
            stamp(root, 'v9.0.0', forward_only=True)
            for name in MANIFESTS:
                self.assertIn(b'9.876.543', (root / name).read_bytes())

    def test_sync_is_post_publication_and_cannot_tag(self):
        workflow = (ROOT / '.github/workflows/sync-release-version.yml').read_text()
        self.assertIn('workflows: [Release]', workflow)
        self.assertIn("conclusion == 'success'", workflow)
        self.assertIn('releases/latest', workflow)
        self.assertIn('--forward-only', workflow)
        self.assertNotIn('git tag', workflow)
        self.assertNotIn('gh pr merge', workflow)

    def test_auto_release_tags_verified_sha_without_a_pr(self):
        workflow = (ROOT / '.github/workflows/auto-release.yml').read_text()
        self.assertNotIn('gh pr create', workflow)
        self.assertLess(workflow.index('require_main_checks.py'), workflow.index('git tag "$TAG" "$AUTHORIZED_HEAD_SHA"'))
        self.assertIn('-f expected_head_sha="$AUTHORIZED_HEAD_SHA"', workflow)
