// SPDX-License-Identifier: Apache-2.0
import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';

// Collector side of a dedicated Node IPC channel. No network or timer-based
// substitute for an acknowledgement from the controlled streaming endpoint.
export function streamExchange(request) {
  assert.ok(process.connected && process.send, 'blocked-capability: missing CF033 controller IPC');
  return new Promise((resolve, reject) => {
    function finish(error, value) {
      clearTimeout(timer);
      process.off('message', receive);
      process.off('disconnect', disconnected);
      if (error) reject(error); else resolve(value);
    }
    const receive = message => finish(null, message);
    const disconnected = () => finish(Error('CF033 controller disconnected'));
    const timer = setTimeout(() => finish(Error(`CF033 ${request.phase} timeout`)), 15000);
    process.once('message', receive);
    process.once('disconnect', disconnected);
    try { process.send(request, error => { if (error) finish(error); }); }
    catch (error) { finish(error); }
  });
}

// Parent must arm a unique marker, confirm the matching stream is held on
// ready, and acknowledge release only after unblocking it. Reap on disconnect.
export function controlledTurn({ role, runId }, exchange = streamExchange) {
  let active;
  async function request(binding, phase) {
    const message = { role, runId, ...binding, phase };
    assert.deepEqual(await exchange({ ...message }), message, 'incorrect stream acknowledgement');
  }
  async function release() {
    const binding = active;
    active = undefined;
    if (binding) await request(binding, 'release');
  }
  return {
    async hold(sampleId, send) {
      assert.ok(!active, 'overlapping controlled turns');
      active = { sampleId, marker: `CF033-${randomUUID()}` };
      try {
        await request(active, 'arm');
        await send(active.marker);
        await request(active, 'ready');
      } catch (error) {
        await release();
        throw error;
      }
    },
    release,
  };
}

export function verifySettled(before, after, status) {
  assert.equal(after.running, false);
  assert.equal(after.pending, 0);
  assert.equal(after.failed, 0);
  assert.ok(after.users <= 1);
  assert.deepEqual(after.menu, before.menu, 'late menu event');
  assert.deepEqual(after.persisted, before.persisted, 'durable route changed');
  const [route] = before.persisted;
  if (route === 'queue' || route === 'guide') assert.equal(status, 'delivered');
  // A queued item may generate a single follow-up send on drain. This is
  // effect evidence only: handler counts remain exclusively controller-owned.
  if (route === 'queue' && after.accepted.length > before.accepted.length) {
    assert.deepEqual(after.accepted, [...before.accepted, 'send']);
  } else assert.deepEqual(after.accepted, before.accepted, 'late submission');
}
