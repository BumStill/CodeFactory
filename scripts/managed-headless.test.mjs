import test from 'node:test';
import assert from 'node:assert/strict';
import { readdirSync, readFileSync } from 'node:fs';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
const dir = new URL('./', import.meta.url);
test('unknown or restricted Seatbelt result refuses before resolving a browser', () => {
  for (const result of [undefined, 1, -1, null]) {
    const child = spawnSync(process.execPath, ['--input-type=module', '-e', `import { requireUnrestricted } from './headless-policy.mjs'; requireUnrestricted(${result});`], {
      cwd: fileURLToPath(dir), encoding: 'utf8', timeout: 5000,
      env: { CI: 'true', CODEFACTORY_CHROME: '/fake', CHROME_PATH: '/fake', PLAYWRIGHT_BROWSERS_PATH: '/fake' },
    });
    assert.equal(child.status, 1);
    assert.match(child.stderr, /Seatbelt.*managed CI/);
  }
});
import { mkdtempSync, mkdirSync, writeFileSync, rmSync, realpathSync } from 'node:fs';
import path from 'node:path';
import { tmpdir } from 'node:os';
import { runInNewContext } from 'node:vm';
import * as policy from './headless-policy.mjs';

for (const arch of ['arm64', 'x64']) test(`managed selector and four real launch expressions (${arch})`, async t => {
  const root = realpathSync(mkdtempSync(path.join(tmpdir(), 'cf-selector-')));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const calls = [];
  const spec = { root, arch, version: '9.1.2', locked: '9.1.2', shell: { revision: '817' } };
  const make = (result, config = spec) => policy.managedMac(() => policy.requireUnrestricted(result), () => config, opts => calls.push(opts));
  const bin = path.join(root, 'chromium_headless_shell-817', `chrome-headless-shell-mac-${arch}`, 'chrome-headless-shell');
  mkdirSync(path.dirname(bin), { recursive: true });
  assert.throws(() => make(0), /ENOENT/);
  const header = Buffer.alloc(32);
  header.writeUInt32LE(0xfeedfacf);
  header.writeUInt32LE(arch === 'arm64' ? 0x100000c : 0x1000007, 4);
  header.writeUInt32LE(2, 12);
  writeFileSync(bin, header, { mode: 0o700 });
  assert.throws(() => make(0, { ...spec, version: '9.1.3' }), /lock/);
  assert.throws(() => make(0, { ...spec, shell: { revision: '818' } }), /ENOENT/);
  for (const status of [1, null, -1]) assert.throws(() => make(status).chromium.launch(), /Seatbelt/);
  assert.equal(calls.length, 0);
  const managed = make(0);
  const gui = '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome';
  for (const name of ['draft-project-picker', 'sidebar-expansion', 'startup-session', 'evolution-workbench']) {
    const src = readFileSync(new URL(`verify-${name}-headless.mjs`, dir), 'utf8');
    const selectors = src.match(/(?:async )?function (?:firstBrowser|browserCandidates|firstExecutable)\(\) \{[\s\S]*?\n\}/g);
    const launch = src.match(/await chromium\.launch\([\s\S]*?\);/)[0];
    const context = { ...managed, process: { platform: 'darwin', env: { CODEFACTORY_HEADLESS_BROWSER: gui, CODEFACTORY_CHROME: gui } }, access: async p => assert.equal(p, bin) };
    await runInNewContext(`(async () => { ${selectors.join('\n')}\n const executablePath = ${name === 'evolution-workbench' ? 'await firstExecutable()' : 'undefined'}; ${launch} })()`, context);
    assert.equal(calls.at(-1).executablePath, bin);
  }
  managed.chromium.launch({ executablePath: gui, channel: 'chrome', args: ['--no-sandbox', '--user-data-dir=/real'] });
  assert.equal(calls.length, 5);
  for (const opts of calls) {
    assert.equal(opts.executablePath, bin);
    assert.equal(opts.chromiumSandbox, true);
    assert.equal(opts.headless, true);
    assert.equal(opts.channel, undefined);
    assert.ok(opts.timeout > 0);
    assert.doesNotMatch(JSON.stringify(opts), /no-sandbox|user-data-dir|Applications/);
  }
  header.writeUInt32LE(0, 4);
  writeFileSync(bin, header);
  assert.throws(() => make(0), /Mach-O/);
  assert.equal(calls.length, 5);
});

test('all Playwright acceptance scripts use managed launch', () => {
  const entries = readdirSync(dir).filter(name => /^verify-.*\.mjs$/.test(name));
  const missing = entries.filter(name => {
    const src = readFileSync(new URL(name, dir), 'utf8');
    return (/playwright-core|chromium\.launch/.test(src) || /^verify-(draft-project-picker|sidebar-expansion|startup-session|evolution-workbench)-headless.mjs$/.test(name)) && !src.includes('./managed-headless.mjs');
  });
  assert.deepEqual(missing, []);
});
