import subprocess
import tempfile
import textwrap
import unittest
from pathlib import Path

CI = (Path(__file__).resolve().parents[1] / '.github/workflows/ci.yml').read_text(encoding='utf-8')


class FrontendParallel(unittest.TestCase):
    def test_edit_still_validates(self):
        for token in ('types: [opened, synchronize, reopened, edited]',
                      'validate_readme_contract.py --ci', 'validate_frontend_test_contract.py --ci',
                      '  check-rust:\n', '  check-frontend:\n'):
            self.assertIn(token, CI)

    def test_overlap_and_failure_propagation(self):
        step = CI.split('      - name: Vitest\n', 1)[1].split('\n      - ', 1)[0]
        self.assertIn('shell: bash', step)
        self.assertIn("!cancelled() && steps.deps.outcome == 'success'", step)
        script = textwrap.dedent(step.split('run: |\n', 1)[1])
        commands = ['pnpm exec tsc --noEmit',
                    'python tools/governance/run_flaky_retry.py --job check-frontend -- pnpm test']
        for i, command in enumerate(commands):
            self.assertEqual(script.count(command), 1)
            script = script.replace(command, f'probe {i} {1-i}')
        for first, second in ((0, 0), (1, 0), (0, 2), (1, 2)):
            with self.subTest(first=first, second=second), tempfile.TemporaryDirectory() as tmp:
                probe = f'codes=({first} {second})\n' + '''
probe() {
  touch "$1.ready"
  for i in {1..100}; do
    if [[ -e "$2.ready" ]]; then
      touch "$1.finished"
      return "${codes[$1]}"
    fi
    sleep .02
  done
  return 99
}
'''
                result = subprocess.run(['bash', '-eo', 'pipefail', '-c', probe + script],
                                        cwd=tmp, timeout=10, capture_output=True, text=True)
                self.assertEqual(len(list(Path(tmp).glob('*.finished'))), 2)
                self.assertEqual(result.returncode == 0, first == second == 0, result)
                self.assertIn(f'tsc={first} vitest={second}', result.stdout)
