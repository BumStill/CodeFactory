"""Exercise the versioned hooks with real Git, exclusively on local synthetic refs."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
BAD = 'src/cf_unmapped_hook_probe.ts'
RUNNER = 'tools/governance/run_scenario_harness_gate.py'


class LocalCandidates(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.home = Path(tmp.name).resolve()
        self.repo = self.home / 'seed'
        self.repo.mkdir()
        self.env = {k: v for k, v in os.environ.items() if not k.startswith(('GIT_', 'CODEFACTORY_', 'SCENARIO_'))}
        self.env.update(HOME=str(self.home), GIT_CONFIG_NOSYSTEM='1', GIT_CONFIG_GLOBAL=os.devnull,
                        GIT_AUTHOR_NAME='Probe', GIT_AUTHOR_EMAIL='probe@example.org',
                        GIT_COMMITTER_NAME='Probe', GIT_COMMITTER_EMAIL='probe@example.org',
                        GIT_ALLOW_PROTOCOL='file', PYTHONDONTWRITEBYTECODE='1')
        self.git('init', '-q', '-b', 'main')
        # A synthetic root with the real policy, registry and all required surfaces.
        paths = subprocess.check_output(['git', 'ls-files', '-z'], cwd=ROOT).decode().split('\0')
        for name in filter(None, paths + ['tools/git/local_candidates.py']):
            source = ROOT / name
            if source.is_file():
                dest = self.repo / name
                dest.parent.mkdir(exist_ok=True, parents=True)
                shutil.copyfile(source, dest, follow_symlinks=False)
                if not source.is_symlink():
                    dest.chmod(source.stat().st_mode)
        self.git('add', '-f', '.')
        self.git('commit', '-qm', 'synthetic base')
        self.git('clone', '-q', '--bare', '.', '../remote')
        self.git('remote', 'add', 'origin', str(self.home / 'remote'))
        self.git('fetch', '-q', 'origin')
        self.git('remote', 'set-head', 'origin', 'main')
        self.git('worktree', 'add', '-qb', 'topic', '../linked')
        self.repo = self.home / 'linked'
        self.git('config', 'core.hooksPath', '.githooks')
        self.base = self.git('rev-parse', 'HEAD')

    def git(self, *args, reject=False, env=None, data=None):
        result = subprocess.run(['git', *args], cwd=self.repo, env=self.env | (env or {}),
                                input=data, capture_output=True, text=True, encoding="utf-8", timeout=90)
        self.assertEqual(result.returncode != 0, reject, f'{args}: {result.stderr[:700]}')
        return result.stderr if reject else result.stdout.strip()

    def stage(self, name, env=None):
        (self.repo / name).write_text('probe\n')
        self.git('add', '-f', name, env=env)

    def test_index(self):
        alt = {'GIT_INDEX_FILE': str(self.home / 'alternate index')}
        self.git('read-tree', 'HEAD', env=alt)
        self.stage(BAD, alt)
        self.stage('safe.txt')
        self.assertIn(BAD, self.git('commit', '-m', 'bad alt', env=alt, reject=True))
        self.assertEqual(self.base, self.git('rev-parse', 'HEAD'))
        self.git('read-tree', 'HEAD', env=alt)
        self.stage('good.txt', alt)
        self.stage(BAD)
        (self.repo / RUNNER).write_text('raise SystemExit(42)')
        self.git('commit', '-m', 'clean alt', env=alt)
        self.assertEqual('good.txt', self.git('diff', '--name-only', self.base, 'HEAD'))
        self.stage('partial.txt')
        self.git('commit', '-m', 'partial', '--only', 'partial.txt')
        self.assertEqual('partial.txt', self.git('diff', '--name-only', 'HEAD^', 'HEAD'))
        self.assertIn(BAD, self.git('commit', '-m', 'bad partial', '--only', BAD, reject=True))

    def test_protocol_and_policy(self):
        zero = '0' * len(self.base)
        delete = f'(delete) {zero} refs/heads/gone {self.base}\n'
        update = f'refs/heads/topic {self.base} refs/heads/probe {zero}\n'
        for data in ['', delete + update.rstrip(), delete + 'broken\n',
                     update.replace(self.base, 'a' * len(zero)), update + update]:
            with self.subTest(data=data):
                self.git('hook', 'run', '--to-stdin=/dev/stdin', 'pre-push', data=data, reject=True)
        marker = self.home / 'candidate-ran'
        (self.repo / RUNNER).write_text(f'from pathlib import Path\nPath({str(marker)!r}).touch()\n')
        self.git('add', RUNNER)
        self.git('restore', '--worktree', '--source=HEAD', RUNNER)
        self.assertIn(RUNNER, self.git('commit', '-m', 'untrusted', reject=True))
        self.assertFalse(marker.exists())

    def test_pre_push_baseline(self):
        zero = '0' * len(self.base)
        delete = f'(delete) {zero} refs/heads/gone {self.base}\n'
        update = f'refs/heads/topic {self.base} refs/heads/new {zero}\n'

        def check(data, explicit=None, *, allowed=False):
            env = self.env.copy()
            if explicit is not None:
                env['SCENARIO_TEST_BASE_SHA'] = explicit
            result = subprocess.run([str(self.repo / '.githooks/pre-push')], cwd=self.repo,
                                    input=data, capture_output=True, text=True, encoding="utf-8",
                                    env=env, timeout=90)
            if allowed:
                self.assertEqual(result.returncode, 0, result.stderr)
            else:
                self.assertNotEqual(result.returncode, 0, data)
                self.assertIn('scenario gate failed closed', result.stderr)

        other = self.git('commit-tree', 'HEAD^{tree}', '-p', self.base, '-m', 'other')
        self.git('update-ref', '-d', 'refs/remotes/origin/main')
        check(delete, 'invalid', allowed=True)
        check(delete.replace(zero, zero + '0'))
        check(delete + update)
        check(update, self.base)
        self.git('update-ref', 'refs/remotes/origin/main', self.base)
        check(update, 'invalid')
        check(update, other)
        check(update, self.base, allowed=True)

    def test_destinations(self):
        self.stage(BAD)
        bad = self.git('commit-tree', self.git('write-tree'), '-p', self.base, '-m', 'bad')
        fixed = self.git('commit-tree', 'HEAD^{tree}', '-p', bad, '-m', 'fixed')
        self.git('branch', 'fixed', fixed)
        # Seed a pre-existing remote branch via a local bare-repo fetch.
        self.git('--git-dir=../remote', 'fetch', '-q', str(self.repo), f'{bad}:refs/heads/existing',
                 f'{self.base}:refs/heads/remove')
        self.git('fetch', '-q', 'origin')
        self.git('push', 'origin', 'fixed:existing')
        self.assertIn(BAD, self.git('push', 'origin', 'fixed:fresh', 'topic:clean', ':remove', reject=True))
        self.assertEqual(self.base, self.git('--git-dir=../remote', 'rev-parse', 'remove'))
        self.git('push', 'origin', 'topic:clean', ':remove')
        self.git('push', 'origin', ':clean')
        self.assertEqual('', self.git('ls-remote', 'origin', 'fresh', 'clean', 'remove'))
