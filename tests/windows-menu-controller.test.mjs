// SPDX-License-Identifier: Apache-2.0
import test from 'node:test';
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { DatabaseSync } from 'node:sqlite';
import { warmupRow } from './windows-menu-session.mjs';
import { streamController, controlledTurn, originals, verifySettled } from './windows-menu-controller.mjs';

test('fresh database waits for product-created steering schema without writing', t => {
  const db = new DatabaseSync(':memory:');
  t.after(() => db.close());
  db.exec('PRAGMA query_only = ON');
  assert.equal(warmupRow(db, { id: 'warmup', text: 'probe' }), null);
  assert.equal(db.prepare('SELECT count(*) AS n FROM sqlite_master').get().n, 0);
});

test('controller requires held stream evidence, rejects stale bindings and cleans up disconnect', async () => {
  const scope = { role: 'candidate', runId: 'trial' };
  const events = [];
  const parent = streamController(scope, {
    arm: async ({ marker }) => { events.push('arm'); return marker; },
    ready: async () => 'wrong-marker',
    release: async ({ marker }) => { events.push('release'); return marker; },
  });
  const turn = controlledTurn(scope, parent.handle);
  await assert.rejects(turn.hold('warmup', async () => events.push('send')), /stream marker/);
  const request = { ...scope, marker: 'CF033-00000000-0000-4000-8000-000000000001', phase: 'arm', sampleId: 7 };
  await assert.rejects(parent.handle({ ...request, role: 'baseline' }));
  await parent.handle(request);
  await assert.rejects(parent.handle({ ...request, sampleId: 8, phase: 'release' }));
  await parent.close();
  assert.deepEqual(events, ['arm', 'send', 'release', 'arm', 'release']);
});

test('release applied but ack lost: disconnect cannot replay or confirm the effect', async () => {
  const scope = { role: 'candidate', runId: 'lost-ack' };
  const effects = [];
  const parent = streamController(scope, {
    arm: async ({ marker }) => marker,
    ready: async ({ marker }) => marker,
    release: async ({ marker }) => {
      effects.push(marker); // Non-idempotent endpoint: mutate before losing the reply.
      throw Error('ack lost');
    },
  });
  const turn = controlledTurn(scope, parent.handle);
  let marker;
  await turn.hold(7, async value => { marker = value; });
  await assert.rejects(turn.release(), /ack lost/);
  const [disconnect, repeated] = await Promise.allSettled([parent.close(), parent.close()]);
  assert.deepEqual(effects, [marker]);
  for (const result of [disconnect, repeated]) {
    assert.equal(result.status, 'rejected');
    assert.equal(result.reason.code, 'RELEASE_UNCONFIRMED');
    assert.equal(result.reason.marker, marker);
  }
});

// Contract tests only. No application, signing credentials or OS input.
test('warm-up and scoring release exactly once, including failed observation', async () => {
  const events = [];
  const exchange = async request => { events.push(request.phase); return { ...request }; };
  const turn = controlledTurn({ runId: 'isolated-a', role: 'baseline' }, exchange);
  await turn.hold('warmup', async marker => { assert.ok(marker); events.push('send'); });
  await turn.release();
  await turn.release();
  await assert.rejects(turn.hold('07', async () => { throw Error('input failed'); }), /input failed/);
  await turn.release();
  assert.deepEqual(events, ['arm', 'send', 'ready', 'release', 'arm', 'release']);
  const stale = controlledTurn({ runId: 'isolated-b', role: 'candidate' }, async r => ({ ...r, runId: 'other' }));
  await assert.rejects(stale.hold('warmup', () => assert.fail('must not type')), /ack/);
});

test('settlement distinguishes delivery from a second shortcut and rejects pending or changed evidence', () => {
  const before = { persisted: ['queue'], accepted: ['queue'], menu: ['session.send'], durableOnly: false };
  const after = { ...before, accepted: ['queue', 'send'], running: false, pending: 0, failed: 0, users: 1 };
  verifySettled(before, after, 'delivered');
  for (const change of [{ running: true }, { pending: 1 }, { users: 2 }, { accepted: ['queue', 'queue'] },
    { persisted: ['guide'] }, { menu: ['session.send', 'session.send'] }]) {
    assert.throws(() => verifySettled(before, { ...after, ...change }, 'delivered'));
  }
  assert.throws(() => verifySettled(before, after, 'queued'));
});

test('controller seals original bytes before accepting the other role; verifier must authenticate the exact binding', async () => {
  const make = role => {
    const record = { role, runId: `test-${role}`, buildId: `build-${role}`, hash: createHash('sha256').update(role).digest('hex'),
      source: (role === 'baseline' ? 'a' : 'b').repeat(40), version: '1.199.0', chrome: { dpi: 120 }, status: 'collected' };
    const bytes = Buffer.from(JSON.stringify(record));
    const pin = { ...record, dpi: 120, receiptSha256: createHash('sha256').update(bytes).digest('hex') };
    return { bytes, pin };
  };
  const b = make('baseline'), c = make('candidate');
  const expected = [b.pin, c.pin].map(p => JSON.stringify(p));
  const store = originals(async (pin, proof) => JSON.stringify(pin) === expected[proof]);
  await assert.rejects(store.accept(c.pin, c.bytes, 1));
  await assert.rejects(store.accept(b.pin, c.bytes, 0));
  await assert.rejects(store.accept(b.pin, b.bytes, 1));
  await store.accept(b.pin, b.bytes, 0);
  const saved = Buffer.from(b.bytes);
  b.bytes.fill(0); b.pin.runId = 'mutated';
  await assert.rejects(store.accept(b.pin, saved, 0));
  await store.accept(c.pin, c.bytes, 1);
  const copy = store.exportOriginal('baseline');
  assert.deepEqual(copy, saved);
  copy.fill(0);
  assert.deepEqual(store.exportOriginal('baseline'), saved);
  assert.equal(store.verdict().releaseAllowed, false);
});
