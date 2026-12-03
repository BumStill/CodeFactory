"""M223 requirement regressions: budgets and check-run identities."""
import unittest
from importlib import import_module
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]

class ReleaseBudgetRequirements(unittest.TestCase):
    def test_guarded_wait_is_bounded_to_sixty_minutes(self):
        workflow = (ROOT / '.github/workflows/auto-release.yml').read_text()
        step = workflow.split('      - name: Wait for guarded version bump merge')[1].split('      - name: Tag guarded merge')[0]
        self.assertIn('timeout-minutes: 60', step)
        self.assertIn('MAX_INFRA_RETRIES=3', step)
        self.assertIn('RETRY_COUNTS=', step)
        self.assertNotIn('120 minutes', step)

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

    def test_merge_requires_classifier_green_not_six_unrelated_checks(self):
        workflow = (ROOT / '.github/workflows/auto-release.yml').read_text()
        self.assertIn('[ "$DECISION" = "merge" ]', workflow)

if __name__ == '__main__':
    unittest.main()
