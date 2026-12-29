"""Coverage and failure contracts for the Windows Rust fan-out."""
import json
import tempfile
import unittest
from pathlib import Path

import check_rust_shards as gate


class RustShardsTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.inventory = self.root / 'inventory.json'
        self.inventory.write_text(json.dumps({'rust-suites': {'crate': {
            'status': 'listed', 'testcases': {
                'one': {'ignored': False}, 'two': {'ignored': False},
                'ignored': {'ignored': True},
            },
        }}}), encoding='utf-8')

    def report(self, shard, name, outcome=''):
        path = self.root / f'windows-rust-shard-{shard}' / 'junit.xml'
        path.parent.mkdir(exist_ok=True)
        path.write_text(f'<testsuites><testsuite name="crate"><testcase name="{name}" '
                        f'time="0.4">{outcome}</testcase></testsuite></testsuites>', encoding='utf-8')

    def test_partition_union_is_exact(self):
        self.report('1', 'one')
        self.report('2', 'two')
        self.assertEqual(len(gate.verify(self.inventory, self.root, 2)), 2)

    def test_same_total_with_duplicate_and_missing_test_fails(self):
        self.report('1', 'one')
        self.report('2', 'one')
        with self.assertRaises(ValueError):
            gate.verify(self.inventory, self.root, 2)

    def test_failed_skipped_and_missing_shard_fail(self):
        self.report('1', 'one')
        for outcome in ('<failure/>', '<error/>', '<skipped/>'):
            with self.subTest(outcome=outcome):
                self.report('2', 'two', outcome)
                with self.assertRaises(ValueError):
                    gate.verify(self.inventory, self.root, 2)
        (self.root / 'windows-rust-shard-2' / 'junit.xml').unlink()
        with self.assertRaises(FileNotFoundError):
            gate.verify(self.inventory, self.root, 2)


if __name__ == '__main__':
    unittest.main()
