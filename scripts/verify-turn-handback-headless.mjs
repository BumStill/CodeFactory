#!/usr/bin/env node
// SPDX-License-Identifier: Apache-2.0
// Real-browser gate for terminal convergence: once technical recovery is parked
// as a system-owned incident the progress banner must be gone from the layout,
// no internal reason code may reach the screen, and no user-input CTA may be
// fabricated. A genuinely running turn must keep its banner.

import { spawn, spawnSync } from "node:child_process";
import { access, mkdir, rm } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";
import { chromium, managedShell } from "./managed-headless.mjs";
import { gotoScenario } from "./headless-acceptance-support.mjs";
import { captureScreenshot } from "../src/acceptance/captureScreenshot.mjs";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const viteCli = path.join(root, "node_modules", "vite", "bin", "vite.js");
const port = Number(process.env.CODEFACTORY_TURN_HANDBACK_PORT ?? 1452);
const baseUrl = `http://127.0.0.1:${port}/turn-handback-acceptance.html`;
const artifactDir = process.env.CODEFACTORY_TURN_HANDBACK_ARTIFACT_DIR
  ?? path.join(process.env.RUNNER_TEMP ?? os.tmpdir(), "codefactory-turn-handback-headless");

function assert(condition, message) {
  if (!condition) throw new Error(message);
}

async function firstBrowser() {
  if (managedShell) return managedShell;
  const candidates = process.platform === "darwin"
    ? [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
      ]
    : process.platform === "win32"
      ? [
          path.join(process.env["PROGRAMFILES(X86)"] ?? "C:\\Program Files (x86)", "Microsoft/Edge/Application/msedge.exe"),
          path.join(process.env.PROGRAMFILES ?? "C:\\Program Files", "Google/Chrome/Application/chrome.exe"),
        ]
      : ["/usr/bin/google-chrome", "/usr/bin/chromium", "/usr/bin/chromium-browser"];
  for (const candidate of candidates) {
    try {
      await access(candidate);
      return candidate;
    } catch {
      // Try the next installed browser without downloading one.
    }
  }
  throw new Error(`No system Chrome/Edge found. Tried: ${candidates.join(", ")}`);
}

async function waitForServer(child) {
  const deadline = Date.now() + 30_000;
  while (Date.now() < deadline) {
    if (child.exitCode != null || child.signalCode != null) throw new Error("Vite exited early");
    try {
      if ((await fetch(baseUrl)).ok) return;
    } catch {
      // Startup race.
    }
    await new Promise((resolve) => setTimeout(resolve, 250));
  }
  throw new Error(`Timed out waiting for ${baseUrl}`);
}

