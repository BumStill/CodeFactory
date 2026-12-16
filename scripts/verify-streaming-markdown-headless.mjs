#!/usr/bin/env node
// SPDX-License-Identifier: Apache-2.0
// Real-browser gate for live timeline Markdown preservation.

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
const port = Number(process.env.CODEFACTORY_STREAMING_MARKDOWN_PORT ?? 1447);
const baseUrl = `http://127.0.0.1:${port}/streaming-markdown-acceptance.html`;
const artifactDir = process.env.CODEFACTORY_STREAMING_MARKDOWN_ARTIFACT_DIR
  ?? path.join(process.env.RUNNER_TEMP ?? os.tmpdir(), "codefactory-streaming-markdown-headless");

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
      // Try the next installed browser.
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

async function verifyViewport(page, viewport) {
  await page.setViewportSize(viewport);
  const main = page.getByRole("main", { name: "Streaming Markdown acceptance" });
  await gotoScenario(page, baseUrl, {
    landmark: main,
    label: "streaming markdown acceptance shell",
  });
  await page.getByRole("button", { name: "模拟工具与后续文本" }).click();

  const firstStep = page.locator("[data-segment='step']").first();
  await firstStep.waitFor();
  assert(await firstStep.isVisible(), "transitioned Markdown step must be visible in the viewport");
  assert(await firstStep.locator("strong").innerText() === "当前验证状态", "bold title must survive tail-to-step transition");
  assert(await firstStep.locator("code").innerText() === "pnpm test", "inline code must survive tail-to-step transition");
  assert(await firstStep.locator("li").count() === 2, "list structure must survive tail-to-step transition");
  assert(await firstStep.locator("a").getAttribute("href") === "https://example.com/check", "link must survive tail-to-step transition");
  assert(!(await firstStep.innerText()).includes("**当前验证状态**"), "raw Markdown markers must not appear");
  assert(await firstStep.evaluate((node) => getComputedStyle(node).fontSize) === "15px", "intermediate narration must remain 15px");
  await page.screenshot({
    path: path.join(artifactDir, `streaming-markdown-transition-${viewport.width}x${viewport.height}.png`),
    fullPage: true,
  });

  await page.getByRole("button", { name: "加载长时间线边界" }).click();
  assert(await page.locator("[data-segment='step'] strong").count() === 12, "all completed long-timeline Markdown segments must remain structured");
  assert(await page.getByRole("button", { name: /展开较早的执行过程/ }).count() === 0, "active long turn must stay expanded");
  assert((await page.locator("body").evaluate((node) => node.scrollWidth <= node.clientWidth)), "page must not overflow horizontally");
  await page.screenshot({
    path: path.join(artifactDir, `streaming-markdown-${viewport.width}x${viewport.height}.png`),
    fullPage: true,
  });
}

async function assertProcessContrast(page) {
  const failures = await page.locator('[data-tool-status], [data-testid="inline-turn-status"], [data-testid="usage-window-wait-notice"]').evaluateAll((roots) => {
    const canvas = document.createElement("canvas");
    canvas.width = canvas.height = 1;
    const ctx = canvas.getContext("2d", { willReadFrequently: true });
    const pixels = (colors) => {
      ctx.clearRect(0, 0, 1, 1);
      for (const color of colors) {
        ctx.fillStyle = color;
        ctx.fillRect(0, 0, 1, 1);
      }
      return [...ctx.getImageData(0, 0, 1, 1).data].slice(0, 3);
    };
    const luminance = (rgb) => rgb.reduce((sum, channel, index) => {
      const v = channel / 255;
      return sum + [0.2126, 0.7152, 0.0722][index] * (v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4);
    }, 0);
    return roots.flatMap((root) => [root, ...root.querySelectorAll("*")].flatMap((node) => {
      if (!(node instanceof HTMLElement) || !node.getClientRects().length || ![...node.childNodes].some((child) => child.nodeType === Node.TEXT_NODE && child.textContent.trim())) return [];
      const backgrounds = ["white"];
      const layers = [];
      for (let el = node; el; el = el.parentElement) layers.unshift(getComputedStyle(el).backgroundColor);
      backgrounds.push(...layers);
      const bg = luminance(pixels(backgrounds));
      const fg = luminance(pixels([...backgrounds, getComputedStyle(node).color]));
      const ratio = (Math.max(bg, fg) + 0.05) / (Math.min(bg, fg) + 0.05);
      return ratio < 4.5 ? [`${node.textContent.trim().slice(0, 60)}: ${ratio.toFixed(2)}:1`] : [];
    }));
  });
  assert(failures.length === 0, `Process text must meet 4.5:1: ${failures.join("; ")}`);
}

