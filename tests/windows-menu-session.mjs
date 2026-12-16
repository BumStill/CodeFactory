// SPDX-License-Identifier: Apache-2.0
import assert from 'node:assert/strict';
import { createHash, randomUUID } from 'node:crypto';
import { execFileSync } from 'node:child_process';
import { readFile, writeFile, realpath } from 'node:fs/promises';
import path from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { DatabaseSync } from 'node:sqlite';
import { capture, probeWindow } from './windows-menu-native.mjs';
import { controlledTurn, verifySettled } from './windows-menu-flow.mjs';

// No baseline path, evidence or control-plane credentials in the candidate sandbox.
export function captureIdentity(env) {
  const role = env.CF033_ROLE;
  assert.ok(['baseline', 'candidate'].includes(role));
  assert.ok(!Object.keys(env).some(k => /^CF033_BASELINE|^CF033_(?:MANIFEST|COUNTS)|^(?:GH_TOKEN|GITHUB_TOKEN|ACTIONS_ID_TOKEN_REQUEST_TOKEN|ACTIONS_RUNTIME_TOKEN)$/i.test(k)), 'unexpected protected input');
  if (role === 'candidate') assert.ok(!Object.keys(env).some(k => /^CF033_V1199_/i.test(k)), 'baseline input in candidate');
  const { CF033_RUN_ID: runId, CF033_BUILD_ID: buildId, CF033_SOURCE_SHA: source } = env;
  for (const id of [runId, buildId]) assert.match(id, /^[a-zA-Z0-9_.-]{1,128}$/);
  assert.match(source, /^[a-f0-9]{40}$/);
  return { runId, buildId, source };
}

export const official = Object.freeze({
  name: 'CodeFactory_1.199.0_x64-setup.exe',
  sha256: 'f858c7afcfb164f2d668ac7691d67fc23d877dcd4fd023f67122f1cee99dc565',
  url: 'https://github.com/BumStill/CodeFactory/releases/download/v1.199.0/CodeFactory_1.199.0_x64-setup.exe',
});

export function verifyAsset(name, hash, appHash) {
  assert.equal(name, official.name);
  assert.equal(hash, official.sha256);
  assert.notEqual(appHash, hash, 'setup is not the installed application');
}

export function validateIdentity({ role, version, hash }, expected) {
  assert.ok(['baseline', 'candidate'].includes(role));
  assert.match(expected, /^[a-f0-9]{64}$/);
  assert.equal(hash, expected, 'unexpected executable');
  if (role === 'baseline') assert.match(version, /^1\.199\.0(?:\.0)?$/);
}

// The same local driver must inherit this dedicated acceptance profile. Never
// attach to an existing application or permit the driver's synthetic bundle.
export async function preflight({ application, endpoint, webviewUserDataFolder, evidenceDir }) {
  const env = process.env;
  const role = env.CF033_ROLE;
  assert.equal(process.platform, 'win32');
  assert.ok(process.connected && process.send, 'blocked-capability: CF033 requires a dedicated controller channel');
  assert.match(endpoint, /^http:\/\/127\.0\.0\.1:\d+$/);
  const identity = captureIdentity(env);
  assert.equal(application, env.CODEFACTORY_M326_REAL_APP);
  const exe = await realpath(application);
  const pinned = role === 'baseline' ? env.CF033_V1199_EXE : env.CF033_BUILD_EXE;
  assert.equal(exe, await realpath(pinned));
  assert.match(exe, /\.exe$/i);
  const hash = createHash('sha256').update(await readFile(exe)).digest('hex');
  assert.equal(hash, role === 'baseline' ? env.CF033_V1199_SHA256 : env.CF033_BUILD_SHA256);
  assert.doesNotMatch(exe, /setup\.exe$/i);
  assert.notEqual(hash, official.sha256);
  if (role === 'baseline') {
    const setup = await realpath(env.CF033_V1199_SETUP);
    verifyAsset(path.basename(setup), createHash('sha256').update(await readFile(setup)).digest('hex'), hash);
  }
  const root = await realpath(env.CODEFACTORY_ACCEPTANCE_HOME);
  assert.match(path.basename(root), /^cf033-[a-z0-9-]+$/i);
  const project = await realpath(env.CF033_PROJECT);
  for (const dir of [env.APPDATA, env.LOCALAPPDATA, webviewUserDataFolder, project, evidenceDir]) {
    const relative = path.relative(root, await realpath(dir));
    assert.ok(relative && !relative.startsWith('..') && !path.isAbsolute(relative), 'not an isolated CF033 directory');
  }
  assert.equal(findPid(), 0, 'test executable already running');
  assert.ok(env.CF033_MODEL && env.CF033_TEST_DB, 'missing isolated model or DB');
  const db = path.resolve(env.CF033_TEST_DB);
  const appData = await realpath(env.APPDATA);
  assert.ok(db.startsWith(appData + path.sep), 'DB must be inside isolated APPDATA');
  return { role, hash, project, evidenceDir, identity, db };
}