async function stopServer(child) {
  if (!child || child.exitCode != null || child.signalCode != null) return;
  if (process.platform === "win32") {
    spawnSync("taskkill", ["/pid", String(child.pid), "/t", "/f"], { stdio: "ignore" });
  } else {
    try { process.kill(-child.pid, "SIGTERM"); } catch { child.kill("SIGTERM"); }
  }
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

  let browser;
  try {
    await waitForServer(vite);
    const executablePath = await firstBrowser();
    browser = await chromium.launch({ executablePath, headless: true, args: ["--disable-gpu", "--no-sandbox"] });
    const page = await browser.newPage({ viewport: { width: 1280, height: 720 } });
    await gotoScenario(page, baseUrl, {
      landmark: page.getByRole("main", { name: "Turn terminal convergence acceptance" }),
      label: "turn terminal convergence acceptance shell",
    });

    const incident = page.getByRole("region", { name: "System-owned incident" });
    const running = page.getByRole("region", { name: "Still running" });
    await incident.waitFor();
    await running.waitFor();

    assert(
      (await incident.getByTestId("turn-progress").count()) === 0
        && (await incident.getByTestId("turn-activity-progress").count()) === 0,
      "a parked system incident must not keep a progress banner on screen",
    );
    assert(
      (await incident.getByText(/下一步 · /).count()) === 0,
      "a parked system incident must not advertise an executing next step",
    );
    assert(
      (await incident.getByText(/预计还需/).count()) === 0,
      "a parked system incident must not quote a remaining time",
    );
    assert(
      !(await incident.textContent() ?? "").includes("technical_recovery_exhausted"),
      "the internal reason code must never reach the screen",
    );
    assert(
      (await incident.getByRole("button", { name: "发送" }).count()) === 1
        && (await incident.getByRole("button", { name: "停止后续生成" }).count()) === 0,
      "a settled incident must restore the composer to Send instead of Stop",
    );
    assert(
      (await incident.getByLabel("已阻断").count()) === 2
        && !(await incident.textContent() ?? "").includes("等待远端"),
      "every waiting/running tool across steer segments must remain visible as blocked without a live clock",
    );
    const incidentText = await incident.textContent() ?? "";
    assert(
      incidentText.includes("已登记为系统故障")
        && incidentText.includes("你不需要补充输入")
        && !incidentText.includes("请提供")
        && !incidentText.includes("请继续"),
      `technical exhaustion must explain system ownership without fabricating a user-input gate; rendered=${JSON.stringify(incidentText)}`,
    );

    const runningBanner = running.getByTestId("turn-progress");
    await runningBanner.waitFor({ timeout: 10_000 });
    assert(
      await runningBanner.isVisible(),
      "a turn that is genuinely running must keep its progress banner",
    );
    assert(
      await runningBanner.getByText(/下一步 · /).isVisible(),
      "a running turn must keep showing its next step",
    );
    assert(
      (await runningBanner.textContent() ?? "").includes("交付任务已连续运行约 3 分钟"),
      "a running turn must keep its human waiting reason",
    );
    assert(
      await running.getByRole("button", { name: "停止后续生成" }).isVisible(),
      "the running control panel must keep the real Stop control",
    );
    const inlineStatus = running.getByTestId("inline-turn-status");
    assert(
      (await inlineStatus.count()) === 1
        && (await inlineStatus.textContent() ?? "").trim() === "正在执行工具：deliver_changes",
      "a durable long-running tool must render exactly one plain executing status",
    );
    assert(
      (await incident.getByTestId("inline-turn-status").count()) === 0,
      "the inline running receipt must disappear after terminal convergence",
    );
    assert(
      (await incident.getByTestId("settled-turn-status").textContent() ?? "").trim()
        === "已结束 · 12K tokens · 09:00",
      "a settled turn must retain one completed token/time receipt",
    );
    assert(
      !(await running.textContent() ?? "").includes("正在处理")
        && !(await running.textContent() ?? "").includes("运行中 ·"),
      "the body must not keep either legacy running indicator",
    );
    await page.emulateMedia({ reducedMotion: "reduce" });
    assert(
      await inlineStatus.locator("svg").evaluate((icon) => getComputedStyle(icon).animationName) === "none",
      "the inline activity icon must stop animating when reduced motion is requested",
    );
    await page.emulateMedia({ reducedMotion: "no-preference" });

    await captureScreenshot(page, path.join(artifactDir, "turn-handback-wide.png"));
    await page.setViewportSize({ width: 430, height: 780 });
    await inlineStatus.scrollIntoViewIfNeeded();
    assert(
      await inlineStatus.isVisible(),
      "the compact running receipt must remain visible in a narrow viewport",
    );
    await captureScreenshot(page, path.join(artifactDir, "turn-handback-narrow.png"));
    for (const theme of ["dark", "light"]) {
      await page.evaluate((value) => document.documentElement.dataset.theme = value, theme);
      assert(!(await page.locator("main").textContent()).includes("M30_LATE_"), "M30 late output must never reach the transcript");
      assert((await page.getByRole("region", { name: "M30 next turn" }).textContent()).includes("M30 新回合正常输出"), "M30 next turn must display normal output");
      await captureScreenshot(page, path.join(artifactDir, `m30-${theme}-narrow.png`));
      await page.setViewportSize({ width: 1366, height: 768 });
      await captureScreenshot(page, path.join(artifactDir, `m30-${theme}-wide.png`));
      await page.setViewportSize({ width: 430, height: 780 });
    }
    console.log(JSON.stringify({
      status: "pass",
      artifactDir,
      checks: {
        systemIncidentRetiresTheBanner: true,
        systemIncidentQuotesNoRemainingTime: true,
        systemIncidentRequestsNoUserInput: true,
        internalReasonCodeNeverRendered: true,
        composerReturnsToSend: true,
        everyTransientToolAcrossSteerBecomesBlocked: true,
        multiSegmentRootUsesProductionOwnership: true,
        runningTurnKeepsItsBanner: true,
        runningTurnKeepsOneInlineReceipt: true,
        durableLongToolShowsExecuting: true,
        inlineReceiptFitsNarrowViewport: true,
        reducedMotionStopsInlineIcon: true,
      },
    }, null, 2));
  } finally {
    if (browser) await browser.close();
    await stopServer(vite);
    if (viteLog.trim()) {
      console.error(viteLog.trim().split("\n").slice(-20).join("\n"));
    }
  }
}

main().catch((error) => {
  console.error(`turn handback headless acceptance failed: ${error.stack ?? error}`);
  process.exit(1);
});
