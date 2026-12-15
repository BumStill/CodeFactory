// SPDX-License-Identifier: Apache-2.0
import test from 'node:test';
import assert from 'node:assert/strict';
import { checkWindow, compare, cases, classify } from './windows-menu-native.mjs';

test('one observed effect, no mixed double deliveries or premature success', () => {
  const sample = { settled: true, actions: ['queue'] };
  const enter = { key: 'Enter', running: true };
  assert.deepEqual(classify(enter, sample), { outcome: 'queue', count: 1 });
  for (const actions of [[], ['queue','guide'], ['guide','guide'], ['send']]) {
    assert.throws(() => classify(enter, { ...sample, actions }));
  }
  assert.throws(() => classify(enter, { ...sample, settled: false }));
  assert.throws(() => classify({ key: 'L' }, { settled: true, actions: ['focus'], focused: false }));
  assert.throws(() => classify({ key: 'N' }, { settled: true, actions: ['new'], draft: false }));
});

const chrome = { menu: false, system: true, minimize: true, maximize: true, close: true, caption: true, dpi: 120 };
test('Win32: only the application menu may disappear', () => {
  checkWindow(chrome, 'candidate');
  checkWindow({ ...chrome, menu: true }, 'baseline');
  for (const key of ['menu', 'system', 'minimize', 'maximize', 'close', 'caption']) {
    assert.throws(() => checkWindow({ ...chrome, [key]: !chrome[key] }, 'candidate'));
  }
  assert.throws(() => checkWindow(chrome, 'baseline'));
});

function receipt(role) {
  return { role, version: role === 'baseline' ? '1.199.0' : '1.200.0', hash: (role === 'baseline' ? 'a' : 'b').repeat(64),
    chrome: { ...chrome, menu: role === 'baseline' },
    rows: cases.map(c => ({ ...c, outcome: c.key === 'N' ? 'new' : c.key === 'L' ? 'focus' :
      !c.running ? 'send' : c.inside ? 'queue' : 'guide', count: 1 })) };
}
test('match all twelve observations; reject duplicate, lost, changed and partial samples', () => {
  const base = receipt('baseline');
  assert.equal(new Set(cases.map(c => `${c.key}/${c.running}/${c.inside}`)).size, 12);
  compare(base, receipt('candidate'));
  for (const mutate of [r => r.rows.pop(), r => r.rows.push(r.rows[0]), r => r.hash = base.hash,
    r => r.chrome.dpi = 96, r => r.rows[0].count = 2, r => r.rows[1].count = 0,
    r => r.rows.find(x => x.outcome === 'queue').outcome = 'guide']) {
    const bad = receipt('candidate');
    mutate(bad);
    assert.throws(() => compare(base, bad));
  }
  assert.throws(() => compare({ ...base, version: '1.198.0' }, receipt('candidate')));
});
