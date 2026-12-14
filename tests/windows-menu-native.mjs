// SPDX-License-Identifier: Apache-2.0
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { readFile } from 'node:fs/promises';
import { resolve } from 'node:path';

// Never create a driver session or launch an app. Use the foreground PID of
// the isolated production app already owned by the Windows acceptance runner.
function native(pid, key) {
  assert.equal(process.platform, 'win32', 'requires the interactive Windows runner');
  assert.match(String(pid), /^[1-9]\d*$/);
  const probe = fileURLToPath(new URL('./windows-menu-native.ps1', import.meta.url));
  const output = execFileSync('powershell.exe', ['-NoProfile', '-NonInteractive', '-File', probe,
    '-AppPid', String(pid), ...(key ? ['-Key', key] : [])],
  { windowsHide: true, encoding: 'utf8', timeout: 15000 });
  if (!key) return JSON.parse(output);
}

export function probeWindow(pid) { return native(pid); }

// Observe a runner-owned, isolated production WebView. Never infer delivery
// from the pressed key or the focus position. Count actual outcomes across
// the full observation window, including any late second action.
export function classify(c, { actions, focused, draft, settled }) {
  assert.equal(settled, true, 'observation window incomplete');
  assert.equal(actions.length, 1, 'lost or duplicate shortcut');
  if (c.key === 'L') assert.equal(focused, true, 'composer not focused');
  if (c.key === 'N') assert.equal(draft, true, 'new draft not opened');
  const [outcome] = actions;
  const allowed = c.key === 'N' ? ['new'] : c.key === 'L' ? ['focus'] : c.running ? ['queue', 'guide'] : ['send'];
  assert.ok(allowed.includes(outcome), 'unexpected shortcut action');
  return { outcome, count: actions.length };
}

// The runner owns the isolated project, active run and real delivery observer.
// Each prepare must reset the fixture; never retry a chord after a timeout.
export async function capture({ pid, role, prepare, observe, baseline }) {
  const report = { role, ...probeWindow(pid), rows: [] };
  checkWindow(report.chrome, role);
  if (role === 'candidate') {
    checkReceipt(baseline, 'baseline');
    assert.notEqual(report.hash, baseline.hash);
    assert.equal(report.chrome.dpi, baseline.chrome.dpi);
  } else assert.match(report.version, /^1\.199(?:\.\d+){0,2}$/);
  // Validate both receipts before sending a chord. A snapshot-only probe has no rows.
  assert.equal(typeof prepare, 'function', 'missing isolated real-session setup');
  assert.equal(typeof observe, 'function', 'missing delivery observer');
  for (const c of cases) {
    const state = await prepare(c);
    assert.equal(state.running, c.running);
    assert.equal(state.inside, c.inside);
    assert.equal(state.hasProject, true);
    assert.equal(state.production, true);
    native(pid, c.key);
    report.rows.push({ ...c, ...classify(c, await observe(c, state)) });
  }
  assert.deepEqual(probeWindow(pid), { hash: report.hash, version: report.version, chrome: report.chrome });
  checkReceipt(report, role);
  if (role === 'candidate') compare(baseline, report);
  return report;
}

export const cases = [false, true].flatMap(running => [false, true].flatMap(inside =>
  ['N', 'L', 'Enter'].map(key => ({ running, inside, key }))));

export function checkWindow(chrome, role) {
  assert.ok(['baseline', 'candidate'].includes(role));
  assert.equal(chrome.menu, role === 'baseline', 'unexpected HWND application menu');
  for (const key of ['system', 'minimize', 'maximize', 'close', 'caption']) {
    assert.equal(chrome[key], true, `missing native ${key}`);
  }
  assert.ok([96, 120, 144].includes(chrome.dpi), 'expected 100/125/150% DPI');
}

export function checkReceipt(report, role) {
  assert.equal(report.role, role);
  if (role === 'baseline') assert.match(report.version, /^1\.199(?:\.\d+){0,2}$/);
  assert.match(report.hash, /^[a-f0-9]{64}$/);
  checkWindow(report.chrome, role);
  assert.equal(report.rows.length, cases.length);
  for (const [i, { running, inside, key }] of cases.entries()) {
    const row = report.rows[i];
    assert.deepEqual([row.running, row.inside, row.key], [running, inside, key]);
    assert.equal(row.count, 1, `lost or duplicate action in case ${i}`);
    const allowed = key === 'N' ? ['new'] : key === 'L' ? ['focus'] : running ? ['queue', 'guide'] : ['send'];
    assert.ok(allowed.includes(row.outcome), `wrong outcome in case ${i}`);
  }
}

export function compare(base, candidate) {
  checkReceipt(base, 'baseline');
  checkReceipt(candidate, 'candidate');
  assert.notEqual(base.hash, candidate.hash, 'same binary');
  assert.equal(base.chrome.dpi, candidate.chrome.dpi, 'DPI mismatch');
  assert.deepEqual(candidate.rows, base.rows, 'shortcut behavior changed since v1.199');
}

// No session creation: inspect one already running M326 HWND or compare two saved runs.
if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const [mode, first, second] = process.argv.slice(2);
  if (mode === 'compare') {
    const load = async path => JSON.parse(await readFile(path, 'utf8'));
    compare(await load(first), await load(second));
    console.log('12 shortcut observations matched');
  } else {
    const window = probeWindow(first);
    checkWindow(window.chrome, mode);
    console.log(JSON.stringify({ role: mode, ...window }));
  }
}
