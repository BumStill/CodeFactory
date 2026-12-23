from pathlib import Path
import unittest


class ReleaseQueueTest(unittest.TestCase):
    def test_single_prebuild_allocation(self):
        workflow = (Path(__file__).resolve().parents[1] / '.github/workflows/release.yml').read_text()
        prefix = workflow.split('\n  build-windows:\n')[0].split('\njobs:\n')[1]
        self.assertEqual(prefix.count('    runs-on:'), 1)
        self.assertNotIn('    needs:', prefix)
        self.assertNotIn('needs.changelog.', workflow)
        self.assertEqual(workflow.count('needs: [prepare-release]'), 2)
        markers = ['id: authorize', 'id: cliff', 'ref: ${{ steps.authorize.outputs.authorized_tag_sha }}',
                   'ref: ${{ github.sha }}', 'persist-credentials: false', 'create the draft release',
                   'id: scenario_base', 'scenario-gate-release', 'id: prepare', 'NOTES: ${{ steps.cliff.outputs.content }}']
        positions = [prefix.index(marker) for marker in markers]
        self.assertEqual(positions, sorted(positions))
        self.assertNotIn('continue-on-error', prefix)
        self.assertNotIn('always()', prefix)
        self.assertIn('NOTES: ${{ needs.prepare-release.outputs.content }}', workflow)
