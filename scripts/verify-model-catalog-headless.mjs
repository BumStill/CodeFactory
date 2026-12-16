// SPDX-License-Identifier: Apache-2.0
import assert from "node:assert/strict";
import { mkdir } from "node:fs/promises";
import { chromium } from "./managed-headless.mjs";
import { createServer } from "vite";

const artifacts = ".codefactory-cache/m321-model-catalog";
const server = await createServer({ server: { host: "127.0.0.1", port: 0 } });
let browser;
try {
  await server.listen();
  const { port } = server.httpServer.address();
  browser = await chromium.launch({ channel: "chrome" });
  await mkdir(artifacts, { recursive: true });
  for (const [failure, reason, width] of [
    ["offline", "无法连接模型服务", 375],
    ["invalid-key", "API 密钥无效", 1366],
  ]) {
    const page = await browser.newPage({ viewport: { width, height: 768 } });
    try {
      await page.goto(`http://127.0.0.1:${port}/model-catalog-acceptance.html?failure=${failure}`);
      const picker = page.getByRole("dialog", { name: "选择下一回合模型" });
      await page.getByRole("button", { name: /selected-model/ }).click();
      const warning = picker.getByRole("status");
      await warning.waitFor();
      assert.match(await warning.innerText(), new RegExp(`模型目录暂时没刷新到.*${reason}.*已配置`));
      for (const label of [/configured-model/i, /selected.model/i]) {
        await picker.getByRole("button", { name: label }).waitFor();
      }
      const box = await picker.boundingBox();
      assert(box && box.x >= 0 && box.x + box.width <= width + 1 && box.y >= 0 && box.y + box.height <= 769);
      await page.screenshot({ path: `${artifacts}/${failure}-${width}.png` });
      await page.keyboard.press("Escape");
      await picker.waitFor({ state: "hidden" });
      assert(await page.getByRole("button", { name: /selected-model/ }).evaluate((node) => node === document.activeElement));
    } finally {
      await page.close();
    }
  }
  console.log(`M321: offline and wrong-key picker acceptance passed; screenshots: ${artifacts}`);
} finally {
  await browser?.close();
  await server.close();
}
