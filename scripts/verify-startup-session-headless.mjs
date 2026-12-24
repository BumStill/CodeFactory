#!/usr/bin/env node
// SPDX-License-Identifier: Apache-2.0
// Real-browser gate for opening the latest persisted session on startup.

import { spawn, spawnSync } from "node:child_process";
import { access, mkdir, rm } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";
import { chromium, managedShell } from "./managed-headless.mjs";
import { gotoScenario } from "./headless-acceptance-support.mjs";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const viteCli = path.join(root, "node_modules", "vite", "bin", "vite.js");
const port = Number(process.env.CODEFACTORY_STARTUP_SESSION_PORT ?? 1451);
const baseUrl = `http://127.0.0.1:${port}/startup-session-acceptance.html`;
const artifactDir = process.env.CODEFACTORY_STARTUP_SESSION_ARTIFACT_DIR ?? path.join(process.env.RUNNER_TEMP ?? os.tmpdir(), "codefactory-startup-session-headless");

function assert(condition, message) { if (!condition) throw new Error(message); }
async function firstBrowser() {
  if (managedShell) return managedShell;
  const candidates = process.platform === "darwin"
    ? ["/Applications/Google Chrome.app/Contents/MacOS/Google Chrome", "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge", "/Applications/Chromium.app/Contents/MacOS/Chromium"]
    : process.platform === "win32"
      ? [path.join(process.env["PROGRAMFILES(X86)"] ?? "C:\\Program Files (x86)", "Microsoft/Edge/Application/msedge.exe"), path.join(process.env.PROGRAMFILES ?? "C:\\Program Files", "Google/Chrome/Application/chrome.exe")]
      : ["/usr/bin/google-chrome", "/usr/bin/chromium", "/usr/bin/chromium-browser"];
  for (const candidate of candidates) { try { await access(candidate); return candidate; } catch {} }
  throw new Error(`No system Chrome/Edge found. Tried: ${candidates.join(", ")}`);
}
async function waitForServer(child) {
  const deadline = Date.now() + 30_000;
  while (Date.now() < deadline) {
    if (child.exitCode != null || child.signalCode != null) throw new Error("Vite exited early");
    try { if ((await fetch(baseUrl)).ok) return; } catch {}
    await new Promise((resolve) => setTimeout(resolve, 250));
  }
  throw new Error(`Timed out waiting for ${baseUrl}`);
}
async function stopServer(child) {
  if (!child || child.exitCode != null || child.signalCode != null) return;
  if (process.platform === "win32") spawnSync("taskkill", ["/pid", String(child.pid), "/t", "/f"], { stdio: "ignore" });
  else { try { process.kill(-child.pid, "SIGTERM"); } catch { child.kill("SIGTERM"); } }
}
async function main() {
  await rm(artifactDir, { recursive: true, force: true });
  await mkdir(artifactDir, { recursive: true });
  const vite = spawn(process.execPath, [viteCli, "--host", "127.0.0.1", "--port", String(port), "--strictPort"], {
    cwd: root,
    detached: process.platform !== "win32",
    stdio: ["ignore", "pipe", "pipe"],
    env: { ...process.env, BROWSER: "none" },
  });
  let viteLog = "";
  vite.stdout.on("data", (chunk) => { viteLog += chunk.toString(); });
  vite.stderr.on("data", (chunk) => { viteLog += chunk.toString(); });
  console.log(JSON.stringify({ service_pid: vite.pid, log: path.join(artifactDir, "vite.log"), url: baseUrl }));
  let browser;
  try {
    await waitForServer(vite);
    browser = await chromium.launch({ executablePath: await firstBrowser(), headless: true, args: ["--disable-gpu", "--no-sandbox"] });
    const page = await browser.newPage({ viewport: { width: 1280, height: 720 } });

    const probe = page.getByLabel("Startup session probe");
    await gotoScenario(page, `${baseUrl}?scenario=with-history`, {
      landmark: probe,
      label: "startup session probe (with-history)",
    });
    await page.waitForFunction(() => document.querySelector('[aria-label="Startup session probe"]')?.getAttribute('data-open-session') === 'latest-session');
    assert(await probe.getAttribute("data-active-title") === "现在查看未完成项，准备继续开发", "startup should open the latest persisted session title");
    assert(await probe.getAttribute("data-draft") === "false", "startup with history should not show a draft");
    assert((await page.getByText("现在查看未完成项，准备继续开发", { exact: true }).count()) > 0, "latest session title should be visible");
    await page.screenshot({ path: path.join(artifactDir, "with-history.png"), fullPage: true });

    const historyProbe = page.getByLabel("Startup session probe");
    await gotoScenario(page, `${baseUrl}?scenario=history-continue`, {
      landmark: historyProbe,
      label: "startup session probe (history-continue)",
    });
    await page.waitForFunction(() => document.querySelector('[aria-label="Startup session probe"]')?.getAttribute('data-open-session') === 'latest-session');
    await page.getByRole("button", { name: "打开会话 你好" }).click();
    await page.waitForFunction(() => document.querySelector('[aria-label="Startup session probe"]')?.getAttribute('data-open-session') === 'older-session');
    const composer = page.getByPlaceholder("输入消息，或拖入文件");
    await composer.fill("继续");
    await page.getByRole("button", { name: "发送" }).click();
    await page.waitForFunction(() => document.querySelector('[aria-label="Startup session probe"]')?.getAttribute('data-streaming') === 'true');
    const admissions = await page.evaluate(() => window.__HISTORY_CONTINUE_ADMISSIONS__ ?? []);
    assert(admissions.length === 1, `historical continue must admit exactly once: ${JSON.stringify(admissions)}`);
    assert(admissions[0]?.sessionId === "older-session", `continue targeted the wrong session: ${JSON.stringify(admissions)}`);
    assert(admissions[0]?.objectiveId === "objective-history-open", `continue did not preserve the unique open objective: ${JSON.stringify(admissions)}`);
    assert(admissions[0]?.content === "继续", `continue content drifted: ${JSON.stringify(admissions)}`);
    assert(typeof admissions[0]?.rootTurnId === "string" && admissions[0].rootTurnId.length > 0, "continue did not allocate an exact root turn id");
    await page.getByRole("button", { name: "停止后续生成" }).waitFor({ state: "visible", timeout: 5000 });
    await page.getByTestId("inline-turn-status").filter({ hasText: "正在想下一步…" }).waitFor({ state: "visible", timeout: 5000 });
    assert((await page.getByText("继续", { exact: true }).count()) > 0, "optimistic historical user turn is not visible");
    await page.screenshot({ path: path.join(artifactDir, "history-continue.png"), fullPage: true });

    const emptyProbe = page.getByLabel("Startup session probe");
    await gotoScenario(page, `${baseUrl}?scenario=empty`, {
      landmark: emptyProbe,
      label: "startup session probe (empty)",
    });
    await page.waitForFunction(() => document.querySelector('[aria-label="Startup session probe"]')?.getAttribute('data-draft') === 'true');
    assert(await emptyProbe.getAttribute("data-open-session") !== "none", "empty startup should still open a draft conversation");
    assert((await page.getByText("新会话", { exact: true }).count()) > 0, "empty startup should visibly show new conversation draft");
    await page.screenshot({ path: path.join(artifactDir, "empty.png"), fullPage: true });

    await page.setViewportSize({ width: 944, height: 644 });
    await gotoScenario(page, `${baseUrl}?scenario=empty&firstRun`, {
      landmark: emptyProbe,
      label: "startup session probe (first run)",
    });
    const wizard = page.getByTestId("onboarding-wizard");
    const composerShell = page.getByTestId("workspace-composer-shell");
    await wizard.waitFor();
    await composerShell.waitFor();
    for (const [width, height] of [[944, 644], [800, 600], [390, 700]]) {
      await page.setViewportSize({ width, height });
      const done = wizard.getByRole("button", { name: "完成", exact: true });
      await done.scrollIntoViewIfNeeded();
      const [panel, input, finish] = await Promise.all([wizard.boundingBox(), composerShell.boundingBox(), done.boundingBox()]);
      assert(panel && input && finish &&
        panel.y >= 0 && panel.x >= 0 && panel.x + panel.width <= width &&
        panel.y + panel.height <= input.y && finish.y >= panel.y &&
        finish.y + finish.height <= panel.y + panel.height,
        `first-run controls overlap composer or are clipped at ${width}: ${JSON.stringify({ panel, input, finish })}`);
      await page.screenshot({ path: path.join(artifactDir, `first-run-${width}.png`) });
    }
    await wizard.getByRole("button", { name: "完成", exact: true }).click();
    await wizard.waitFor({ state: "detached" });
    await composerShell.locator("textarea").fill("合成草稿");
    assert(await composerShell.locator("textarea").inputValue() === "合成草稿", "first-run completion lost composer");

    console.log(JSON.stringify({
      status: "pass",
      artifactDir,
      checks: {
        withHistoryOpensLatest: true,
        historicalSessionSelectable: true,
        historicalContinueAdmittedExactlyOnce: true,
        historicalContinuePreservedOpenObjective: true,
        historicalContinueProjectedImmediately: true,
        emptyHistoryOpensDraft: true,
        firstRunPreservesComposer: true,
      },
    }, null, 2));
  } finally {
    if (browser) await browser.close();
    await stopServer(vite);
    await import("node:fs/promises").then(({ writeFile }) => writeFile(path.join(artifactDir, "vite.log"), viteLog));
    if (viteLog.trim()) console.error(viteLog.trim().split("\n").slice(-20).join("\n"));
  }
}
main().catch((error) => { console.error(`startup session headless acceptance failed: ${error.stack ?? error}`); process.exit(1); });