async function verifyProcess(page, theme) {
  await page.setViewportSize({ width: 1366, height: 900 });
  await gotoScenario(page, baseUrl, {
    landmark: page.getByRole("main", { name: "Streaming Markdown acceptance" }),
    label: "process output acceptance",
  });
  if (theme === "light") await page.getByRole("button", { name: "切换浅色主题" }).click();
  await page.getByRole("button", { name: "模拟工具与后续文本" }).click();
  const column = page.getByTestId("conversation-reading-column");
  const step = page.getByRole("button", { name: /跑测试.*67 通过/ });
  const log = page.getByRole("region", { name: "操作详情" });
  const conclusion = page.getByText("继续执行下一项。", { exact: true });
  const status = page.getByTestId("inline-turn-status");
  assert((await column.boundingBox()).width <= 721, "reading column must be at most 720px wide");
  assert(await step.getAttribute("aria-expanded") === "false" && await log.count() === 0, "process must start collapsed");
  assert(await status.innerText() === "正在想下一步…", "running status must be plain language");
  await step.hover();
  await page.waitForFunction(() => {
    const node = document.querySelector('[data-tool-status] button:hover');
    if (!node) return false;
    const sample = document.createElement("span");
    sample.style.backgroundColor = "var(--hover)";
    node.append(sample);
    const matches = getComputedStyle(node).backgroundColor === getComputedStyle(sample).backgroundColor;
    sample.remove();
    return matches;
  }, null, { timeout: 3000 });
  await assertProcessContrast(page);
  await page.mouse.move(0, 0);
  await assertProcessContrast(page);
  await page.screenshot({ path: path.join(artifactDir, `ui4-${theme}-collapsed-running.png`) });
  await step.click();
  assert(await log.evaluate((node) => node.clientHeight <= 192 && node.scrollHeight > node.clientHeight && node.textContent.includes("日志结束")), "long output must be intact inside a bounded scroller");
  const sectionBottom = await column.evaluate((node) => node.parentElement.getBoundingClientRect().bottom);
  const conclusionBox = await conclusion.boundingBox();
  assert(conclusionBox.y + conclusionBox.height <= sectionBottom, "expanded log must not push the conclusion out of view");
  await assertProcessContrast(page);
  await page.screenshot({ path: path.join(artifactDir, `ui4-${theme}-expanded.png`) });
  await step.click();
  await page.getByRole("button", { name: "模拟模型不可用" }).click();
  assert((await status.innerText()).includes("暂停：现在没有可用的模型") && (await status.innerText()).includes("充值后自动继续"), "unavailable state must explain the pause and next action");
  await assertProcessContrast(page);
  await page.screenshot({ path: path.join(artifactDir, `ui4-${theme}-waiting.png`) });

  await page.getByRole("button", { name: "加载长时间线边界" }).click();
  const append = page.getByRole("button", { name: "追加流式内容" });
  await append.click();
  const bottomGap = () => column.evaluate((node) => {
    const scroller = node.parentElement;
    return scroller.scrollHeight - scroller.clientHeight - scroller.scrollTop;
  });
  await page.waitForFunction(() => {
    const scroller = document.querySelector('[data-testid="conversation-reading-column"]').parentElement;
    return scroller.scrollHeight > scroller.clientHeight && scroller.scrollHeight - scroller.clientHeight - scroller.scrollTop < 3;
  });
  await column.evaluate((node) => { node.parentElement.scrollTop = 100; });
  await page.getByRole("button", { name: "回到最新" }).waitFor();
  await append.click();
  await page.getByRole("button", { name: "有新内容" }).waitFor();
  assert(Math.abs(await column.evaluate((node) => node.parentElement.scrollTop) - 100) < 3, "new content must not yank a reader back to the tail");
  await page.getByRole("button", { name: "有新内容" }).click();
  assert(await bottomGap() < 3, "jump to latest must restore tail following");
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
    browser = await chromium.launch({ executablePath: await firstBrowser(), headless: true });
    const page = await browser.newPage();
    await verifyViewport(page, { width: 1366, height: 768 });
    await verifyViewport(page, { width: 800, height: 700 });
    await verifyProcess(page, "dark");
    await verifyProcess(page, "light");
    console.log(JSON.stringify({
      status: "pass",
      artifactDir,
      checks: {
        markdownSurvivesTailToStep: true,
        bodySizePreserved: true,
        activeLongTimelineExpanded: true,
        viewports: ["1366x768", "800x700"],
      },
    }, null, 2));
  } finally {
    if (browser) await browser.close();
    await stopServer(vite);
    if (viteLog.trim()) console.error(viteLog.trim().split("\n").slice(-20).join("\n"));
  }
}

main().catch((error) => {
  console.error(`streaming markdown headless acceptance failed: ${error.stack ?? error}`);
  process.exit(1);
});
