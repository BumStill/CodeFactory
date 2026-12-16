import { spawnSync } from 'node:child_process';

import fs from 'node:fs';
import path from 'node:path';

export function managedMac(guard, metadata, launch) {
  guard();
  try {
    const { root, shell, arch, version, locked } = metadata();
    if (!locked || version !== locked) throw Error('playwright-core differs from pnpm-lock.yaml');
    const bin = shellPath(fs.realpathSync(root), shell, arch);
    if (fs.realpathSync(bin) !== bin || !fs.statSync(bin).isFile()) throw Error(`invalid shell: ${bin}`);
    fs.accessSync(bin, fs.constants.X_OK);
    const header = Buffer.alloc(32);
    const fd = fs.openSync(bin, 'r');
    try { fs.readSync(fd, header, 0, header.length, 0); } finally { fs.closeSync(fd); }
    if (header.readUInt32LE() !== 0xfeedfacf || header.readUInt32LE(4) !== (arch === 'arm64' ? 0x100000c : 0x1000007) || header.readUInt32LE(12) !== 2) throw Error(`incompatible Mach-O: ${bin}`);
    return { managedShell: bin, chromium: {
      executablePath: () => bin,
      launch: options => launch(shellOptions(bin, options)),
    } };
  } catch (cause) {
    throw new Error(`Cannot use Chromium headless shell: ${cause.message}. Provision the locked Playwright shell for ${process.arch} on managed CI.`, { cause });
  }
}

export function shellPath(root, shell, arch) {
  if (!['arm64', 'x64'].includes(arch) || !/^\d+$/.test(shell?.revision) || Object.keys(shell.revisionOverrides ?? {}).some(k => k.startsWith('mac'))) throw Error('unsupported macOS shell revision or architecture');
  return path.join(root, `chromium_headless_shell-${shell.revision}`, `chrome-headless-shell-mac-${arch}`, 'chrome-headless-shell');
}

export function shellOptions(executablePath, options = {}) {
  return { executablePath, headless: true, chromiumSandbox: true,
    timeout: options.timeout || 30000,
    args: options.args?.filter(arg => ['--disable-gpu', '--no-proxy-server'].includes(arg)),
  };
}

export function requireUnrestricted(result) {
  if (result !== 0) throw new Error('Seatbelt restricted or unknown: browser launch blocked. Run acceptance on an unrestricted managed CI macOS runner with Python 3 and the locked Playwright shell.');
}

// Query the actual Node process, not a caller-controlled CI or sandbox flag.
// sandbox_check(pid, NULL, 0) tests sandbox membership, not one Mach right.
export function checkHost() {
  const probe = spawnSync('/usr/bin/python3', ['-I', '-S', '-c', `
import ctypes, os
check = ctypes.CDLL('/usr/lib/libsandbox.dylib').sandbox_check
pid = os.getppid()
if pid <= 1 or check(pid, None, 0) != 0 or check(os.getpid(), None, 0) != 0:
    raise SystemExit(1)
print('unrestricted')
`], { encoding: 'utf8', timeout: 3000, env: { PATH: '/usr/bin:/bin' } });
  requireUnrestricted(probe.stdout === 'unrestricted\n' ? probe.status : null);
}
