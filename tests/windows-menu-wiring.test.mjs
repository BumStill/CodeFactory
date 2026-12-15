// SPDX-License-Identifier: Apache-2.0
import test from 'node:test';
import assert from 'node:assert/strict';
import { DatabaseSync } from 'node:sqlite';
import { admissions, official, verifyAsset, runMenuSession, readEffects, installObserver, outcome } from './windows-menu-session.mjs';

test('durable routes: isolate by session and marker, reject mixed or late duplicates', t => {
  const db = new DatabaseSync(':memory:');
  t.after(() => db.close());
  db.exec(`CREATE TABLE messages(session_id,role,content);
    CREATE TABLE queued_dispatch_messages(session_id,status,content);
    CREATE TABLE pending_steer_messages(session_id,status,content);
    INSERT INTO messages VALUES ('other','user','a'), ('s','assistant','a'), ('s','user','b');`);
  const marker = { id: 's', text: 'a' };
  assert.deepEqual(admissions(db, marker, false), []);
  assert.deepEqual(admissions(db, { ...marker, text: 'b' }, false), ['send']);
  db.exec(`INSERT INTO pending_steer_messages VALUES ('s','pending','a')`);
  assert.deepEqual(admissions(db, marker, true), ['guide']);
  assert.throws(() => admissions(db, marker, false));
  db.exec(`INSERT INTO queued_dispatch_messages VALUES ('s','queued','a')`);
  assert.throws(() => admissions(db, marker, true));
  db.exec(`DELETE FROM pending_steer_messages`);
  assert.deepEqual(admissions(db, marker, true), ['queue']);
  db.exec(`UPDATE queued_dispatch_messages SET status='delivered'; INSERT INTO messages VALUES ('s','user','a')`);
  assert.deepEqual(admissions(db, marker, true), ['queue']);
  db.exec(`INSERT INTO messages VALUES ('s','user','a')`);
  assert.throws(() => admissions(db, marker, true));
});

test('reject wrong setup and prevent treating the installer as an application', () => {
  assert.equal(typeof runMenuSession, 'function');
  assert.equal(official.name, 'CodeFactory_1.199.0_x64-setup.exe');
  assert.equal(official.sha256, 'f858c7afcfb164f2d668ac7691d67fc23d877dcd4fd023f67122f1cee99dc565');
  assert.throws(() => verifyAsset(official.name, '0'.repeat(64), 'a'.repeat(64)));
  assert.throws(() => verifyAsset(official.name, official.sha256, official.sha256));
  verifyAsset(official.name, official.sha256, 'a'.repeat(64));
});

test('observe IPC promises without replacing the reply; reject false, stale and duplicate admissions', async t => {
  let reply;
  const api = { transformCallback: () => 1, invoke: () => Promise.resolve(reply) };
  const box = { value: '' };
  globalThis.window = { __TAURI_INTERNALS__: api };
  globalThis.document = { querySelector: s => s === 'textarea' ? box : null, querySelectorAll: () => [], activeElement: box };
  t.after(() => { delete globalThis.window; delete globalThis.document; });
  await installObserver();
  const c = { running: true, key: 'Enter' };
  const row = { id: 'q', sessionId: 's', content: 'marker', status: 'queued' };
  for (const [route, response, expected] of [
    ['queue_interjection', true, 'guide'], ['queue_interjection', false, null],
    ['enqueue_queued_dispatch_message', row, 'queue'],
    ['enqueue_queued_dispatch_message', { ...row, sessionId: 'other' }, null],
    ['enqueue_queued_dispatch_message', { ...row, status: 'failed' }, null],
    ['queue_interjection', true, 'duplicate'],
  ]) {
    window.__cf033.sample = { id: 's', text: 'marker', accepted: [], menu: [], pending: 0, failed: 0 };
    const args = { sessionId: 's', message: 'marker', content: 'marker' };
    reply = response;
    const result = api.invoke(route, args);
    assert.equal(window.__cf033.sample.pending, 1);
    assert.equal(await result, response);
    if (expected === 'duplicate') await api.invoke(route, args);
    reply = true;
    const snapshot = await readEffects();
    if (!expected || expected === 'duplicate') assert.throws(() => outcome(c, snapshot));
    else assert.deepEqual(outcome(c, snapshot).actions, [expected]);
  }
});
