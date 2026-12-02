// SPDX-License-Identifier: Apache-2.0
import test from "node:test";
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";

const workflowPath = new URL("../.github/workflows/lock-independent-desktop-acceptance.yml", import.meta.url);

async function workflow() {
  return readFile(workflowPath, "utf8");
}

test("M296 runs an isolated Windows real-app WebDriver acceptance matrix", async () => {
  const text = await workflow();
  assert.match(text, /windows-real-app-gui:\n[\s\S]*?runs-on: windows-latest/);
  assert.match(text, /cargo install tauri-driver --locked/);
  assert.match(text, /msedgedriver/);
  assert.match(text, /additionalBrowserArgs/);
  assert.match(text, /--remote-debugging-port=0 --force-device-scale-factor=\$\{\{ matrix\.scale \}\}/);
  assert.match(text, /dataDirectory/);
  assert.match(text, /scale: \[1, 1\.25, 1\.5\]/);
  const acceptanceSource = await readFile(new URL("../src/acceptance/windowsRealAppGui.tsx", import.meta.url), "utf8");
  assert.doesNotMatch(acceptanceSource, /mockIPC|__TAURI_INTERNALS__/);
  assert.match(acceptanceSource, /m296-add-synthetic-attachments/);
  const acceptanceConfig = JSON.parse(await readFile(new URL("../src-tauri/tauri.m296-acceptance.conf.json", import.meta.url), "utf8"));
  assert.equal(acceptanceConfig.app.windows[0].devtools, true);
  assert.match(text, /--features m296-webdriver/);
  assert.match(text, /New-Item -ItemType Directory -Force \$env:EVIDENCE_DIR/);
  assert.match(text, /WEBVIEW2_USER_DATA_FOLDER/);
  assert.match(text, /WebView2 Runtime \$webviewVersion/);
  assert.match(text, /CODEFACTORY_M296_ACCEPTANCE: "1"/);
  assert.match(text, /CODEFACTORY_ACCEPTANCE_HOME/);
  assert.match(text, /scripts\/verify-windows-real-app-gui\.mjs/);
});

test("M296 always publishes screenshots, logs, and a per-case summary", async () => {
  const text = await workflow();
  assert.match(text, /if: always\(\)/);
  assert.match(text, /windows-real-app-gui-.*\$\{\{ matrix\.scale/);
  assert.match(text, /GITHUB_STEP_SUMMARY/);
  assert.match(text, /MAX_ATTEMPTS: 2/);
  const vite = await readFile(new URL("../vite.config.ts", import.meta.url), "utf8");
  assert.match(vite, /CODEFACTORY_M296_ACCEPTANCE/);
  assert.match(vite, /windows-real-app-gui-acceptance\.html/);
  const html = await readFile(new URL("../windows-real-app-gui-acceptance.html", import.meta.url), "utf8");
  assert.match(html, /m296-boot-error/);
  assert.match(html, /unhandledrejection/);
  const driver = await readFile(new URL("./verify-windows-real-app-gui.mjs", import.meta.url), "utf8");
  assert.match(driver, /webviewOptions: \{ userDataFolder: webviewUserDataFolder \}/);
  assert.match(driver, /route === "\/session" \? 120_000 : 30_000/);
});
