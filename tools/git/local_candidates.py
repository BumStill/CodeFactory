"""Select Git hook candidates; leave all policy decisions to the pinned local gate."""
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

MAIN = 'refs/remotes/origin/main'
RUNNER = 'tools/governance/run_scenario_harness_gate.py'


def git(*args, cwd=None, env=None):
    return subprocess.check_output(['git', *args], cwd=cwd, env=env, text=True, encoding="utf-8").rstrip('\n')


def resolve(name):
    return git('rev-parse', '--verify', '--end-of-options', name)


def push_tips(stream):
    zero = '0' * {'sha1': 40, 'sha256': 64}[git('rev-parse', '--show-object-format')]
    seen = set()
    updates = []
    for line in stream:
        if not line.endswith(b'\n'):
            raise ValueError('truncated pre-push record')
        src, new, dst, old = line[:-1].decode().split(' ')
        if dst in seen or not dst.startswith('refs/'):
            raise ValueError('invalid or duplicate destination')
        git('check-ref-format', dst)
        seen.add(dst)
        if not all(len(oid) == len(zero) and re.fullmatch('[0-9a-f]+', oid) for oid in (new, old)):
            raise ValueError('invalid push OID')
        if new == zero:
            if src != '(delete)' or old == zero:
                raise ValueError('invalid deletion')
            continue
        if not src or src == '(delete)' or resolve(src + '^{object}') != new:
            raise ValueError(f'stale push source: {src}')
        tip = resolve(new + '^{commit}')
        exclude = []
        if old != zero:
            exclude.append(resolve(old + '^{commit}'))
        updates.append((src, new, tip, exclude))
    if not seen:
        raise ValueError('empty pre-push input')
    return updates


def head_state():
    return git('rev-parse', '--symbolic-full-name', 'HEAD'), resolve('HEAD')


def index_state(path):
    stat = path.stat()
    return stat.st_ino, stat.st_mtime_ns, path.read_bytes()


class Views:
    """Disposable, independent Git dirs; only read objects from the source worktree."""
    def __init__(self, root, base):
        self.root = root
        self.base = base
        self.objects = git('rev-parse', '--path-format=absolute', '--git-path', 'objects')
        self.format = git('rev-parse', '--show-object-format')
        self.env = {k: v for k, v in os.environ.items() if not k.startswith(('GIT_', 'PYTHON'))}
        self.env.update(GIT_CONFIG_NOSYSTEM='1', GIT_CONFIG_GLOBAL=os.devnull,
                        GIT_ATTR_NOSYSTEM='1', GIT_NO_REPLACE_OBJECTS='1',
                        GIT_AUTHOR_NAME='Local gate', GIT_AUTHOR_EMAIL='gate@example.invalid',
                        GIT_COMMITTER_NAME='Local gate', GIT_COMMITTER_EMAIL='gate@example.invalid')
        self.policy = root / 'policy'
        self.init(self.policy)
        self.checkout(self.policy, base)

    def run(self, path, *args):
        return git(*args, cwd=path, env=self.env)

    def init(self, path):
        self.run(self.root, 'init', '-q', '--template=', '--object-format=' + self.format, str(path))
        info = path / '.git/objects/info'
        info.mkdir(parents=True, exist_ok=True)
        (info / 'alternates').write_text(self.objects + '\n', encoding='utf-8')
        # Never apply checkout conversions to bytes examined by policy.
        attrs = path / '.git/info/attributes'
        attrs.parent.mkdir(exist_ok=True)
        attrs.write_text('* !text !eol !ident !filter !working-tree-encoding\n')
        self.run(path, 'config', 'core.quotePath', 'false')
        self.run(path, 'config', 'diff.renames', 'false')

    def checkout(self, path, commit):
        self.run(path, 'update-ref', '--no-deref', 'HEAD', commit)
        self.run(path, 'read-tree', commit)
        self.run(path, 'checkout-index', '-a')

    def check(self, *, index=None, commit=None):
        with tempfile.TemporaryDirectory(dir=self.root) as name:
            path = Path(name)
            self.init(path)
            if index is not None:
                # write-tree can rewrite cache-tree entries: operate only on a copy.
                copy = self.root / 'input-index'
                copy.write_bytes(index)
                env = dict(os.environ, GIT_INDEX_FILE=str(copy),
                           GIT_OBJECT_DIRECTORY=str(path / '.git/objects'))
                tree = git('write-tree', env=env)
            else:
                tree = resolve(commit + '^{tree}')
            # The gate uses base...HEAD. Anchor the exact tree directly on main,
            # even for divergent histories or a tip with no newly reachable commits.
            target = self.run(path, 'commit-tree', tree, '-p', self.base, '-m', 'local candidate')
            self.checkout(path, target)
            paths = self.run(path, 'diff', '--name-only', '-z', self.base, 'HEAD').split('\0')
            if any(not p.isprintable() or '"' in p or '\\' in p for p in paths):
                raise ValueError('changed path cannot be represented by local gate')
            print(f'local candidate: {commit or "index"} tree={tree} base={self.base}', file=sys.stderr)
            subprocess.run([sys.executable, '-I', '-B', str(self.policy / RUNNER), '--stage', 'local',
                            '--repo', str(path), '--policy-repo', str(self.policy), '--base-ref', self.base],
                           cwd=self.policy, env=self.env, stdout=sys.stderr, check=True)


def main():
    mode, *gate = sys.argv[1:]
    if gate != [RUNNER, '--stage', 'local'] or mode not in ('commit', 'push'):
        raise ValueError('invalid local gate invocation')
    os.environ['GIT_NO_REPLACE_OBJECTS'] = '1'
    if mode == 'push':
        updates = push_tips(sys.stdin.buffer)
        if not updates:
            return  # Only a fully validated deletion-only stream needs no policy.
    base = resolve(MAIN + '^{commit}')
    if os.environ.get('SCENARIO_TEST_BASE_SHA', base) != base:
        raise ValueError('SCENARIO_TEST_BASE_SHA must match the trusted origin/main SHA')
    with tempfile.TemporaryDirectory(prefix='local-gate-') as tmp:
        if mode == 'commit':
            head = head_state()
            path = Path(git('rev-parse', '--git-path', 'index'))
            snapshot = index_state(path)
            Views(Path(tmp), base).check(index=snapshot[-1])
            if head_state() != head or index_state(path) != snapshot:
                raise ValueError('commit target or index changed during validation')
        else:
            views = Views(Path(tmp), base)
            checked = set()
            for src, new, tip, exclude in updates:
                commits = git('rev-list', '--reverse', tip, '--not', base, *exclude).splitlines()
                for commit in [*commits, tip]:
                    if commit not in checked:
                        views.check(commit=commit)
                        checked.add(commit)
            if any(resolve(src + '^{object}') != new for src, new, _, _ in updates):
                raise ValueError('push source changed during validation')
        if resolve(MAIN) != base:
            raise ValueError('trusted base changed during validation')


if __name__ == '__main__':
    try:
        main()
    except (OSError, ValueError, subprocess.CalledProcessError) as exc:
        sys.exit(f'scenario gate failed closed: {exc}')
