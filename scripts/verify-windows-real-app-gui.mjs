#!/usr/bin/env node
// SPDX-License-Identifier: Apache-2.0
import assert from "node:assert/strict";
import { mkdir, writeFile } from "node:fs/promises";
import path from "node:path";

const endpoint = process.env.TAURI_DRIVER_URL ?? "http://127.0.0.1:4444";
const application = process.env.CODEFACTORY_ACCEPTANCE_APP;
const webviewUserDataFolder = process.env.WEBVIEW2_USER_DATA_FOLDER;
const evidenceDir = process.env.EVIDENCE_DIR ?? path.resolve(".codefactory-cache/m296-windows-real-app-gui");
const scale = process.env.CODEFACTORY_ACCEPTANCE_SCALE ?? "1";
const maxAttempts = Number(process.env.MAX_ATTEMPTS ?? "2");
assert(application, "CODEFACTORY_ACCEPTANCE_APP is required");
assert(webviewUserDataFolder, "WEBVIEW2_USER_DATA_FOLDER is required");
await mkdir(evidenceDir, { recursive: true });

class DriverFailure extends Error {}
class AssertionFailure extends Error {}

async function command(method, route, body) {
  let response;
  const timeoutMs = method === "POST" && route === "/session" ? 120_000 : 30_000;
  try {
    response = await fetch(`${endpoint}${route}`, {
      method,
      headers: { "content-type": "application/json" },
      body: body === undefined ? undefined : JSON.stringify(body),
      signal: AbortSignal.timeout(timeoutMs),
    });
  } catch (error) {
    throw new DriverFailure(`WebDriver transport failed for ${method} ${route}: ${error}`);
  }
  const payload = await response.json().catch(() => ({}));
  if (!response.ok || payload.value?.error) throw new DriverFailure(`WebDriver rejected ${method} ${route}: ${JSON.stringify(payload)}`);
  return payload.value;
}

async function waitFor(session, script, label) {
  const deadline = Date.now() + 15_000;
  while (Date.now() < deadline) {
    const value = await command("POST", `/session/${session}/execute/sync`, { script, args: [] });
    if (value) return value;
    await new Promise((resolve) => setTimeout(resolve, 200));
  }
  const diagnostic = await command("POST", `/session/${session}/execute/sync`, {
    script: "return {href:location.href,title:document.title,readyState:document.readyState,body:(document.body?.innerText||'').slice(0,500),html:(document.documentElement?.outerHTML||'').slice(0,500)}",
    args: [],
  }).catch((error) => ({ diagnosticError: String(error) }));
  throw new AssertionFailure(`Timed out waiting for ${label}: ${JSON.stringify(diagnostic)}`);
}

async function execute(session, script, args = []) {
  return command("POST", `/session/${session}/execute/sync`, { script, args });
}

async function screenshot(session, name) {
  const encoded = await command("GET", `/session/${session}/screenshot`);
  const file = path.join(evidenceDir, `${name}-scale-${scale.replace(".", "_")}.png`);
  await writeFile(file, Buffer.from(encoded, "base64"));
  return file;
}

