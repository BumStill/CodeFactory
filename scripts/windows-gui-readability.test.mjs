// SPDX-License-Identifier: Apache-2.0
import test from "node:test";
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { access } from "node:fs/promises";
import path from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";
import { chromium, managedShell } from "./managed-headless.mjs";
import {
  allocateLoopbackPort,
  gotoScenario,
  waitForAcceptanceDocument,
} from "./headless-acceptance-support.mjs";
import {
  inspectUsageDetailReadability,
  assertUsageDetailReadable,
  inspectTextUnclippedInContainer,
  assertTextUnclipped,
  inspectModelLabelReadability,
  assertModelLabelReadable,
} from "./verify-windows-real-app-gui.mjs";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const viteCli = path.join(root, "node_modules", "vite", "bin", "vite.js");

async function findBrowserExecutable() {
  if (managedShell) return managedShell;
  const envBrowser = process.env.CODEFACTORY_HEADLESS_BROWSER;
  if (envBrowser) {
    try {
      await access(envBrowser);
      return envBrowser;
    } catch {
      // Fall through to Playwright / system detection.
    }
  }
  const playwrightExecutable = typeof chromium.executablePath === "function" ? chromium.executablePath() : "";
  if (playwrightExecutable) {
    try {
      await access(playwrightExecutable);
      return playwrightExecutable;
    } catch {
      // Fall through to system browser candidates.
    }
  }
  const candidates =
    process.platform === "darwin"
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
      // Try next candidate.
    }
  }
  throw new Error(`No headless Chromium/Chrome/Edge found. Tried: ${candidates.join(", ")}`);
}

async function stopServer(child) {
  if (!child || child.exitCode != null || child.signalCode != null) return;
  if (process.platform === "win32") {
    spawnSync("taskkill", ["/pid", String(child.pid), "/t", "/f"], { stdio: "ignore" });
    return;
  }
  try {
    process.kill(-child.pid, "SIGTERM");
  } catch {
    child.kill("SIGTERM");
  }
  await new Promise((resolve) => {
    const timer = setTimeout(() => {
      try {
        process.kill(-child.pid, "SIGKILL");
      } catch {
        child.kill("SIGKILL");
      }
      resolve();
    }, 3_000);
    child.once("exit", () => {
      clearTimeout(timer);
      resolve();
    });
  });
}

async function waitForStableFrames(page) {
  await page.evaluate(
    () => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(() => resolve()))),
  );
}

