// SPDX-License-Identifier: Apache-2.0
import { spawn } from "node:child_process";
import { mkdir, access, writeFile } from "node:fs/promises";
import { chromium, managedShell } from "./managed-headless.mjs";
import { allocateLoopbackPort, waitForAcceptanceDocument } from "./headless-acceptance-support.mjs";
const assert = (value, message) => { if (!value) throw new Error(message); };
const artifacts = "artifacts/m297/headless";
await mkdir(artifacts, { recursive: true });
const port = await allocateLoopbackPort(1453);
const server = spawn(process.execPath, ["node_modules/vite/bin/vite.js", "--port", String(port), "--strictPort"], { stdio: ["ignore", "pipe", "pipe"] });
console.log(`Vite PID=${server.pid}; artifacts=${artifacts}`);
server.stdout.pipe(process.stdout); server.stderr.pipe(process.stderr);
let browser;
try {
  const url = `http://127.0.0.1:${port}/release-urgency-acceptance.html`;
  await waitForAcceptanceDocument(server, url, "Release Urgency Acceptance");
  let executablePath = managedShell;
  if (!managedShell) for (const candidate of [process.env.CHROME_PATH, "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome", "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge", "/usr/bin/chromium"].filter(Boolean)) {
    try { await access(candidate); executablePath = candidate; break; } catch { /* next */ }
  }
  assert(executablePath, "Chromium required");
  browser = await chromium.launch({ executablePath, headless: true, args: ["--no-sandbox"] });
  const results = [];
  for (const theme of ["light", "dark"]) for (const width of [1366, 390]) {
    const page = await browser.newPage({ viewport: { width, height: 768 } });
    await page.goto(`${url}?theme=${theme}`);
    await page.getByRole("button", { name: /synthetic-model/ }).click();
    await page.getByRole("textbox", { name: "搜索模型" }).waitFor({ state: "visible" });
    assert(await page.evaluate(() => Reflect.get(window, "releaseUrgencyIPCUsed") === false), "model menu called release urgency IPC");
    assert(await page.getByText("发版紧急度", { exact: true }).count() === 0, "release urgency leaked into the model menu");
    assert(await page.getByRole("combobox", { name: "发版紧急度" }).count() === 0, "release urgency still selectable");
    assert(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), "horizontal overflow");
    await page.screenshot({ path: `${artifacts}/${theme}-${width}.png`, fullPage: true });
    results.push({ theme, width, releaseUrgencyVisible: false });
    await page.close();
  }
  await writeFile(`${artifacts}/receipt.json`, JSON.stringify({ status: "pass", environment: "real Chromium, production picker and synthetic IPC; installed app acceptance deferred to orchestrator", results }, null, 2));
  console.log("M297 real-browser acceptance PASS: no release urgency in the model menu (light/dark, desktop/narrow)");
} finally {
  await browser?.close(); server.kill("SIGTERM");
  await new Promise((resolve) => server.exitCode !== null ? resolve() : server.once("exit", resolve));
}