function findPid() {
  const ids = execFileSync('powershell.exe', ['-NoProfile', '-NonInteractive', '-Command',
    'Get-Process | Where-Object { $_.Path -eq $env:CODEFACTORY_M326_REAL_APP } | ForEach-Object { $_.Id }'],
  { windowsHide: true, encoding: 'utf8', timeout: 10000 }).trim();
  assert.match(ids, /^(?:[1-9]\d*)?$/, 'ambiguous test process');
  return Number(ids);
}

// This function is serialized for the production WebView. Observe actual IPC
// replies without replacing them or dispatching keyboard/menu events.
export async function installObserver() {
  const api = window.__TAURI_INTERNALS__;
  if (!api || window.__cf033 || document.querySelector('main[aria-label="M296 Windows real app GUI"]')) {
    throw new Error('expected fresh production WebView');
  }
  const descriptor = Object.getOwnPropertyDescriptor(api, 'invoke');
  const invoke = api.invoke.bind(api);
  const state = window.__cf033 = { sample: null, durableOnly: !!descriptor && !descriptor.writable && !descriptor.set };
  const handler = api.transformCallback(event => {
    if (state.sample) state.sample.menu.push(event.payload.action);
  });
  await invoke('plugin:event|listen', { event: 'menu:session', target: { kind: 'Any' }, handler });
  if (state.durableOnly) return true;
  const routes = { send_message: 'send', queue_interjection: 'guide', enqueue_queued_dispatch_message: 'queue' };
  const watch = (cmd, args, options) => {
    const sample = state.sample;
    const route = routes[cmd];
    const result = invoke(cmd, args, options);
    if (sample && route) {
      sample.pending++;
      if (args?.sessionId !== sample.id || (route === 'guide' ? args.message : args.content) !== sample.text) sample.failed++;
      result.then(reply => {
        if (route === 'guide' && reply !== true) sample.failed++;
        if (route === 'queue' && (!reply?.id || reply.sessionId !== sample.id || reply.content !== sample.text || reply.status === 'failed')) sample.failed++;
        sample.accepted.push(route);
        sample.pending--;
      }, () => { sample.failed++; sample.pending--; });
    }
    return result;
  };
  api.invoke = watch;
  if (api.invoke !== watch) throw new Error('IPC observation unavailable');
  return true;
}

// Serialized by WebDriver. Read the UI and backend, never synthesize keys.
export async function readEffects() {
  const sample = window.__cf033.sample;
  const running = await window.__TAURI_INTERNALS__.invoke('is_chat_running', { sessionId: sample.id });
  const box = document.querySelector('textarea');
  const users = [...document.querySelectorAll('[data-message-role="user"]')]
    .filter(el => el.innerText.includes(sample.text)).length;
  return { running, users, cleared: box?.value === '', focused: !!box && box === document.activeElement,
    draft: !!document.querySelector('[data-draft-row][aria-current="page"]'),
    menu: sample.menu, pending: sample.pending, failed: sample.failed, accepted: sample.accepted };
}

