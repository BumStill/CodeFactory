import fs from 'node:fs';
import path from 'node:path';
import os from 'node:os';
import { createRequire } from 'node:module';
import { checkHost, managedMac } from './headless-policy.mjs';

const require = createRequire(import.meta.url);
function metadata() {
  const pkg = require.resolve('playwright-core/package.json');
  const lock = fs.readFileSync(new URL('../pnpm-lock.yaml', import.meta.url), 'utf8');
  const locked = lock.match(/^      playwright-core:\s*\n +specifier: .*\r?\n +version: ([\d.]+)$/m)?.[1];
  const { browsers } = require(path.join(path.dirname(pkg), 'browsers.json'));
  const shell = browsers.find(b => b.name === 'chromium-headless-shell');
  const cache = process.env.PLAYWRIGHT_BROWSERS_PATH;
  const root = cache === '0' ? path.join(path.dirname(pkg), '.local-browsers') : cache || path.join(os.homedir(), 'Library/Caches/ms-playwright');
  return { root, shell, arch: process.arch, version: require(pkg).version, locked };
}

// Guard before server setup or browser resolution. Playwright owns the temporary profile.
export const { managedShell, chromium } = process.platform === 'darwin'
  ? managedMac(checkHost, metadata, options => require('playwright-core').chromium.launch(options))
  : { chromium: require('playwright-core').chromium };
