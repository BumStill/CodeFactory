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

const identityFields = ['role', 'runId', 'buildId', 'source', 'hash', 'version'];

function decode(role, pin, bytes) {
  if (!Buffer.isBuffer(bytes) || bytes.length > 256 * 1024 ||
      createHash('sha256').update(bytes).digest('hex') !== pin.receiptSha256) throw Error('receipt digest');
  const r = JSON.parse(bytes.toString('utf8'));
  if (!r || r.status == null || r.chrome?.dpi == null || pin.dpi == null ||
      identityFields.some(k => pin[k] == null || r[k] == null) ||
      (role === 'baseline' && pin.setupSha256 == null)) return;
  if (pin.role !== role || r.status !== 'collected' ||
      !identityFields.every(k =>
        typeof pin[k] === 'string' && identifier.test(pin[k]) && pin[k] === r[k]) ||
      !digest.test(pin.hash) || pin.hash === setup || !/^[a-f0-9]{40}$/.test(pin.source) ||
      r.chrome.dpi !== pin.dpi) throw Error('identity');
  if (role === 'baseline' && (pin.source !== release || pin.setupSha256 !== setup ||
      !/^1\.199\.0(?:\.0)?$/.test(pin.version))) throw Error('release');
  if (['menu', 'system', 'minimize', 'maximize', 'close', 'caption'].some(k => r.chrome[k] == null)) return;
  checkWindow(r.chrome, role);
  if (r.rows == null) return [];
  if (!Array.isArray(r.rows) || r.rows.length > cases.length) throw Error('matrix');
  return r.rows;
}

// Controller-issued schedule and independent handler trace use the same
// monotonic clock. Sample numbers follow the fixed 12-case matrix (1..12).
// Neither source may come from the guest, UI events or database effects.
function boundCount(pin, i) {
  const { windows, counts } = pin;
  if (!Array.isArray(windows) || !Array.isArray(counts)) return;
  const w = windows[i], t = counts[i];
  if (!w || w.sampleId !== i + 1 || typeof w.windowId !== 'string' || !identifier.test(w.windowId) ||
      !Number.isSafeInteger(w.start) || w.start < 0 || !Number.isSafeInteger(w.end) || w.end <= w.start ||
      windows.some((other, j) => other && j !== i && (other.windowId === w.windowId ||
        (j < i ? other.end > w.start : other.start < w.end)))) return;
  if (!sameCase(t, cases[i]) || t.origin !== 'handler' || t.settled !== true ||
      t.role !== pin.role || t.runId !== pin.runId || t.dpi !== pin.dpi ||
      t.sampleId !== w.sampleId || t.windowId !== w.windowId || t.start !== w.start || t.end !== w.end ||
      !Number.isSafeInteger(t.calls) || !Array.isArray(t.ticks) || t.calls !== t.ticks.length) return;
  for (const tick of t.ticks) {
    if (!Number.isSafeInteger(tick) || tick < w.start || tick >= w.end) return;
  }
  return t;
}

const outcomes = ['new', 'focus', 'send', 'guide', 'queue'];

// One DPI pair. The controller supplies authenticated per-role metadata and
// settled handler-call observations bound to that run, not guest-provided paths.
export function judge(manifest, baselineBytes, candidateBytes) {
  const issues = [];
  const missing = [];
  const result = status => ({ status, releaseAllowed: false, issues, missing });
  try {
    const { baseline, candidate } = manifest ?? {};
    const verified = new Map();
    if (baseline && candidate && ((baseline.dpi != null && candidate.dpi != null && baseline.dpi !== candidate.dpi) ||
        ['runId', 'hash', 'source', 'buildId'].some(k => baseline[k] != null && baseline[k] === candidate[k]))) {
      throw Error('roles not isolated');
    }
    for (const [role, pin, bytes] of [['baseline', baseline, baselineBytes], ['candidate', candidate, candidateBytes]]) {
      if (!pin || !bytes || !pin.receiptSha256) {
        missing.push(`${role}:receipt`);
        continue;
      }
      const rows = decode(role, pin, bytes);
      if (!rows) {
        missing.push(`${role}:identity`);
        continue;
      }
      if (pin.counts?.length > cases.length || pin.windows?.length > cases.length) {
        issues.push(`${role}:extra-observations`);
      }
      for (const [i, c] of cases.entries()) {
        const id = `${role}:${i + 1}`;
        const row = rows[i];
        const trace = boundCount(pin, i);
        if (!trace) {
          missing.push(id);
          continue;
        }
        // A settled, independently observed zero or duplicate is decisive,
        // even if no outcome exists or a different sample lacks evidence.
        if (trace.calls !== 1) {
          issues.push(`${id}:calls`);
          continue;
        }
        if (!sameCase(row, c) || !outcomes.includes(row.outcome) || !outcomes.includes(trace.outcome)) {
          missing.push(id);
          continue;
        }
        const allowed = c.key === 'N' ? ['new'] : c.key === 'L' ? ['focus'] : c.running ? ['guide', 'queue'] : ['send'];
        if (!allowed.includes(trace.outcome) || trace.outcome !== row.outcome) {
          issues.push(`${id}:outcome`);
        } else if (role === 'baseline') {
          verified.set(i, trace.outcome);
        } else if (verified.has(i) && verified.get(i) !== trace.outcome) {
          issues.push(`difference:${i + 1}`);
        }
      }
    }
  } catch {
    issues.push('invalid-receipt-or-manifest');
  }
  return result(issues.length ? 'failed' : missing.length ? 'inconclusive-count' : 'matched-not-live');
}
