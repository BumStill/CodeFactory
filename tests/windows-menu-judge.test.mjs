// SPDX-License-Identifier: Apache-2.0
import test from 'node:test';
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { cases } from './windows-menu-native.mjs';
import { judge } from './windows-menu-judge.mjs';
import { captureIdentity } from './windows-menu-session.mjs';

const digest = bytes => createHash('sha256').update(bytes).digest('hex');
function fixture(role) {
  const base = role === 'baseline';
  const identity = { role, runId: `isolated-${role}`, buildId: `build-${role}`,
    source: base ? '69bd89e12c50c41ab1a775a370752b5cb4a38145' : 'e65ed526889c756b5f1b998f142639eace9f1d7a',
    version: base ? '1.199.0.0' : '1.200.0', hash: digest(role) };
  const rows = cases.map(c => ({ ...c, outcome: c.key === 'N' ? 'new' : c.key === 'L' ? 'focus' : c.running ? 'queue' : 'send' }));
  const report = { ...identity, status: 'collected', chrome: { dpi: 120, menu: base, caption: true, system: true, close: true, minimize: true, maximize: true }, rows };
  const pin = { ...identity, dpi: 120, receiptSha256: digest(JSON.stringify(report)),
    counts: rows.map(r => ({ ...r, calls: 1, settled: true })) };
  if (base) pin.setupSha256 = 'f858c7afcfb164f2d668ac7691d67fc23d877dcd4fd023f67122f1cee99dc565';
  return { report, pin };
}

test('only protected identities and independent settled call counts can corroborate two captures', () => {
  const run = (modify = () => {}) => {
    const b = fixture('baseline'), c = fixture('candidate');
    modify(b, c);
    return judge({ baseline: b.pin, candidate: c.pin }, Buffer.from(JSON.stringify(b.report)), Buffer.from(JSON.stringify(c.report)));
  };
  const env = { CF033_ROLE: 'candidate', CF033_BUILD_ID: 'local', CF033_RUN_ID: 'isolated', CF033_SOURCE_SHA: 'a'.repeat(40) };
  assert.equal(captureIdentity(env).runId, env.CF033_RUN_ID);
  for (const key of ['CF033_BASELINE_JSON', 'CF033_V1199_EXE', 'CF033_COUNTS', 'GITHUB_TOKEN']) {
    assert.throws(() => captureIdentity({ ...env, [key]: 'forbidden' }));
  }
  const match = run();
  assert.equal(match.status, 'matched-not-live');
  assert.equal(match.releaseAllowed, false);
  for (const mutate of [
    (b,c) => { delete c.pin.counts; c.report.counts = b.pin.counts; c.pin.receiptSha256 = digest(JSON.stringify(c.report)); },
    b => { b.pin.counts[2].settled = false; },
    (b,c) => { c.pin.counts.pop(); },
  ]) assert.equal(run(mutate).status, 'inconclusive-count');
  for (const mutate of [
    b => { b.report.version = '1.199.1'; },
    b => { b.pin.setupSha256 = b.pin.hash; },
    (b,c) => { c.pin.source = b.pin.source; },
    (b,c) => { c.pin.runId = b.pin.runId; },
    (b,c) => { c.pin.counts[4].calls = 2; },
    (b,c) => { c.pin.counts[0].calls = 0; },
    (b,c) => { c.report.rows[8].outcome = c.pin.counts[8].outcome = 'guide'; c.pin.receiptSha256 = digest(JSON.stringify(c.report)); },
  ]) assert.equal(run(mutate).status, 'failed');
});