async function runAcceptance() {
  const created = await command("POST", "/session", {
    capabilities: { alwaysMatch: { browserName: "wry", "tauri:options": { application, webviewOptions: { userDataFolder: webviewUserDataFolder } } } },
  });
  const session = created.sessionId;
  if (!session) throw new DriverFailure(`tauri-driver returned no session id: ${JSON.stringify(created)}`);
  const results = [];
  try {
    await waitFor(session, "return document.querySelector('main[aria-label=\"M296 Windows real app GUI\"]') !== null", "acceptance UI");
    for (const viewport of [{ name: "common", width: 1200, height: 800 }, { name: "narrow", width: 800, height: 600 }]) {
      await command("POST", `/session/${session}/window/rect`, viewport);
      const before = await execute(session, "const r=document.querySelector('[data-testid=\"context-usage-ring\"]')?.getBoundingClientRect(); return r && {x:r.x,y:r.y,width:r.width,height:r.height};");
      assert(before, "usage ring was not rendered");
      await execute(session, "document.querySelector('[data-testid=\"context-usage-ring\"]')?.click()");
      const detail = await waitFor(session, "const d=document.querySelector('[data-testid=\"context-usage-detail-portal\"]'); if(!d)return null; const r=d.getBoundingClientRect(); return {x:r.x,y:r.y,right:r.right,bottom:r.bottom};", "usage detail");
      const after = await execute(session, "const r=document.querySelector('[data-testid=\"context-usage-ring\"]')?.getBoundingClientRect(); return r && {x:r.x,y:r.y,width:r.width,height:r.height};");
      for (const key of ["x", "y", "width", "height"]) assert(Math.abs(before[key] - after[key]) <= 1, `usage ring ${key} moved more than 1px`);
      assert(detail.x >= 0 && detail.y >= 0 && detail.right <= viewport.width + 1 && detail.bottom <= viewport.height + 1, "usage detail escaped the window");
      await screenshot(session, `usage-ring-${viewport.name}`);
      await execute(session, "document.querySelector('[data-testid=\"context-usage-ring\"]')?.click()");
      assert.equal(await execute(session, "return document.querySelector('[data-testid=\"context-usage-detail-portal\"]') === null"), true, "usage detail did not close");
      results.push({ case: `usage-ring-${viewport.name}`, status: "pass" });
    }

    await execute(session, "[...document.querySelectorAll('button')].find((b)=>b.textContent?.includes('打开合成项目'))?.click()");
    await waitFor(session, "return document.querySelector('[data-testid=\"project-state\"]')?.textContent?.includes('项目已打开')", "synthetic project");
    await waitFor(session, "return document.querySelector('[data-testid=\"m325-ended-fixture\"]')?.textContent?.includes('会话已结束，结果已保留')", "M325 ended session with stale active snapshot");
    assert.equal(await execute(session, "return document.querySelector('[data-testid=\"m325-ended-fixture\"] [data-testid=\"inline-turn-status\"]') === null"), true, "M325 stale snapshot must not show an active turn");
    await screenshot(session, "m325-ended-stale-snapshot");
    results.push({ case: "m325-ended-stale-snapshot", status: "pass" });
    const attachmentOpened = await execute(session, "const b=document.querySelector('[data-testid=\"m296-add-synthetic-attachments\"]'); if(!b)return false; b.click(); return true;");
    assert.equal(attachmentOpened, true, "add attachment entry was not available");
    await waitFor(session, "return document.body.innerText.includes('image.png') && document.body.innerText.includes('40mb.bin')", "synthetic attachments");
    await screenshot(session, "attachments-picker");
    results.push({ case: "attachments-picker-image-and-40mb", status: "pass" });
    results.push({ case: "whole-window-native-drop", status: "needs-real-machine", reason: "GitHub-hosted Windows has no reliable UI Automation file-drag source; release-installed verification remains assigned to the orchestrator." });

    await execute(session, "const t=document.querySelector('textarea'); if(!t)return false; const setter=Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype,'value').set; setter.call(t,'运行合成主路径'); t.dispatchEvent(new Event('input',{bubbles:true})); return true;");
    await execute(session, "const b=[...document.querySelectorAll('button')].find((el)=>`${el.getAttribute('aria-label')||''} ${el.getAttribute('title')||''}`.includes('发送')); b?.click()");
    await waitFor(session, "return document.querySelector('[aria-label=\"助手回复\"]')?.textContent?.includes('合成端点回复')", "synthetic reply");
    assert.equal(await execute(session, "return document.body.innerText.includes('正在做')"), false, "settled synthetic turn still displayed 正在做");
    await screenshot(session, "primary-path-settled");
    results.push({ case: "project-message-reply-settled", status: "pass" });
    return results;
  } catch (error) {
    await screenshot(session, `failure-${error instanceof DriverFailure ? "driver" : "assertion"}`).catch(() => {});
    if (error instanceof DriverFailure || error instanceof AssertionFailure) throw error;
    throw new AssertionFailure(error instanceof Error ? error.message : String(error));
  } finally {
    await command("DELETE", `/session/${session}`).catch(() => {});
  }
}

let lastError;
for (let attempt = 1; attempt <= maxAttempts; attempt += 1) {
  try {
    const results = await runAcceptance();
    const receipt = { status: "pass", scale, attempt, results };
    await writeFile(path.join(evidenceDir, `receipt-scale-${scale.replace(".", "_")}.json`), JSON.stringify(receipt, null, 2));
    console.log(JSON.stringify(receipt));
    process.exit(0);
  } catch (error) {
    lastError = error;
    const failure = { status: "failed-attempt", scale, attempt, failureKind: error instanceof DriverFailure ? "driver" : "assertion", message: String(error) };
    await writeFile(path.join(evidenceDir, `receipt-scale-${scale.replace(".", "_")}.json`), JSON.stringify(failure, null, 2));
    console.error(JSON.stringify(failure));
  }
}
throw lastError;
