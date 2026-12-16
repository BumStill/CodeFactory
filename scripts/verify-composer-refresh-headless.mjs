// SPDX-License-Identifier: Apache-2.0
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { mkdir } from "node:fs/promises";
import { chromium } from "./managed-headless.mjs";
import { allocateLoopbackPort, gotoScenario, waitForAcceptanceDocument } from "./headless-acceptance-support.mjs";

const port = await allocateLoopbackPort(1473);
const url = `http://127.0.0.1:${port}/composer-refresh-acceptance.html`;
const artifacts = ".codefactory-cache/ui-refresh";
await mkdir(artifacts, { recursive: true });
const vite = spawn(process.execPath, ["node_modules/vite/bin/vite.js", "--host", "127.0.0.1", "--port", String(port), "--strictPort"], { stdio: "inherit" });
let browser;
const failures = [];
try {
  await waitForAcceptanceDocument(vite, url, "composer-refresh.tsx");
  browser = await chromium.launch({ channel: "chrome", headless: true });
  for (const [theme, values] of Object.entries({
    light: ["#FBFBFA", "#FFFFFF", "#4F46E5", "#1F9D55", "#C27C0E", "#D14343"],
    dark: ["#1A1A1C", "#202023", "#8B85FF", "#3FCB7E", "#E5A93A", "#F07070"],
  })) {
    const page = await browser.newPage({ viewport: { width: theme === "light" ? 1100 : 375, height: 650 } });
    await page.addInitScript(() => Object.defineProperty(navigator, 'platform', { get: () => 'Win32' }));
    await gotoScenario(page, url, { landmark: page.getByRole("main", { name: "Composer refresh acceptance" }), label: theme });
    await page.evaluate((theme) => { document.documentElement.dataset.theme = theme; }, theme);
    const input = page.getByRole("textbox");
    const card = page.getByTestId("message-input-control-row");
    const toolbar = card.getByRole("toolbar");
    const capture = async (state) => {
      await page.screenshot({ path: `${artifacts}/${theme}-${state}.png` });
      const layout = await card.evaluate((card) => ({
        fill: getComputedStyle(card).backgroundColor,
        radius: getComputedStyle(card).borderTopLeftRadius,
        width: card.clientWidth,
        scroll: card.scrollWidth,
        controls: [...card.querySelectorAll('[role="toolbar"] button')].map((button) => {
          const rect = button.getBoundingClientRect();
          const style = getComputedStyle(button);
          return { left: rect.left, top: rect.top, width: rect.width, fill: style.backgroundColor, ink: style.color };
        }),
      }));
      try {
        assert.equal(layout.radius, "16px");
        assert.equal(layout.controls.length, 4, "attach, model, permission and send/stop must share the toolbar");
        assert.equal(new Set(layout.controls.map(({ top }) => top)).size, 1);
        assert.equal(new Set(layout.controls.map(({ fill, ink }) => `${fill}/${ink}`)).size, 1, "all controls use the same neutral styling");
        assert(layout.controls.every(({ width }) => width >= (theme === "dark" ? 44 : 36)));
        assert(layout.scroll <= layout.width + 1, "no horizontal clipping");
        const channels = values[1].slice(1).match(/../g).map((channel) => parseInt(channel, 16));
        assert.equal(layout.fill, `rgb(${channels.join(", ")})`);
        const hint = card.getByTestId("composer-shortcut-hint");
        assert.equal(await hint.isVisible(), false, "typing and stopping must not disclose send shortcuts");
      } catch (error) { failures.push(`UI-R2 ${theme}/${state}: ${error.message}`); }
    };
    const tokens = await page.evaluate(() => ["--bg", "--panel", "--acc", "--ok", "--warn", "--bad"].map((name) => getComputedStyle(document.documentElement).getPropertyValue(name).trim()));
    try { assert.deepEqual(tokens, values); } catch (error) { failures.push(`UI-R1 ${theme}: ${error.message}`); }
    await input.fill("检查合成会话的发送与停止");
    await capture("idle");
    const send = page.getByRole("button", { name: "发送", exact: true });
    const help = card.getByTestId("composer-shortcut-hint");
    const before = await send.boundingBox();
    await send.hover();
    await help.waitFor({ state: "visible", timeout: 3000 });
    assert.equal(await help.evaluate((node) => getComputedStyle(node).position), "static");
    assert.deepEqual(await send.boundingBox(), before, "hover must not move send");
    await page.mouse.move(2, 2);
    assert.equal(await help.isVisible(), false);
    await page.keyboard.press("Tab");
    await page.keyboard.press("End");
    assert(await send.evaluate((button) => button.matches(":focus-visible")));
    assert(await help.isVisible());
    await send.click();
    await page.getByText("检查合成会话的发送与停止", { exact: true }).waitFor();
    const stop = page.getByRole("button", { name: "停止后续生成" });
    await stop.waitFor();
    await capture("running");
    await stop.click();
    assert(await page.getByRole("button", { name: "发送", exact: true }).isDisabled());
    await toolbar.getByRole("button", { name: /会话权限/ }).click();
    const trusted = page.getByRole("menuitemradio", { name: /信任/ });
    assert.equal(await trusted.getAttribute("aria-checked"), "true");
    await page.keyboard.press("Escape");
    assert.equal(await page.getByRole("menuitemradio", { name: /信任/ }).count(), 0);
    await page.close();
  }
  assert.deepEqual(failures, []);
  console.log(`UI-R1 / UI-R2 pass; screenshots: ${artifacts}`);
} finally {
  await browser?.close();
  vite.kill();
}
