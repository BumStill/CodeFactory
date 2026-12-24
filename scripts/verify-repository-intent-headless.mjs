#!/usr/bin/env node
// SPDX-License-Identifier: Apache-2.0
// Lock-safe real-browser gate for the repository-owned intent UX.

import { spawn, spawnSync } from "node:child_process";
import { access, mkdir, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";
import { chromium, managedShell } from "./managed-headless.mjs";
import { gotoScenario, waitForAppBoot } from "./headless-acceptance-support.mjs";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const viteCli = path.join(root, "node_modules", "vite", "bin", "vite.js");
const port = Number(process.env.CODEFACTORY_REPOSITORY_INTENT_PORT ?? 1441);
const baseUrl = `http://127.0.0.1:${port}/repository-intent-acceptance.html`;
const artifactDir = process.env.CODEFACTORY_REPOSITORY_INTENT_ARTIFACT_DIR
  ?? path.join(process.env.RUNNER_TEMP ?? os.tmpdir(), "codefactory-repository-intent-headless");

function assert(condition, message) {
  if (!condition) throw new Error(message);
}

async function firstBrowser() {
  if (managedShell) return managedShell;
  if (process.env.CODEFACTORY_REPOSITORY_INTENT_BROWSER) {
    await access(process.env.CODEFACTORY_REPOSITORY_INTENT_BROWSER);
    return process.env.CODEFACTORY_REPOSITORY_INTENT_BROWSER;
  }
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
      // Continue through installed system browsers without downloading one.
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

async function assertWorkspace(page, tag) {
  const conversation = page.getByRole("main", { name: "会话窗口" });
  await gotoScenario(page, baseUrl, {
    landmark: conversation,
    label: `[${tag}] repository intent workspace shell`,
  });
  const header = page.getByRole("banner", { name: "会话工具栏" });
  const sidebar = page.getByRole("complementary", { name: "会话列表" });
  await header.waitFor();
  await sidebar.waitFor();
  assert((await header.getByRole("button", { name: "新建空白会话" }).count()) === 0, `[${tag}] duplicate header new-session action remains`);
  assert((await page.getByRole("button", { name: "新建会话", exact: true }).count()) === 1, `[${tag}] workspace must expose exactly one new-session menu`);
  assert((await sidebar.getByRole("button", { name: "收起会话侧栏" }).count()) === 1, `[${tag}] collapse control missing`);
  assert((await conversation.getByText("会话执行详情", { exact: true }).count()) === 0, `[${tag}] fixed execution detail remains in conversation`);
  assert((await conversation.getByText("在会话内执行仓库需求", { exact: true }).count()) === 0, `[${tag}] delegated task leaked into conversation`);
  assert((await page.getByText("执行流", { exact: true }).count()) === 0, `[${tag}] execution stream should stay hidden in project sessions`);
  const localGit = header.getByRole("button", { name: "变更 · 1 个文件" });
  await localGit.waitFor();
  assert(!(await header.innerText()).includes("codex/repo-owned-specs"), `[${tag}] branch leaked into header`);
  await header.getByRole("button", { name: "更多会话操作" }).click();
  await header.getByRole("button", { name: "工作区信息" }).click();
  await header.getByText("codex/repo-owned-specs", { exact: true }).waitFor();
  await page.keyboard.press("Escape");
  const delivery = header.getByRole("button", { name: /会话交付状态；PR #175；CI 通过.*已合并.*v1\.63\.0.*未验证上线/ });
  await delivery.waitFor();
  await delivery.click();
  const deliveryDrawer = page.locator('[data-testid="workspace-auxiliary-pane"][data-pane-kind="delivery"]');
  await deliveryDrawer.waitFor();
  assert(await deliveryDrawer.getByText("feat/workspace-ui → main", { exact: true }).isVisible(), `[${tag}] PR branch relation missing`);
  assert(await deliveryDrawer.getByText("3373a69", { exact: true }).isVisible(), `[${tag}] PR head SHA missing from CI step`);
  assert(await deliveryDrawer.getByText(/release artifact 可见/).isVisible(), `[${tag}] release must not be described as live`);
  assert(await deliveryDrawer.getByText(/真实上线还需要 deliver_changes 的部署观察或 live verifier 通过/).isVisible(), `[${tag}] live verifier explanation missing`);
  await deliveryDrawer.getByRole("button", { name: "关闭交付详情" }).click();
  await deliveryDrawer.waitFor({ state: "detached" });
  assert((await header.getByRole("button", { name: /检查点/ }).count()) === 0, `[${tag}] checkpoint counter must not remain in header`);
  const taskActivity = header.getByRole("button", { name: "打开任务活动" });
  await taskActivity.waitFor();
  const activityHeight = await taskActivity.evaluate((element) => element.getBoundingClientRect().height);
  assert(activityHeight <= 44, `[${tag}] task activity control exceeds the compact/touch target: ${activityHeight}`);
  await taskActivity.click();
  const taskDrawer = page.locator('[data-testid="workspace-auxiliary-pane"][data-pane-kind="tasks"]');
  await taskDrawer.waitFor();
  assert(await taskDrawer.getByText("在会话内执行仓库需求", { exact: true }).isVisible(), `[${tag}] delegated task missing from drawer`);
  assert(await taskDrawer.getByText("模型配置 6", { exact: true }).isVisible(), `[${tag}] provider blocker count is not actionable`);
  assert(await taskDrawer.getByText("系统正在处理失败项，并会自动续接剩余 2 项。", { exact: true }).isVisible(), `[${tag}] mixed failed/pending state has no system-owned recovery explanation`);
  assert((await taskDrawer.getByRole("button", { name: /继续执行/ }).count()) === 0, `[${tag}] generic continue action bypasses a failure blocker`);
  const settingsAction = taskDrawer.getByRole("button", { name: "打开模型设置" });
  await settingsAction.waitFor();
  assert((await taskDrawer.getByRole("button", { name: /已修复.*重试|继续执行/ }).count()) === 0, `[${tag}] technical recovery requires a manual continuation`);
  const settingsBox = await settingsAction.boundingBox();
  assert(settingsBox && settingsBox.x >= 0 && settingsBox.x + settingsBox.width <= page.viewportSize().width, `[${tag}] blocker action overflows drawer: ${JSON.stringify(settingsBox)}`);
  await settingsAction.click();
  assert(await page.evaluate(() => window.__settingsTab) === "endpoints", `[${tag}] provider action did not target endpoint/API-key settings`);
  await page.getByText("API 端点", { exact: true }).waitFor();
  assert(await page.getByText("API 端点", { exact: true }).isVisible(), `[${tag}] endpoint settings page did not render`);
  await page.locator("header button").first().click();
  await taskActivity.waitFor();
  await taskActivity.click();
  const reopenedTaskDrawer = page.locator('[data-testid="workspace-auxiliary-pane"][data-pane-kind="tasks"]');
  await reopenedTaskDrawer.waitFor();
  assert((await reopenedTaskDrawer.getByRole("button", { name: /已修复.*重试|继续执行/ }).count()) === 0, `[${tag}] reopened task activity exposes manual technical recovery`);
  await reopenedTaskDrawer.getByRole("button", { name: "关闭任务活动" }).click();
  await reopenedTaskDrawer.waitFor({ state: "detached" });

  const sessionRows = sidebar.locator("[data-session-row]");
  assert((await sessionRows.count()) >= 10, `[${tag}] sidebar does not expose at least 10 sessions in the fixture`);
  const rowHeights = await sessionRows.evaluateAll((rows) => rows.map((row) => row.getBoundingClientRect().height));
  assert(rowHeights.every((height) => height <= 50), `[${tag}] sidebar row exceeds the 50px density contract: ${JSON.stringify(rowHeights)}`);

  assert(await conversation.getByText("check failed", { exact: true }).isVisible(), `[${tag}] failed command reason is hidden`);
  const compactCommand = conversation.getByRole("button", { name: /命令.*npm test/ });
  await compactCommand.waitFor();
  const commandHeight = await compactCommand.evaluate((element) => element.getBoundingClientRect().height);
  assert(commandHeight <= 30, `[${tag}] compact command exceeds 30px: ${commandHeight}`);
  assert((await page.getByTitle(/规范工作台/).count()) === 0, `[${tag}] specification workbench remains`);
  assert((await page.getByRole("button", { name: /规范|计划/ }).count()) === 0, `[${tag}] specification or plan button remains`);
  for (const label of ["我的画像", "进化审查", "能力评测", "资源中心", "AI Coding OS"]) {
    assert((await header.getByRole("button", { name: label }).count()) === 0, `[${tag}] ${label} remains in workspace toolbar`);
  }
  assert((await sidebar.getByRole("button", { name: "设置", exact: true }).count()) === 1, `[${tag}] settings entry missing from session rail`);
  assert((await header.getByRole("button", { name: "设置", exact: true }).count()) === 0, `[${tag}] duplicate settings entry in header`);
  assert((await page.getByText("拆任务", { exact: true }).count()) === 0, `[${tag}] decomposition UI remains`);

  const expandedWidth = await conversation.evaluate((element) => element.getBoundingClientRect().width);
  await sidebar.getByRole("button", { name: "收起会话侧栏" }).click();
  await sidebar.waitFor({ state: "detached" });
  assert((await header.getByRole("button", { name: "展开会话侧栏" }).count()) === 1, `[${tag}] restore control missing after collapse`);
  assert((await header.getByRole("button", { name: "设置", exact: true }).count()) === 1, `[${tag}] collapsed rail lost settings entry`);
  const collapsedWidth = await conversation.evaluate((element) => element.getBoundingClientRect().width);
  assert(collapsedWidth > expandedWidth, `[${tag}] conversation did not reclaim sidebar width: ${expandedWidth} -> ${collapsedWidth}`);
  const collapsedOverflow = await page.evaluate(() => ({ width: innerWidth, scrollWidth: document.documentElement.scrollWidth }));
  assert(collapsedOverflow.scrollWidth <= collapsedOverflow.width, `[${tag}] collapsed workspace horizontal overflow: ${JSON.stringify(collapsedOverflow)}`);
  await page.screenshot({ path: path.join(artifactDir, `${tag}-collapsed.png`), fullPage: true });

  await page.reload({ waitUntil: "domcontentloaded" });
  await waitForAppBoot(page, page.getByRole("main", { name: "会话窗口" }), {
    label: `[${tag}] workspace shell after reload`,
  });
  assert((await page.getByRole("complementary", { name: "会话列表" }).count()) === 0, `[${tag}] collapsed state did not persist across reload`);
  await page.getByRole("banner", { name: "会话工具栏" }).getByRole("button", { name: "展开会话侧栏" }).click();
  await page.getByRole("complementary", { name: "会话列表" }).waitFor();
  assert((await page.getByRole("button", { name: "新建会话", exact: true }).count()) === 1, `[${tag}] restored sidebar changed the single new-session entry contract`);
  await page.reload({ waitUntil: "domcontentloaded" });
  await waitForAppBoot(page, page.getByRole("complementary", { name: "会话列表" }), {
    label: `[${tag}] restored sidebar after reload`,
  });
  assert((await page.getByRole("complementary", { name: "会话列表" }).getByRole("button", { name: "收起会话侧栏" }).count()) === 1, `[${tag}] expanded state did not persist across reload`);
  await page.screenshot({ path: path.join(artifactDir, `${tag}.png`), fullPage: true });
}

// Audit actual rendered text, compositing translucent CSS backgrounds and colors.
async function assertUi3Contrast(page, selector, label) {
  const result = await page.locator(selector).evaluate((root) => {
    const parse = (css) => {
      const parts = css.match(/^rgba?\(([^)]+)\)$/)?.[1].split(",").map(Number);
      if (!parts || parts.some((part) => !Number.isFinite(part))) throw new Error(`Unsupported color: ${css}`);
      return [parts[0], parts[1], parts[2], parts[3] ?? 1];
    };
    const over = (top, bottom) => top.slice(0, 3).map((channel, i) => channel * top[3] + bottom[i] * (1 - top[3]));
    const luminance = (rgb) => rgb.reduce((sum, channel, i) => {
      const c = channel / 255;
      return sum + [0.2126, 0.7152, 0.0722][i] * (c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4);
    }, 0);
    const failures = [];
    let checked = 0;
    for (const element of [root, ...root.querySelectorAll("*")]) {
      const inputText = element.matches("input:not([type]), input[type=text], textarea");
      const text = inputText ? element.value || element.placeholder : [...element.childNodes]
        .filter((node) => node.nodeType === Node.TEXT_NODE).map((node) => node.textContent).join("").trim();
      if (!text || !element.checkVisibility({ checkVisibilityCSS: true, checkOpacity: true })) continue;
      const layers = [];
      for (let parent = element; parent; parent = parent.parentElement) {
        const style = getComputedStyle(parent);
        if (style.backgroundImage !== "none") throw new Error(`Unsupported background for ${text}`);
        layers.unshift({ bg: parse(style.backgroundColor), opacity: Number(style.opacity) });
        if (layers[0].bg[3] === 1 && layers[0].opacity === 1) break;
      }
      const fg = parse(getComputedStyle(element, inputText && !element.value ? "::placeholder" : null).color);
      let background = [255, 255, 255];
      const groupBackgrounds = layers.map(({ bg, opacity }) => {
        const under = background;
        const surface = over(bg, under);
        background = over([...surface, opacity], under);
        return { surface, under, opacity };
      });
      let foreground = over(fg, groupBackgrounds.at(-1).surface);
      for (const { opacity, under } of groupBackgrounds.reverse()) foreground = over([...foreground, opacity], under);
      const a = luminance(foreground);
      const b = luminance(background);
      const ratio = (Math.max(a, b) + 0.05) / (Math.min(a, b) + 0.05);
      checked++;
      if (ratio < 4.5) failures.push(`${text.slice(0, 90)}: ${ratio.toFixed(2)}:1`);
    }
    return { checked, failures };
  });
  assert(result.checked > 0 && result.failures.length === 0,
    `${label}: ${result.checked} text elements checked; ${result.failures.join("; ")}`);
  console.log(`UI-3 ${label}: ${result.checked} text elements at or above 4.5:1`);
}

async function assertUi3Surface(locator, token) {
  const colors = await locator.evaluate(async (element, token) => {
    const probe = document.createElement("span");
    // Void inputs cannot render child nodes, so resolve the inherited token on a sibling.
    probe.style.backgroundColor = getComputedStyle(element).getPropertyValue(token).trim();
    element.after(probe);
    const expected = getComputedStyle(probe).backgroundColor;
    probe.remove();
    getComputedStyle(element).backgroundColor;
    await Promise.allSettled(element.getAnimations().map((animation) => animation.finished));
    return { actual: getComputedStyle(element).backgroundColor, expected };
  }, token);
  assert(colors.actual === colors.expected && colors.expected !== "rgba(0, 0, 0, 0)",
    `${token}: expected ${colors.expected}, got ${colors.actual}`);
}

async function run() {
  await rm(artifactDir, { recursive: true, force: true });
  await mkdir(artifactDir, { recursive: true });
  const vite = spawn(process.execPath, [viteCli, "--host", "127.0.0.1", "--port", String(port), "--strictPort"], {
    cwd: root,
    stdio: ["ignore", "pipe", "pipe"],
    env: { ...process.env, NO_COLOR: "1" },
    detached: process.platform !== "win32",
  });
  let browser;
  let page;
  const pageErrors = [];
  try {
    await waitForServer(vite);
    const executablePath = await firstBrowser();
    browser = await chromium.launch({ executablePath, headless: true, args: ["--disable-gpu", "--no-sandbox"] });
    page = await browser.newPage({ viewport: { width: 1366, height: 768 }, reducedMotion: "reduce" });
    page.on("pageerror", (error) => pageErrors.push(error.stack ?? String(error)));

    await assertWorkspace(page, "wide-workspace");
    await page.getByRole("banner", { name: "会话工具栏" }).getByRole("button", { name: "变更 · 1 个文件" }).click();
    const localGitDrawer = page.getByText("本地 Git", { exact: true });
    await localGitDrawer.waitFor();
    await page.getByTestId("git-changes-file-list").getByRole("button", { name: "查看 src/example.ts 差异" }).click();
    await page.getByText("export const sample = 2;", { exact: true }).waitFor();
    const toolbar = page.getByRole("banner", { name: "会话工具栏" });
    const changes = '[data-pane-kind="git"]';
    const delivery = '[data-pane-kind="delivery"]';
    for (const theme of ["light", "dark"]) {
      await page.evaluate((theme) => document.documentElement.setAttribute("data-theme", theme), theme);
      await page.mouse.move(0, 0);
      await assertUi3Surface(toolbar, "--panel");
      await assertUi3Surface(toolbar.locator(".ui3-project-chip"), "--panel");
      await assertUi3Surface(page.locator(changes), "--panel");
      const selectedRow = page.getByRole("button", { name: "查看 src/example.ts 差异" });
      await assertUi3Surface(selectedRow.locator(".."), "--sel");
      await assertUi3Surface(page.getByRole("combobox", { name: "切换本地分支" }), "--side");
      await assertUi3Contrast(page, '[aria-label="会话工具栏"]', `${theme} header`);
      await assertUi3Contrast(page, changes, `${theme} changes`);
      await page.screenshot({ path: path.join(artifactDir, `ui3-${theme}-changes.png`), fullPage: true });
      const workInfo = toolbar.getByRole("button", { name: "更多会话操作" });
      await workInfo.click();
      await toolbar.getByRole("button", { name: "工作区信息" }).click();
      await toolbar.getByText("codex/repo-owned-specs", { exact: true }).waitFor();
      await assertUi3Surface(toolbar.locator(".ui3-workspace-info"), "--panel");
      await assertUi3Contrast(page, '.ui3-workspace-info', `${theme} workspace info`);
      await page.screenshot({ path: path.join(artifactDir, `ui3-${theme}-workspace-info.png`), fullPage: true });
      await page.keyboard.press("Escape");
      await toolbar.getByText("repository-owned-intent", { exact: true }).dblclick();
      const titleInput = toolbar.getByRole("textbox");
      await assertUi3Surface(titleInput, "--side");
      await assertUi3Contrast(page, '[aria-label="会话工具栏"]', `${theme} rename input`);
      await titleInput.press("Escape");
      const checks = page.getByRole("button", { name: "检查", exact: true });
      await checks.hover();
      await assertUi3Surface(checks, "--hover");
      await assertUi3Contrast(page, changes, `${theme} changes (hover)`);
      await checks.click();
      await page.locator(delivery).getByText("3373a69", { exact: true }).waitFor();
      await assertUi3Surface(page.locator(delivery), "--panel");
      await assertUi3Contrast(page, delivery, `${theme} checks`);
      await page.screenshot({ path: path.join(artifactDir, `ui3-${theme}-checks.png`), fullPage: true });
      await toolbar.getByRole("button", { name: "变更 · 1 个文件" }).click();
      await selectedRow.click();
      await page.getByText("export const sample = 2;", { exact: true }).waitFor();
    }
    assert((await page.getByRole("button", { name: /恢复 \d+/ }).count()) === 0, "unchanged checkpoints should not create a recovery action");
    await page.getByTitle("远程仓库（问题与拉取请求）").click();
    await page.getByText("Repository-owned specification", { exact: true }).click();
    assert(await page.getByText("Keep durable product intent in ordinary versioned repository files.", { exact: true }).isVisible(), "remote Issue detail missing");
    assert((await page.getByRole("button", { name: "创建为规范" }).count()) === 0, "remote Issue still converts to an app-owned specification");
    await page.screenshot({ path: path.join(artifactDir, "remote-issue.png"), fullPage: true });

    await page.setViewportSize({ width: 800, height: 700 });
    await assertWorkspace(page, "minimum-width-workspace");
    const overflow = await page.evaluate(() => ({ width: innerWidth, scrollWidth: document.documentElement.scrollWidth }));
    assert(overflow.scrollWidth <= overflow.width, `minimum-width workspace horizontal overflow: ${JSON.stringify(overflow)}`);
    await page.setViewportSize({ width: 390, height: 720 });
    await toolbar.getByRole("button", { name: "展开会话侧栏" }).waitFor();
    const title = await toolbar.getByText("repository-owned-intent", { exact: true }).boundingBox();
    assert(title?.width >= 40, `compact layout lost session title: ${JSON.stringify(title)}`);
    const menu = toolbar.getByRole("button", { name: "更多会话操作" });
    await menu.click();
    await toolbar.getByRole("button", { name: "工作区信息" }).click();
    const info = await toolbar.locator(".ui3-workspace-info").boundingBox();
    const shell = await toolbar.boundingBox();
    assert(shell && info && info.x >= shell.x && info.x + info.width <= shell.x + shell.width,
      `compact layout clips workspace details: ${JSON.stringify({ info, shell })}`);
    await page.keyboard.press("Escape");
    assert(await menu.evaluate(el => el === document.activeElement), "compact menu lost keyboard focus");
    await page.screenshot({ path: path.join(artifactDir, "compact-workspace.png") });
    assert(pageErrors.length === 0, `browser page errors: ${pageErrors.join(" | ")}`);

    const receipt = {
      status: "pass",
      browser: executablePath,
      surfaces: ["workspace-header", "task-activity-drawer", "actionable-provider-blockers", "dense-session-sidebar", "compact-tool-activity", "local-git-drawer", "github-delivery-status", "remote-issue-detail"],
      viewports: ["1366x768", "800x700 (configured minWidth)", "390x720"],
      artifact_dir: artifactDir,
      interactive_desktop: "project picker reached; final Open action blocked by macOS lock",
    };
    await writeFile(path.join(artifactDir, "receipt.json"), `${JSON.stringify(receipt, null, 2)}\n`);
    process.stdout.write(`${JSON.stringify(receipt, null, 2)}\n`);
  } catch (error) {
    if (page) {
      await page.screenshot({ path: path.join(artifactDir, "failure.png"), fullPage: true }).catch(() => {});
      await writeFile(path.join(artifactDir, "failure.html"), await page.content()).catch(() => {});
    }
    if (pageErrors.length > 0) process.stderr.write(`${pageErrors.join("\n")}\n`);
    throw error;
  } finally {
    await browser?.close();
    await stopServer(vite);
  }
}

run().catch((error) => {
  process.stderr.write(`repository-intent headless acceptance failed: ${error.stack ?? error}\n`);
  process.exitCode = 1;
});
