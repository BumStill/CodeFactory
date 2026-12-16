#!/usr/bin/env node
// SPDX-License-Identifier: Apache-2.0
// Real-browser gate for preserving expanded project groups across session switches.

import { spawn, spawnSync } from "node:child_process";
import { access, mkdir, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";
import { chromium, managedShell } from "./managed-headless.mjs";
import { inspectSidebarContrast, assertSidebarContrast } from "./sidebar-contrast.mjs";
import { gotoScenario } from "./headless-acceptance-support.mjs";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const viteCli = path.join(root, "node_modules", "vite", "bin", "vite.js");
const port = Number(process.env.CODEFACTORY_SIDEBAR_EXPANSION_PORT ?? 1453);
const baseUrl = `http://127.0.0.1:${port}/sidebar-expansion-acceptance.html`;
const artifactDir = process.env.CODEFACTORY_SIDEBAR_EXPANSION_ARTIFACT_DIR ?? path.join(process.env.RUNNER_TEMP ?? os.tmpdir(), "codefactory-sidebar-expansion-headless");
function assert(condition, message) { if (!condition) throw new Error(message); }
async function verifyPmJourney(browser, viewport, theme, journey) {
  const page = await browser.newPage({viewport, colorScheme: theme});
  const label = `pm-${journey}-${theme}-${viewport.width}x${viewport.height}`;
  const main = page.getByRole('main', {name:'PM journey'});
  const button = name => page.getByRole('button', {name, exact:true});
  const dialog = page.getByRole('dialog');
  const field = page.getByLabel('数字人的名字', {exact:true});
  const legacy = journey === 'legacy';
  const save = journey === 'save';
  const original = legacy ? '旧伙伴' : '项目数字人';
  const entry = button(save ? '海蓝' : original);
  const fits = async locator => {
    await locator.waitFor({state:'visible'});
    assert(await locator.evaluate((el, expected) => {
      const root = document.documentElement;
      const box = el.getBoundingClientRect();
      return root.dataset.theme === expected && root.scrollWidth <= innerWidth && el.scrollWidth <= el.clientWidth &&
        box.left >= 0 && box.right <= innerWidth && box.width > 0 && box.height > 0;
    }, theme), `${label}: theme or overflow`);
  };
  const selected = async () => {
    await main.locator('button[aria-current=true]').waitFor();
    await fits(main);
    await entry.click({trial:true});
    assert(await entry.getAttribute('aria-current') === 'true' && await entry.evaluate(el => {
      const frame = el.parentElement;
      const style = getComputedStyle(frame);
      return frame.getBoundingClientRect().height === 40 && style.borderRadius === '10px' &&
        style.borderTopWidth === '1px' && getComputedStyle(el).fontSize === '15px' &&
        el.querySelector('svg').getBoundingClientRect().width === 22 &&
        style.backgroundColor === (document.documentElement.dataset.theme === 'dark' ? 'rgb(32, 54, 83)' : 'rgb(226, 237, 255)');
    }), `${label}: selected entry`);
    const id = await main.getAttribute('data-session');
    assert(id && id !== 'p1a' && (!legacy || id === 'legacy-router'), `${label}: wrong identity`);
    return id;
  };
  try {
    await gotoScenario(page, `${baseUrl}?pmJourney=${journey}`, {landmark:main,label});
    await fits(main);
    await button(original).click();
    if (!legacy) {
      await fits(dialog);
      assert(await field.inputValue() === '小贝' && await dialog.getByText('认识你的项目数字人').isVisible(), `${label}: first setup`);
      assert(await dialog.locator('button[aria-pressed] > svg[viewBox="0 0 48 48"]').evaluateAll(images =>
        images.length === 4 && images.every(image => {
          const box = image.getBoundingClientRect();
          return box.width === 34 && box.height === 34;
        })), `${label}: picker illustration dimensions`);
      await button('选用珍珠').click();
      await field.fill('海蓝');
      await page.getByLabel('怎么称呼你', {exact:true}).fill('老师');
      await page.screenshot({path:path.join(artifactDir,`${label}-setup.png`)});
      await button(save ? '保存并开始对话' : '稍后设置').click();
    }
    const id = await selected();
    await page.screenshot({path:path.join(artifactDir,`${label}-selected.png`)});
    const gear = button('编辑数字人');
    await entry.focus();
    await page.keyboard.press('Tab');
    assert(await gear.evaluate(el => document.activeElement === el && getComputedStyle(el).opacity === '1'), `${label}: keyboard gear`);
    const gearBox = await gear.locator('svg').boundingBox();
    assert(gearBox?.width === 16 && gearBox.height === 16, `${label}: gear dimensions`);
    await gear.click({trial:true});
    await page.keyboard.press('Enter');
    await fits(dialog);
    assert(await field.inputValue() === (save ? '海蓝' : original), `${label}: saved name or discarded draft`);
    if (save) assert(await button('选用珍珠').getAttribute('aria-pressed') === 'true' && await page.getByLabel('怎么称呼你',{exact:true}).inputValue() === '老师', `${label}: profile`);
    await field.fill('未保存');
    await page.keyboard.press('Escape');
    await dialog.waitFor({state:'hidden'});
    assert(await gear.evaluate(el => document.activeElement === el), `${label}: cancel focus`);
    await button('普通会话').click();
    assert(await main.getAttribute('data-session') === 'p1a' && !await entry.getAttribute('aria-current'), `${label}: deselect`);
    await page.reload();
    await fits(main);
    await entry.click();
    assert(await selected() === id && !await dialog.isVisible(), `${label}: reload identity`);
    const calls = await page.evaluate(() => ['pm_status','pm_ensure'].map(cmd => Number(sessionStorage.getItem(`acceptance.${cmd}`))));
    assert(calls[0] === 2 && calls[1] === (legacy ? 0 : 1), `${label}: unexpected IPC ${calls}`);
    return {label, statusCalls:calls[0], ensureCalls:calls[1]};
  } finally { await page.close(); }
}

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
    browser = await chromium.launch({ executablePath: await firstBrowser(), headless: true, chromiumSandbox: true, args: ["--disable-gpu"] });
    const page = await browser.newPage({ viewport: { width: 420, height: 720 } });
    await gotoScenario(page, baseUrl, {
      landmark: page.getByRole("main", { name: "Sidebar expansion acceptance" }),
      label: "sidebar expansion acceptance shell",
    });

    await page.getByRole("button", { name: "按项目查看会话" }).click();
    assert((await page.getByText("CodeFactory 主线", { exact: true }).count()) === 0, "project should start collapsed when quick session is active");
    await page.getByText("CodeFactory", { exact: true }).click();
    await page.getByText("CodeFactory 主线", { exact: true }).waitFor();
    await page.getByText("CodeFactory 主线", { exact: true }).click();
    await page.waitForFunction(() => document.querySelector('[aria-label="Sidebar expansion probe"]')?.getAttribute('data-current-session') === 'p1a');
    await page.getByText("改图脚本", { exact: true }).click();
    await page.waitForFunction(() => document.querySelector('[aria-label="Sidebar expansion probe"]')?.getAttribute('data-current-session') === 'q1');
    assert((await page.getByText("CodeFactory 主线", { exact: true }).count()) === 1, "expanded project should remain open after switching to quick session");
    assert((await page.getByText("CodeFactory 旧会话", { exact: true }).count()) === 1, "expanded project should keep all child sessions visible");
    await page.screenshot({ path: path.join(artifactDir, "preserved-after-switch.png"), fullPage: true });
    await page.close();
    const viewports = [{width:1200,height:800},{width:800,height:600}];
    const themes = ["light", "dark"];
    for (const viewport of viewports) {
      for (const theme of themes) {
        const pmPage = await browser.newPage({viewport, colorScheme: theme});
        await gotoScenario(pmPage, baseUrl, {landmark:pmPage.getByRole("main",{name:"Sidebar expansion acceptance"}),label:"project PM sidebar"});
        const entry=pmPage.getByRole("button",{name:"项目数字人",exact:true});
        const initial=await entry.boundingBox();
        assert(initial && await entry.count()===1,"one local entry above the list");
        await entry.click();
        await pmPage.getByRole("alert").waitFor();
        const probe=pmPage.getByLabel("Sidebar expansion probe");
        assert(await probe.getAttribute("data-current-session")==="q1" && await probe.getAttribute("data-new-conversations")==="0","unavailable router must not navigate or create");
        await entry.press("Escape");
        await pmPage.getByRole("button", { name: "按项目查看会话" }).click();
        await pmPage.getByText("CodeFactory",{exact:true}).click();
        await pmPage.getByText("CodeFactory 主线",{exact:true}).click();
        await pmPage.getByText("CodeFactory",{exact:true}).click();
        const after=await entry.boundingBox();
        assert(await entry.count()===1 && after?.y===initial.y && after?.x===initial.x,"switch and collapse must preserve the entry");
        assert(!await pmPage.evaluate(()=>document.documentElement.scrollWidth>innerWidth),"horizontal overflow");
        const sidebarTop=await pmPage.getByRole("main",{name:"Sidebar expansion acceptance"}).evaluate((element)=>element.getBoundingClientRect().top);
        const firstNavigationTop=await pmPage.getByRole("searchbox",{name:"搜索会话"}).evaluate((element)=>element.getBoundingClientRect().top);
        assert(initial.y>=sidebarTop && initial.y+initial.height<=firstNavigationTop && firstNavigationTop-sidebarTop<144,"entry must sit immediately above sidebar navigation");
        await pmPage.screenshot({path:path.join(artifactDir,`pm-fixed-${theme}-${viewport.width}x${viewport.height}.png`),fullPage:true});
        await pmPage.close();
      }
    }
    for (const theme of themes) {
      const dense = await browser.newPage({ viewport: { width: 1366, height: 900 }, colorScheme: theme });
      await gotoScenario(dense, `${baseUrl}?dense=1`, { landmark: dense.getByRole("main", { name: "Sidebar expansion acceptance" }), label: "grouped sidebar" });
      const rows = await dense.locator("[data-session-row]").evaluateAll((items) => items.map((item) => {
        const rect = item.getBoundingClientRect();
        const rail = item.closest(".scrollbar-auto-hide").getBoundingClientRect();
        const title = item.querySelector("[data-session-title]");
        const meta = item.querySelector("[data-session-meta]");
        const style = getComputedStyle(title);
        const typography = style.fontSize === "15px" && style.lineHeight === "22px" && getComputedStyle(meta).fontSize === "12px";
        return { typography, titleFirst: title.clientWidth > meta.clientWidth, height: rect.height, visible: rect.top >= rail.top && rect.bottom <= rail.bottom, fits: rect.right <= rail.right };
      }));
      assert(rows.length === 22 && rows.every((row) => row.height === 40 && row.fits && row.typography && row.titleFirst), "expected 40px rows with 15/22px title taking priority over 12px status");
      assert(rows.filter((row) => row.visible).length >= 16, "expected at least 16 fully visible rows below the fixed entry at 900px");
      for (const name of ["需要你", "进行中", "今天", "昨天", "更早"]) await dense.getByRole("region", { name, exact: true }).waitFor();
      assertSidebarContrast(await dense.evaluate(inspectSidebarContrast), theme);
      await dense.screenshot({ path: path.join(artifactDir, `grouped-sidebar-${theme}-1366x900.png`) });
      await dense.close();
    }
    const receipt={status:"pass",target:"pnpm:test:sidebar-expansion:headless",artifactDir,syntheticSessions:true,native:false,provider:false,permissionProof:false,chromiumSandbox:true,viewports,themes,checks:{expandedProjectSurvivesSessionSwitch:true,fixedLocalEntry:true,unavailableStaysInPlace:true,titlePriority:true,noHorizontalOverflow:true}};
    const pmJourneys = [];
    for (const viewport of viewports) for (const theme of themes) {
      for (const journey of ['save','skip','legacy']) {
        pmJourneys.push(await verifyPmJourney(browser, viewport, theme, journey));
      }
    }
    await writeFile(path.join(artifactDir,'pm-journeys.json'), JSON.stringify({syntheticIPC:true, native:false, pmJourneys}, null, 2));
    await writeFile(path.join(artifactDir,"receipt.json"),JSON.stringify(receipt,null,2));
    console.log(JSON.stringify(receipt,null,2));
  } finally {
    if (browser) await browser.close();
    await stopServer(vite);
    await import("node:fs/promises").then(({ writeFile }) => writeFile(path.join(artifactDir, "vite.log"), viteLog));
    if (viteLog.trim()) console.error(viteLog.trim().split("\n").slice(-20).join("\n"));
  }
}
main().catch((error) => { console.error(`sidebar expansion headless acceptance failed: ${error.stack ?? error}`); process.exit(1); });
