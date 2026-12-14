// SPDX-License-Identifier: Apache-2.0
// Protected controller only. Pin this module and its imports outside both test
// sandboxes. Never derive the manifest or independent call trace from a receipt.
import { createHash } from 'node:crypto';
import { cases, checkWindow } from './windows-menu-native.mjs';

const release = '69bd89e12c50c41ab1a775a370752b5cb4a38145';
const setup = 'f858c7afcfb164f2d668ac7691d67fc23d877dcd4fd023f67122f1cee99dc565';
const digest = /^[a-f0-9]{64}$/;
const identifier = /^[a-zA-Z0-9_.-]{1,128}$/;
const sameCase = (a, b) => a?.key === b.key && a.running === b.running && a.inside === b.inside;

function decode(role, pin, bytes) {
  if (!Buffer.isBuffer(bytes) || bytes.length > 256 * 1024 ||
      createHash('sha256').update(bytes).digest('hex') !== pin.receiptSha256) throw Error('receipt digest');
  const r = JSON.parse(bytes.toString('utf8'));
  if (pin.role !== role || r.status !== 'collected' ||
      !['role', 'runId', 'buildId', 'source', 'hash', 'version'].every(k =>
        typeof pin[k] === 'string' && identifier.test(pin[k]) && pin[k] === r[k]) ||
      !digest.test(pin.hash) || pin.hash === setup || !/^[a-f0-9]{40}$/.test(pin.source) ||
      r.chrome.dpi !== pin.dpi) throw Error('identity');
  if (role === 'baseline' && (pin.source !== release || pin.setupSha256 !== setup ||
      !/^1\.199\.0(?:\.0)?$/.test(pin.version))) throw Error('release');
  checkWindow(r.chrome, role);
  if (!Array.isArray(r.rows) || r.rows.length !== cases.length) throw Error('matrix');
  return r.rows;
}

// One DPI pair. The controller supplies authenticated per-role metadata and
// settled handler-call observations bound to that run, not guest-provided paths.
export function judge(manifest, baselineBytes, candidateBytes) {
  const issues = [];
  const missing = [];
  const result = status => ({ status, releaseAllowed: false, issues, missing });
  try {
    const { baseline, candidate } = manifest;
    if (baseline.dpi !== candidate.dpi || ['runId', 'hash', 'source', 'buildId'].some(k => baseline[k] === candidate[k])) {
      throw Error('roles not isolated');
    }
    const base = decode('baseline', baseline, baselineBytes);
    const next = decode('candidate', candidate, candidateBytes);
    for (const [pin, rows] of [[baseline, base], [candidate, next]]) {
      const counts = Array.isArray(pin.counts) ? pin.counts : [];
      if (counts.length > cases.length) issues.push(`${pin.role}:extra-counts`);
      for (const [i, c] of cases.entries()) {
        const id = `${pin.role}:${i + 1}`;
        const row = rows[i];
        const allowed = c.key === 'N' ? ['new'] : c.key === 'L' ? ['focus'] : c.running ? ['guide', 'queue'] : ['send'];
        if (!sameCase(row, c) || !allowed.includes(row.outcome)) issues.push(`${id}:outcome`);
        const trace = counts[i];
        if (!sameCase(trace, c) || !Number.isSafeInteger(trace.calls) || trace.settled !== true) {
          missing.push(id);
        } else if (trace.calls !== 1 || trace.outcome !== row.outcome) issues.push(`${id}:calls`);
      }
    }
    for (const [i, row] of base.entries()) {
      if (row.outcome !== next[i].outcome) issues.push(`difference:${i + 1}`);
    }
  } catch {
    issues.push('invalid-receipt-or-manifest');
  }
  return result(issues.length ? 'failed' : missing.length ? 'inconclusive-count' : 'matched-not-live');
}