// Fresh profiles create this table lazily through normal steering. Never
// initialize it from the verifier or treat an absent table as an admission.
export function warmupRow(db, { id, text }) {
  if (!db.prepare("SELECT 1 FROM sqlite_master WHERE type='table' AND name='pending_steer_messages'").get()) return null;
  return db.prepare('SELECT id FROM pending_steer_messages WHERE session_id=? AND content=?').get(id, text) ?? null;
}

// One read transaction per poll. No migrations, writes, or user message export.
export function admissions(db, { id, text }, running) {
  const rows = db.prepare(`SELECT 'send' AS route, 'sent' AS status FROM messages
    WHERE session_id=? AND role='user' AND content=?
    UNION ALL SELECT 'queue', status FROM queued_dispatch_messages WHERE session_id=? AND content=?
    UNION ALL SELECT 'guide', status FROM pending_steer_messages WHERE session_id=? AND content=?`)
    .all(id, text, id, text, id, text);
  const sends = rows.filter(r => r.route === 'send');
  const intents = rows.filter(r => r.route !== 'send');
  assert.ok(sends.length <= 1 && intents.length <= 1, 'duplicate persisted submission');
  assert.ok(!intents.some(r => !['queued', 'pending', 'delivering', 'delivered'].includes(r.status)), 'failed admission');
  if (!running) assert.equal(intents.length, 0, 'idle submission was deferred');
  if (running && sends.length && intents.length) {
    assert.equal(intents[0].status, 'delivered', 'unexpected simultaneous send and deferred admission');
  }
  return (intents.length ? intents : sends).map(r => r.route);
}

export function outcome(c, s) {
  assert.equal(s.failed, 0, 'rejected submission');
  assert.equal(s.pending, 0, 'incomplete observation');
  assert.ok(s.menu.length <= 1, 'duplicate menu event');
  const action = { N: 'session.new', L: 'session.focus-input', Enter: 'session.send' }[c.key];
  if (s.menu.length) assert.equal(s.menu[0], action);
  const effects = s.durableOnly ? s.persisted : s.accepted;
  let actions;
  if (c.key === 'Enter') {
    assert.equal(s.cleared, true);
    assert.equal(effects.length, 1, 'missing or duplicate submission');
    assert.ok(c.running ? ['guide', 'queue'].includes(effects[0]) : effects[0] === 'send');
    assert.ok(c.running ? s.users <= 1 : s.users === 1);
    actions = effects;
  } else {
    assert.deepEqual(s.menu, [action]);
    assert.deepEqual(effects, []);
    assert.equal(s.users, 0);
    if (c.key === 'L') assert.equal(s.focused, true);
    else assert.equal(s.draft, true);
    actions = [c.key === 'N' ? 'new' : 'focus'];
  }
  return { actions, focused: s.focused, draft: s.draft, settled: true };
}

async function until(label, fn, timeout = 15000) {
  const end = Date.now() + timeout;
  do {
    const value = await fn();
    if (value) return value;
    await sleep(150);
  } while (Date.now() < end);
  throw new Error(`CF033 timeout: ${label}`);
}

