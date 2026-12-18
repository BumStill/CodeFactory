#!/usr/bin/env python3
"""Verify that every non-ignored test in the Windows archive passed exactly once."""
import argparse
import json
import math
import os
import xml.etree.ElementTree as ET
from pathlib import Path


def verify(inventory: Path, reports: Path, shards: int) -> dict[tuple[str, str], float]:
    suites = json.loads(inventory.read_text(encoding='utf-8-sig'))['rust-suites']
    expected = set()
    for binary, suite in suites.items():
        if suite['status'] != 'listed':
            raise ValueError(f'Incomplete test discovery for {binary}')
        expected.update((binary, name) for name, case in suite['testcases'].items()
                        if case['ignored'] is False)
    if not expected or shards < 1:
        raise ValueError('Empty Rust test inventory or invalid shard count')
    print(f'Full archive: {len(expected)} non-ignored tests')
    actual = {}
    for shard in range(1, shards + 1):
        root = ET.parse(reports / f'windows-rust-shard-{shard}' / 'junit.xml').getroot()
        if root.tag != 'testsuites':
            raise ValueError(f'Shard {shard}: invalid JUnit root')
        count = 0
        for suite in root.findall('testsuite'):
            for case in suite.findall('testcase'):
                key = (suite.attrib['name'], case.attrib['name'])
                if key in actual or key not in expected:
                    raise ValueError(f'Shard {shard}: duplicate or unexpected test {key}')
                if any(child.tag in {'failure', 'error', 'skipped'} for child in case):
                    raise ValueError(f'Shard {shard}: test did not pass: {key}')
                seconds = float(case.attrib['time'])
                if not math.isfinite(seconds) or seconds < 0:
                    raise ValueError(f'Shard {shard}: invalid duration: {key}')
                actual[key] = seconds
                count += 1
        if not count:
            raise ValueError(f'Shard {shard}: no executed tests')
        print(f'Shard {shard}: {count} passed')
    missing = expected - actual.keys()
    if missing:
        raise ValueError(f'Missing {len(missing)} test(s): {sorted(missing)[:10]}')
    print(f'Coverage verified: {len(actual)} / {len(expected)}')
    return actual


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('inventory', type=Path)
    parser.add_argument('reports', type=Path)
    parser.add_argument('shards', type=int)
    args = parser.parse_args()
    actual = verify(args.inventory, args.reports, args.shards)
    top = ['### Slowest Windows Rust tests', '', '| Seconds | Binary / test |', '| ---: | --- |']
    for (binary, name), seconds in sorted(actual.items(), key=lambda item: -item[1])[:10]:
        top.append(f'| {seconds:.3f} | `{binary} / {name}` |')
    print('\n'.join(top))
    if summary := os.environ.get('GITHUB_STEP_SUMMARY'):
        with Path(summary).open('a', encoding='utf-8') as handle:
            handle.write(f'Verified {len(actual)} tests across {args.shards} shards.\n\n' + '\n'.join(top) + '\n')


if __name__ == '__main__':
    main()
