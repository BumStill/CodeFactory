// SPDX-License-Identifier: Apache-2.0
// Trusted process only. The collector receives stream acknowledgements, never
// this store, the other role's bytes, the manifest, verifier or call traces.
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { judge } from './windows-menu-judge.mjs';
export { controlledTurn, verifySettled } from './windows-menu-flow.mjs';

// Bind one dedicated collector channel to one controlled endpoint. The host
// forwards handle(message) replies only on that channel and closes on disconnect.
// Each adapter operation must return the marker it actually armed, held or freed.
export function streamController({ role, runId }, endpoint) {
  assert.ok(['baseline', 'candidate'].includes(role) && typeof runId === 'string' && runId);
  let active, ready = false, closed = false;
  const used = new Set();
  let unconfirmed;
  async function release() {
    if (unconfirmed) throw unconfirmed;
    if (!active) return;
    // A missing or mismatched ack does not prove the effect failed. Keep the
    // binding quarantined: serialized retries and disconnects must not replay it.
    try {
      const marker = await endpoint.release({ ...active });
      assert.equal(marker, active.marker, 'wrong released stream marker');
    } catch (cause) {
      unconfirmed = Object.assign(new Error(`release unconfirmed: ${cause?.message ?? cause}`, { cause }), {
        code: 'RELEASE_UNCONFIRMED', marker: active.marker,
      });
      throw unconfirmed;
    }
    active = undefined;
    ready = false;
  }
  async function handle({ role: caller, runId: run, sampleId, marker, phase }) {
    assert.ok(!closed && caller === role && run === runId, 'wrong stream scope');
    if (unconfirmed) throw unconfirmed;
    assert.ok(sampleId === 'warmup' || (Number.isInteger(sampleId) && sampleId >= 7 && sampleId <= 12));
    assert.match(marker, /^CF033-[0-9a-f-]{36}$/);
    const binding = { role, runId, sampleId, marker };
    if (phase === 'arm') {
      assert.ok(!active && !used.has(sampleId) && !used.has(marker), 'overlapping or replayed stream');
      used.add(sampleId);
      used.add(marker);
      active = binding;
      assert.equal(await endpoint.arm({ ...binding }), marker, 'wrong armed stream marker');
    } else {
      assert.deepEqual(binding, active, 'wrong active stream');
      if (phase === 'ready') {
        assert.ok(!ready, 'duplicate readiness request');
        assert.equal(await endpoint.ready({ ...binding }), marker, 'wrong held stream marker');
        ready = true;
      } else {
        assert.equal(phase, 'release');
        await release();
      }
    }
    return { ...binding, phase };
  }
  // Serialize requests, including cleanup after failed readiness. The adapter
  // must bound its own I/O and abort outstanding waits on channel loss.
  let tail = Promise.resolve();
  function enqueue(operation) {
    const next = tail.then(operation, operation);
    tail = next;
    return next;
  }
  return {
    handle: message => enqueue(() => handle(message)),
    close: () => { closed = true; return enqueue(release); },
  };
}

// One protected instance per DPI pair. The trusted host must authenticate the
// ENTIRE pin (including the receipt digest and independently collected counts)
// against its own build/installation records. No default verifier or guest paths.
export function originals(authenticate) {
  assert.equal(typeof authenticate, 'function');
  const records = new Map();
  let busy = false;
  return Object.freeze({
    async accept(binding, input, proof) {
      assert.ok(!busy && records.size < 2, 'original already sealed or in progress');
      const role = records.size ? 'candidate' : 'baseline';
      assert.equal(binding.role, role);
      assert.ok(Buffer.isBuffer(input) && input.length > 0 && input.length <= 256 * 1024);
      const bytes = Buffer.from(input);
      const pin = structuredClone(binding);
      assert.equal(createHash('sha256').update(bytes).digest('hex'), pin.receiptSha256);
      busy = true;
      try {
        assert.equal(await authenticate(structuredClone(pin), proof), true, 'unauthenticated binding');
        const receipt = JSON.parse(bytes.toString('utf8'));
        assert.equal(receipt.status, 'collected');
        for (const k of ['role', 'runId', 'buildId', 'source', 'hash', 'version']) {
          assert.ok(typeof pin[k] === 'string' && pin[k].length && pin[k] === receipt[k], `invalid ${k}`);
        }
        assert.ok([96, 120, 144].includes(pin.dpi) && receipt.chrome?.dpi === pin.dpi);
        const prior = records.get('baseline')?.pin;
        if (prior) {
          assert.equal(pin.dpi, prior.dpi);
          for (const k of ['runId', 'buildId', 'source', 'hash']) assert.notEqual(pin[k], prior[k]);
        }
        records.set(role, { pin, bytes });
      } finally {
        busy = false;
      }
    },
    exportOriginal(role) {
      assert.ok(records.has(role));
      return Buffer.from(records.get(role).bytes);
    },
    verdict() {
      const base = records.get('baseline'), next = records.get('candidate');
      return judge({ baseline: base?.pin, candidate: next?.pin }, base?.bytes, next?.bytes);
    },
  });
}