// Use the M326 session already owned by the runner. One dedicated real
// session per chord, created through the application's normal command, then
// opened through the production sidebar after a refresh.
export async function runMenuSession(config, { execute, command, screenshot }) {
  const { role, project, evidenceDir, hash } = config;
  const modelId = process.env.CF033_MODEL;
  assert.ok(modelId, 'missing isolated test model');
  const pid = await until('test PID', findPid);
  const identity = probeWindow(pid);
  validateIdentity({ role, ...identity }, hash);
  const name = `cf033-${role}-${config.identity.runId}-${identity.chrome.dpi}`;
  const log = [];
  const ready = () => until('production sidebar', () => execute(`return !!window.__TAURI_INTERNALS__ &&
    !document.querySelector('main[aria-label="M296 Windows real app GUI"]') &&
    !!document.querySelector('button[aria-label="新建会话"]')`));
  const ipc = (cmd, args = {}) => execute('return window.__TAURI_INTERNALS__.invoke(arguments[0], arguments[1])', [cmd, args]);
  const element = async selector => {
    const result = await command('/element', { using: 'css selector', value: selector });
    const id = result['element-6066-11e4-a52e-4f735466cecf'];
    assert.ok(id);
    return `/element/${encodeURIComponent(id)}`;
  };
  const click = async selector => command(`${await element(selector)}/click`, {});
  const type = async text => command(`${await element('textarea')}/value`, { text, value: [...text] });
  await ready();
  assert.equal(await execute(`return (${installObserver})()`), true);
  assert.deepEqual(await ipc('list_sessions'), [], 'non-empty application profile');
  assert.equal(await realpath(config.db), config.db, 'unexpected database redirection');
  const db = new DatabaseSync(config.db, { readOnly: true });
  const turn = controlledTurn({ role, runId: config.identity.runId });
  const running = id => ipc('is_chat_running', { sessionId: id });
  const delivery = ({ id, text }) => db.prepare(`SELECT id,status FROM pending_steer_messages WHERE session_id=? AND content=?
    UNION ALL SELECT id,status FROM queued_dispatch_messages WHERE session_id=? AND content=?`).get(id, text, id, text);
  const settle = async (state, initial) => {
    await turn.release();
    await until('original session and delivery settled', async () => {
      const row = delivery(state);
      assert.equal(row?.id, initial?.id, 'delivery identity changed');
      if (row && row.status !== 'delivered') {
        assert.ok(['pending','queued','delivering'].includes(row.status), 'delivery failed');
        return false;
      }
      return (await running(state.id)) === false;
    }, 120000);
  };
  const openSession = async () => {
    const session = await ipc('create_session', { cwd: project, title: 'CF033', modelId });
    assert.match(session.id, /^[a-f0-9-]{36}$/i);
    assert.equal(session.cwd, project);
    const selector = `button[aria-label^="打开会话 "][aria-label*="(${session.id.slice(0, 8)},"]`;
    await command('/refresh', {});
    await ready();
    await until('fixture row', () => execute('return document.querySelectorAll(arguments[0]).length === 1', [selector]));
    await click(selector);
    await until('active session', () => execute(`return document.querySelector(arguments[0])?.ariaCurrent === 'page' &&
      document.querySelector('textarea')?.value === ''`, [selector]));
    assert.equal(await execute(`return (${installObserver})()`), true);
    assert.equal(db.prepare('SELECT cwd FROM sessions WHERE id=?').get(session.id)?.cwd, project, 'wrong database');
    return { id: session.id, selector, text: `CF033-${randomUUID()} reply OK only. No tools.` };
  };
  const hold = async (state, sampleId) => {
    await turn.hold(sampleId, async marker => {
      await type(`${marker} No tools. Reply OK.`);
      await click('button[aria-label="发送"]');
    });
    await until('active backend turn', async () => await running(state.id) &&
      await execute(`return !!document.querySelector('button[aria-label="停止后续生成"]')`));
  };
  const warmup = async () => {
    const state = await openSession();
    await hold(state, 'warmup');
    // Ordinary WebDriver Enter on the real composer, not a scored Ctrl chord.
    await type(state.text + '\uE007');
    const row = await until('blocked-schema: normal steering admission', async () => {
      assert.equal(await running(state.id), true, 'warmup stream ended early');
      return warmupRow(db, state);
    });
    await ipc('list_queued_dispatch_messages', { sessionId: state.id });
    assert.deepEqual(admissions(db, state, true), ['guide']);
    await settle(state, row);
    assert.deepEqual(admissions(db, state, true), ['guide']);
  };
  const prepare = async c => {
    const session = await openSession();
    const { text, selector } = session;
    if (c.running) await hold(session, log.length + 1);
    assert.deepEqual(admissions(db, session, c.running), []);
    await type(text);
    // Focusing a non-editable button must not activate it. Do not fake keydown.
    if (!c.inside) await execute(`document.querySelector('button[aria-label="新建会话"]').focus()`);
    const state = await execute(`const [id,text,selector] = arguments;
      const box = document.querySelector('textarea');
      if (!document.hasFocus() || !box || box.value !== text || box.disabled ||
          ![box,document.querySelector('button[aria-label="新建会话"]')].includes(document.activeElement) ||
          document.querySelector(selector)?.ariaCurrent !== 'page') throw Error('wrong input target');
      window.__cf033.sample = { id, text, accepted: [], menu: [], failed: 0, pending: 0 };
      return { inside: document.activeElement === box, production: !!window.__cf033, durableOnly: window.__cf033.durableOnly,
        hasProject: !!document.querySelector(selector) }`,
    [session.id, text, selector]);
    state.running = await running(session.id);
    return { ...state, id: session.id, text };
  };
  const observe = async (c, state) => {
    const read = async () => {
      const s = await execute(`return (${readEffects})()`);
      s.persisted = admissions(db, state, c.running);
      s.durableOnly = state.durableOnly;
      return s;
    };
    const first = await until('shortcut receipt', async () => {
      const s = await read();
      return (s.failed || (c.key === 'Enter' ? (s.durableOnly ? s.persisted : s.accepted).length && s.cleared : s.menu.length && (c.key === 'N' ? s.draft : s.focused))) && s;
    });
    if (c.running && !first.running) throw new Error('turn ended before observation');
    const sample = await read();
    if (c.running) assert.equal(sample.running, true, 'lost controlled stream');
    if (!sample.durableOnly) assert.deepEqual(sample.accepted, sample.persisted, 'IPC and durable receipts disagree');
    const result = outcome(c, sample);
    const initial = delivery(state);
    await settle(state, initial);
    const after = await read();
    const final = delivery(state);
    log.push({ ...c, before: { running: state.running, inside: state.inside }, first, sample, after, deliveryStatus: final?.status });
    await writeFile(path.join(evidenceDir, `${name}-observations.json`), JSON.stringify(log, null, 2));
    assert.equal(final?.id, initial?.id, 'delivery changed after settlement');
    verifySettled(sample, after, final?.status);
    await screenshot(`${name}-${log.length}-${c.key}`);
    await execute('window.__cf033.sample = null');
    return result;
  };
  let report;
  try {
    await warmup();
    report = await capture({ pid, role, prepare, observe });
  } finally {
    try { await turn.release(); } finally { db.close(); }
  }
  validateIdentity(report, hash);
  Object.assign(report, config.identity, { status: 'collected', countStatus: 'inconclusive-count', observations: log });
  await writeFile(path.join(evidenceDir, `${name}.json`), JSON.stringify(report, null, 2), { flag: 'wx' });
  return { case: 'cf033-windows-native-menu', ...report };
}

export function render(report, baseline) {
  return [`# CF-DOT-033 · ${report.role} · ${report.chrome.dpi} DPI`,
    `EXE ${report.version} / ${report.hash}`, `窗口：${JSON.stringify(report.chrome)}`,
    '|状态|焦点|按键|v1.199.0|本次|次数|', '|---|---|---|---|---|---|',
    ...report.rows.map((r, i) => `|${r.running ? '运行' : '空闲'}|${r.inside ? '内' : '外'}|Ctrl+${r.key}|${baseline?.rows[i]?.outcome ?? '—'}|${r.outcome}|${r.count}|`), ''].join('\n');
}