test("Windows GUI readability and container-clipping assertions catch all blind spots and pass fixed acceptance fixtures across 100%/125%/150%", async () => {
  const executablePath = await findBrowserExecutable();
  const browser = await chromium.launch({
    executablePath,
    headless: true,
    args: process.platform === "linux" ? ["--no-sandbox"] : [],
  });
  try {
    // Part A: Synthetic failing vs passing DOM controls across all 3 DPI scales.
    for (const scale of [1, 1.25, 1.5]) {
      const ctx = await browser.newContext({ viewport: { width: 1200, height: 800 }, deviceScaleFactor: scale });
      const page = await ctx.newPage();
      await page.setContent(`<!doctype html><html><body style="margin:0;padding:16px;font-family:sans-serif;background:#111824;color:#e5e7eb;">
        <!-- 1a. Usage detail: failing 26px thin slit -->
        <div id="usage-fail-slit" style="position:fixed;top:8px;left:800px;width:352px;max-height:26px;overflow:auto;border:1px solid #444;box-sizing:border-box;">
          <div>当前上下文</div><div>42K / 100K（42%）</div><div>剩余预算</div><div>58K</div>
        </div>
        <!-- 1b. Usage detail: failing ancestor overflow clipping -->
        <div style="position:fixed;top:50px;left:800px;width:352px;height:60px;overflow:hidden;">
          <div id="usage-fail-ancestor" style="width:352px;height:200px;padding:8px;box-sizing:border-box;">
            <div>当前上下文</div><div>42K / 100K（42%）</div><div>剩余预算</div><div>58K</div>
          </div>
        </div>
        <!-- 1c. Usage detail: failing inner descendant clipping -->
        <div id="usage-fail-inner" style="position:fixed;top:130px;left:800px;width:352px;height:140px;padding:8px;box-sizing:border-box;">
          <dl style="margin:0;">
            <dt>当前上下文</dt>
            <dd style="margin:0;width:20px;overflow:hidden;white-space:nowrap;text-overflow:ellipsis;">42K / 100K（42%）</dd>
            <dt>剩余预算</dt><dd style="margin:0;">58K</dd>
          </dl>
        </div>
        <!-- 1d. Usage detail: failing ancestor opacity:0 -->
        <div style="opacity:0;position:fixed;top:300px;left:800px;">
          <div id="usage-fail-opacity" style="width:352px;height:120px;padding:8px;box-sizing:border-box;">
            <div>当前上下文</div><div>42K / 100K（42%）</div><div>剩余预算</div><div>58K</div>
          </div>
        </div>
        <!-- 1e. Usage detail: passing readable popover -->
        <div id="usage-pass" style="position:fixed;top:440px;left:800px;width:352px;padding:12px;border:1px solid #444;box-sizing:border-box;background:#111824;color:#e5e7eb;">
          <div>当前上下文</div><div>42K / 100K（42%）</div><div>剩余预算</div><div>58K</div>
        </div>

        <!-- 2a. Ended notice: failing top-clipped box -->
        <div id="ended-fail-clip" style="margin-top:40px;height:32px;overflow:auto;border:1px solid #444;">
          <div style="margin-top:-7px;line-height:14px;font-size:14px;">会话已结束，结果已保留</div>
        </div>
        <!-- 2b. Ended notice: failing ancestor opacity:0 -->
        <div style="opacity:0;">
          <div id="ended-fail-opacity" style="min-height:48px;padding:8px;"><div>会话已结束，结果已保留</div></div>
        </div>
        <!-- 2c. Ended notice: passing unclipped box -->
        <div id="ended-pass" style="margin-top:20px;min-height:64px;padding:12px;overflow:auto;border:1px solid #444;">
          <div style="line-height:18px;font-size:14px;">会话已结束，结果已保留</div>
        </div>

        <!-- 3a. Model picker: failing 32px single-letter button -->
        <button id="model-fail-narrow" type="button" aria-label="选择下一回合模型：synthetic" style="display:inline-flex;align-items:center;width:32px;height:32px;padding:0 11px;overflow:hidden;box-sizing:border-box;">
          <span style="display:block;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;">synthetic</span>
        </button>
        <!-- 3b. Model picker: failing ancestor opacity:0 -->
        <button id="model-fail-opacity" type="button" aria-label="选择下一回合模型：synthetic" style="opacity:0;display:inline-flex;align-items:center;height:32px;padding:0 10px;box-sizing:border-box;">
          <span style="display:block;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;">synthetic</span>
        </button>
        <!-- 3c. Model picker: passing readable button (with inline svg title ignored) -->
        <button id="model-pass" type="button" aria-label="选择下一回合模型：synthetic" style="display:inline-flex;align-items:center;gap:4px;height:32px;padding:0 10px;box-sizing:border-box;">
          <svg width="12" height="12"><title>icon</title></svg>
          <span style="display:block;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;">synthetic</span>
        </button>
      </body></html>`);

      // All failing negative controls MUST throw:
      assert.throws(
        () => assertUsageDetailReadable(null, "missing"),
        /not rendered/i,
      );
      for (const [id, pattern] of [
        ["#usage-fail-slit", /below readable floor|clipped|collapsed/i],
        ["#usage-fail-ancestor", /below readable floor|clipped|collapsed/i],
        ["#usage-fail-inner", /truncated|clipped|collapsed/i],
        ["#usage-fail-opacity", /hidden/i],
      ]) {
        const m = await page.evaluate(inspectUsageDetailReadability, id);
        assert.throws(() => assertUsageDetailReadable(m, `scale-${scale}-${id}`), pattern);
      }
      for (const [id, pattern] of [
        ["#ended-fail-clip", /clipped|scroll/i],
        ["#ended-fail-opacity", /hidden/i],
      ]) {
        const m = await page.evaluate(inspectTextUnclippedInContainer, {
          containerSelector: id,
          expectedSubstring: "会话已结束，结果已保留",
        });
        assert.throws(() => assertTextUnclipped(m, `scale-${scale}-${id}`), pattern);
      }
      for (const [id, pattern] of [
        ["#model-fail-narrow", /truncated|too narrow|clipped/i],
        ["#model-fail-opacity", /hidden/i],
      ]) {
        const m = await page.evaluate(inspectModelLabelReadability, id);
        assert.throws(() => assertModelLabelReadable(m, `scale-${scale}-${id}`), pattern);
      }

      // Passing positive controls MUST pass:
      assertUsageDetailReadable(await page.evaluate(inspectUsageDetailReadability, "#usage-pass"), `scale-${scale}-usage-pass`);
      assertTextUnclipped(
        await page.evaluate(inspectTextUnclippedInContainer, {
          containerSelector: "#ended-pass",
          expectedSubstring: "会话已结束，结果已保留",
        }),
        `scale-${scale}-ended-pass`,
      );
      assertModelLabelReadable(await page.evaluate(inspectModelLabelReadability, "#model-pass"), `scale-${scale}-model-pass`);

      await ctx.close();
    }

    // Part B: Real rendered windows-real-app-gui-acceptance.html across 100%, 125%, 150%,
    // matching the exact narrow viewport progression and ?cf031 path in verify-windows-real-app-gui.mjs.
    const port = await allocateLoopbackPort(1431);
    const vite = spawn(
      process.execPath,
      [viteCli, "--host", "127.0.0.1", "--port", String(port), "--strictPort"],
      {
        cwd: root,
        env: { ...process.env, CODEFACTORY_M296_ACCEPTANCE: "1" },
        detached: process.platform !== "win32",
        stdio: "ignore",
      },
    );
    try {
      const baseUrl = `http://127.0.0.1:${port}/windows-real-app-gui-acceptance.html`;
      await waitForAcceptanceDocument(vite, baseUrl, "windowsRealAppGui");
      for (const scale of [1, 1.25, 1.5]) {
        const ctx = await browser.newContext({ viewport: { width: 1200, height: 800 }, deviceScaleFactor: scale });
        const page = await ctx.newPage();
        await gotoScenario(page, baseUrl, {
          landmark: page.locator('main[aria-label="M296 Windows real app GUI"]'),
          label: `m296-scale-${scale}`,
        });

        // 1. Usage ring detail readable at common (1200x800) & narrow (800x600 / Windows ~800x560)
        for (const vp of [{ width: 1200, height: 800 }, { width: 800, height: 560 }]) {
          await page.setViewportSize(vp);
          await waitForStableFrames(page);
          await page.click('[data-testid="context-usage-ring"]');
          await page.waitForSelector('[data-testid="context-usage-detail-portal"]');
          const detailMetrics = await page.evaluate(inspectUsageDetailReadability, '[data-testid="context-usage-detail-portal"]');
          assertUsageDetailReadable(detailMetrics, `real-fixture-scale-${scale}-${vp.width}x${vp.height}`);
          await page.click('[data-testid="context-usage-ring"]');
          assert.equal(await page.locator('[data-testid="context-usage-detail-portal"]').count(), 0);
        }

        // 2. Stay at narrow 800x560 (matching verify-windows-real-app-gui.mjs after usage-ring loop):
        //    Ended notice unclipped before AND after adding synthetic attachments.
        await page.locator("button", { hasText: "打开合成项目" }).click();
        await page.waitForSelector('[data-testid="m325-ended-fixture"]');
        const endedBefore = await page.evaluate(inspectTextUnclippedInContainer, {
          containerSelector: '[data-testid="m325-ended-fixture"]',
          expectedSubstring: "会话已结束，结果已保留",
        });
        assertTextUnclipped(endedBefore, `real-fixture-scale-${scale}-ended-before-attachments`);

        await page.click('[data-testid="m296-add-synthetic-attachments"]');
        await page.waitForSelector('[data-testid="m296-attachments"]');
        const endedAfter = await page.evaluate(inspectTextUnclippedInContainer, {
          containerSelector: '[data-testid="m325-ended-fixture"]',
          expectedSubstring: "会话已结束，结果已保留",
        });
        assertTextUnclipped(endedAfter, `real-fixture-scale-${scale}-ended-after-attachments`);

        // 3. Model picker label readable in ui-refresh-open across light/dark & idle/running at narrow viewport
        await page.fill("textarea", "运行合成主路径");
        await page.click('button[aria-label="发送"]');
        await page.waitForSelector('[data-testid="ui-refresh-open"]');
        await page.click('[data-testid="ui-refresh-open"]');
        await page.waitForSelector('[data-testid="message-input-control-row"]');
        for (const theme of ["light", "dark"]) {
          await page.evaluate((t) => { document.documentElement.dataset.theme = t; }, theme);
          await waitForStableFrames(page);
          for (const state of ["idle", "running"]) {
            if (state === "running") {
              await page.fill("textarea", "Composer verification");
              await page.click('button[aria-label="发送"]');
              await page.waitForSelector('button[aria-label="停止后续生成"]');
            }
            const modelMetrics = await page.evaluate(
              inspectModelLabelReadability,
              '[data-testid="message-input-control-row"] button[aria-label^="选择下一回合模型"]',
            );
            assertModelLabelReadable(modelMetrics, `real-fixture-scale-${scale}-${theme}-${state}-model`);
          }
          await page.click('button[aria-label="停止后续生成"]');
          await page.waitForSelector('button[aria-label="发送"]:disabled');
        }

        // 4. Exercise ?cf031 light & dark embedded/portal usage detail path at 1280x800 and 800x700
        for (const theme of ["light", "dark"]) {
          for (const vp of [{ width: 1280, height: 800 }, { width: 800, height: 700 }]) {
            await page.setViewportSize(vp);
            await gotoScenario(page, `${baseUrl}?cf031&theme=${theme}`, {
              landmark: page.locator('[data-testid="workspace-composer-shell"] [data-testid="context-usage-ring"]'),
              label: `cf031-${theme}-${vp.width}x${vp.height}-scale-${scale}`,
            });
            await waitForStableFrames(page);
            await page.click('[data-testid="workspace-composer-shell"] [data-testid="context-usage-ring"]');
            await page.waitForSelector('[data-testid="context-usage-detail-portal"]');
            const cf031Detail = await page.evaluate(inspectUsageDetailReadability, '[data-testid="context-usage-detail-portal"]');
            assertUsageDetailReadable(cf031Detail, `cf031-scale-${scale}-${theme}-${vp.width}x${vp.height}`);
          }
        }

        await ctx.close();
      }
    } finally {
      await stopServer(vite);
    }
  } finally {
    await browser.close();
  }
});
