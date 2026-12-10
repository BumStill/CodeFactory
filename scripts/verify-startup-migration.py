#!/usr/bin/env python3
"""M330: exercise the exact release binary's native setup with synthetic stores."""
import argparse
from contextlib import closing
import hashlib
from pathlib import Path
import re
import sqlite3
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
V170 = '1880d09359fb7e58d89b3c053a78596378a3b4f9'
MIGRATIONS = f'{V170}:src-tauri/migrations'


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def seed(directory, broken):
    directory.mkdir()
    names = subprocess.check_output(['git', 'ls-tree', '--name-only', MIGRATIONS],
                                    cwd=ROOT, encoding='utf-8').splitlines()
    versions = []
    with closing(sqlite3.connect(directory / 'codefactory.db')) as db, db:
        db.execute('''CREATE TABLE _sqlx_migrations (
            version BIGINT PRIMARY KEY, description TEXT NOT NULL,
            installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
            success BOOLEAN NOT NULL, checksum BLOB NOT NULL, execution_time BIGINT NOT NULL)''')
        for name in sorted(names):
            match = re.fullmatch(r'(\d+)_(.+)\.sql', name)
            if not match:
                continue
            version = int(match[1])
            versions.append(version)
            sql = subprocess.check_output(['git', 'show', f'{MIGRATIONS}/{name}'], cwd=ROOT)
            db.executescript(sql.decode('utf-8'))
            checksum = bytes(48) if version == 2 else hashlib.sha384(sql).digest()
            db.execute('INSERT INTO _sqlx_migrations(version,description,success,checksum,execution_time) VALUES (?,?,1,?,0)',
                       (version, match[2].replace('_', ' '), checksum))
        require(versions == list(range(1, 30)), f'unexpected v1.170.0 migration set: {versions}')
        db.execute("""INSERT INTO wakeup_schedules (id, session_id, prompt, source, next_at, status, created_at)
                      VALUES ('m330', 'synthetic', 'fixture', 'user_requested', 5, 'pending', 1)""")
        if broken:
            db.executescript('''CREATE TRIGGER inject_failure BEFORE UPDATE ON wakeup_schedules
                BEGIN SELECT RAISE(ABORT, 'M330 injected retirement failure'); END;''')


def run(exe, fixture, evidence, label, failure=False):
    startup_log = fixture / 'startup.log'
    if startup_log.exists():
        startup_log.unlink()
    log_file = evidence / f'{label}.process.log'
    with log_file.open('wb') as log, subprocess.Popen(
            [str(exe), '--startup-migration-smoke', str(fixture)],
            cwd=fixture, stdout=log, stderr=subprocess.STDOUT) as app:
        try:
            if not failure:
                require(app.wait(timeout=90) == 0, f'{label}: setup failed; see {log_file}')
            else:
                deadline = time.monotonic() + 90
                while time.monotonic() < deadline:
                    require(app.poll() is None, 'faulted app exited without waiting for acknowledgement')
                    if startup_log.exists() and 'step=database status=failed' in startup_log.read_text():
                        break
                    time.sleep(0.25)
                else:
                    raise RuntimeError('faulted app did not report database upgrade failure')
                if sys.platform == 'darwin':
                    capture = subprocess.run(
                        ['screencapture', '-x', '-T', '2', str(evidence / 'upgrade-failed.png')],
                        timeout=15, check=False)
                    if capture.returncode != 0:
                        print('M330: screenshot unavailable in this GUI session', file=sys.stderr)
                require(app.poll() is None, 'faulted app did not stay in the failure UI')
        finally:
            if app.poll() is None:
                app.kill()
                app.wait(timeout=10)
            if startup_log.exists():
                (evidence / f'{label}.startup.log').write_bytes(startup_log.read_bytes())
    contents = startup_log.read_text()
    require('step=database status=completed' in contents if not failure else
            'step=database status=completed' not in contents, f'{label}: wrong database startup result')
    require(not list((fixture / 'crash').glob('panic-*.log')), f'{label}: startup panicked')
    output = log_file.read_text(errors='replace')
    require('Failed to setup app' not in output, f'{label}: setup hook failed')
    if failure and sys.platform != 'win32':
        require('M330 injected retirement failure' in output and
                'You can still use your previous version' in output,
                f'{label}: did not reach the expected database failure notice')
    print(f'M330 {label}: {contents.strip()}', flush=True)


def check_store(fixture, status, receipt):
    with closing(sqlite3.connect(fixture / 'codefactory.db')) as db, db:
        require(db.execute('SELECT status FROM wakeup_schedules').fetchall() == [(status,)],
                'unexpected schedule state')
        if receipt:
            require(db.execute('SELECT version FROM wake_migration_receipts').fetchall() == [(326,)],
                    'expected exactly one retirement receipt')
        else:
            require(not db.execute("SELECT 1 FROM sqlite_master WHERE name = 'wake_migration_receipts'").fetchall(),
                    'failed transaction should not leave a retirement receipt')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('evidence_dir', type=Path)
    args = parser.parse_args()
    exe = args.binary.resolve(strict=True)
    evidence = args.evidence_dir.resolve()
    evidence.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix='codefactory-m330-') as path:
        good, broken = Path(path) / 'good', Path(path) / 'broken'
        seed(good, broken=False)
        run(exe, good, evidence, 'v170-checksum-mismatch')
        check_store(good, 'cancelled', receipt=True)
        run(exe, good, evidence, 'v170-second-start')
        check_store(good, 'cancelled', receipt=True)
        seed(broken, broken=True)
        run(exe, broken, evidence, 'v170-broken-retirement', failure=True)
        check_store(broken, 'pending', receipt=False)
        print('M330 release startup gate passed; broken retirement was rejected.', flush=True)


if __name__ == '__main__':
    main()
