// SPDX-License-Identifier: Apache-2.0
import test from 'node:test';
import assert from 'node:assert/strict';
import { outcome, render, validateIdentity } from './windows-menu-session.mjs';

const identity = { role: 'baseline', version: '1.199.0.0', hash: 'a'.repeat(64) };
test('bind the exact release and hash before input', () => {
  validateIdentity(identity, identity.hash);
  for (const version of ['1.199.1', '1.199.0.1', '1.199.0-beta']) {
    assert.throws(() => validateIdentity({ ...identity, version }, identity.hash));
  }
  assert.throws(() => validateIdentity({ ...identity, role: 'candidate' }, 'b'.repeat(64)));
});

test('measure actual acknowledgments rather than guessing from focus or menu route', () => {
  const sample = { menu: ['session.send'], focused: false, draft: false, running: true,
    accepted: ['queue'], pending: 0, failed: 0, cleared: true, users: 0 };
  const enter = { key: 'Enter', inside: false, running: true };
  assert.deepEqual(outcome(enter, sample).actions, ['queue']);
  assert.deepEqual(outcome(enter, { ...sample, menu: [], accepted: ['guide'] }).actions, ['guide']);
  for (const extra of [{ pending: 1 }, { failed: 1 }, { accepted: [] }, { accepted: ['guide', 'queue'] },
    { menu: ['session.send', 'session.send'] }, { cleared: false }]) {
    assert.throws(() => outcome(enter, { ...sample, ...extra }));
  }
  assert.throws(() => outcome({ ...enter, running: false }, { ...sample, accepted: ['send'], users: 2 }));
});

test('render observed case evidence and baseline side by side', () => {
  const row = { running: true, inside: false, key: 'Enter', outcome: 'queue', count: 1 };
  const base = { ...identity, rows: [row], chrome: { dpi: 120 } };
  const table = render({ ...base, role: 'candidate', rows: [{ ...row, outcome: 'guide' }] }, base);
  assert.match(table, /Ctrl\+Enter.*queue.*guide/);
  assert.match(table, /120/);
});
