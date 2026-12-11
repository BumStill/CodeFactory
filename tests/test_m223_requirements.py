"""M223 requirement regressions: budgets and check-run identities."""
import unittest
from importlib import import_module
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]

class ReleaseBudgetRequirements(unittest.TestCase):
    def test_exact_sha_gate_has_a_bounded_wait(self):
        workflow = (ROOT / '.github/workflows/auto-release.yml').read_text()
        self.assertIn('timeout-minutes: 50', workflow)
        self.assertIn('require_main_checks.py', workflow)

    def test_annotations_use_rest_job_identity_not_graphql_node_id(self):
        observer = import_module('tools.release.observe_version_pr_checks')
        repo = 'example/release'
        sha = 'a' * 40
        name = 'check-rust'
        rollup = [{
            'id': 'CR_graphql_node', 'name': name, 'conclusion': 'FAILURE',
            'startedAt': '2026-11-03T22:00:00Z',
            'detailsUrl': f'https://github.com/{repo}/actions/runs/111/job/701',
        }]
        with patch.object(observer, 'api', side_effect=[
            {'id': 701, 'name': name, 'head_sha': sha, 'run_id': 111},
            {'id': 111, 'head_sha': sha, 'status': 'completed'},
            [{'message': 'The job was not acquired by Runner'}],
        ]) as api:
            result = observer.observe(repo, sha, rollup, [name], [])
        api.assert_any_call(repo, 'check-runs/701/annotations')
        self.assertEqual(result['annotations'][name], ['The job was not acquired by Runner'])

    def test_tagging_cannot_use_a_version_pr_rollup(self):
        workflow = (ROOT / '.github/workflows/auto-release.yml').read_text()
        self.assertNotIn('statusCheckRollup', workflow)
        self.assertIn('require_main_checks.py "$GITHUB_REPOSITORY" "$AUTHORIZED_HEAD_SHA"', workflow)

if __name__ == '__main__':
    unittest.main()
