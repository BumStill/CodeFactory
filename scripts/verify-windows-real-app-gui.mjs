#!/usr/bin/env node
// SPDX-License-Identifier: Apache-2.0
import assert from "node:assert/strict";
import { mkdir, writeFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { sidebarGeometry, inspectSidebarContrast, assertSidebarContrast } from "./sidebar-contrast.mjs";

const endpoint = process.env.TAURI_DRIVER_URL ?? "http://127.0.0.1:4444";
const application = process.env.CODEFACTORY_M326_REAL_APP ?? process.env.CODEFACTORY_ACCEPTANCE_APP;
const realGreeting = Boolean(process.env.CODEFACTORY_M326_REAL_APP);
const webviewUserDataFolder = process.env.WEBVIEW2_USER_DATA_FOLDER;
const evidenceDir = process.env.EVIDENCE_DIR ?? path.resolve(".codefactory-cache/m296-windows-real-app-gui");
const scale = process.env.CODEFACTORY_ACCEPTANCE_SCALE ?? "1";
const menuRole = process.env.CF033_ROLE;
const maxAttempts = menuRole ? 1 : Number(process.env.MAX_ATTEMPTS ?? "2");

// Serialized into Chromium and WebView2; keep browser inspection helpers self-contained.
export function inspectUsageDetailReadability(selector = '[data-testid="context-usage-detail-portal"]') {
  const isChainVisible = (start) => {
    for (let node = start; node && node.nodeType === 1; node = node.parentElement) {
      const s = getComputedStyle(node);
      if (s.display === "none" || s.visibility === "hidden" || s.visibility === "collapse" || Number(s.opacity) <= 0) {
        return false;
      }
    }
    return true;
  };
  const effectiveClipBox = (start) => {
    const clip = { left: 0, top: 0, right: window.innerWidth, bottom: window.innerHeight };
    for (let node = start; node && node !== document.documentElement; node = node.parentElement) {
      const s = getComputedStyle(node);
      if (s.display === "inline") continue;
      const clipsX = s.overflowX !== "visible";
      const clipsY = s.overflowY !== "visible";
      if (!clipsX && !clipsY) continue;
      const r = node.getBoundingClientRect();
      const bl = parseFloat(s.borderLeftWidth) || 0;
      const bt = parseFloat(s.borderTopWidth) || 0;
      const br = parseFloat(s.borderRightWidth) || 0;
      const bb = parseFloat(s.borderBottomWidth) || 0;
      const sbX = Math.max(0, node.offsetWidth - node.clientWidth - bl - br);
      const sbY = Math.max(0, node.offsetHeight - node.clientHeight - bt - bb);
      const innerLeft = r.left + bl;
      const innerTop = r.top + bt;
      const innerRight = r.right - br - sbX;
      const innerBottom = r.bottom - bb - sbY;
      if (clipsX) {
        clip.left = Math.max(clip.left, innerLeft);
        clip.right = Math.min(clip.right, innerRight);
      }
      if (clipsY) {
        clip.top = Math.max(clip.top, innerTop);
        clip.bottom = Math.min(clip.bottom, innerBottom);
      }
    }
    return clip;
  };
  const el = document.querySelector(selector);
  if (!el) return { found: false, selector };
  const rect = el.getBoundingClientRect();
  const cs = getComputedStyle(el);
  const elBl = parseFloat(cs.borderLeftWidth) || 0;
  const elBt = parseFloat(cs.borderTopWidth) || 0;
  const elBr = parseFloat(cs.borderRightWidth) || 0;
  const elBb = parseFloat(cs.borderBottomWidth) || 0;
  const elSbX = Math.max(0, el.offsetWidth - el.clientWidth - elBl - elBr);
  const elSbY = Math.max(0, el.offsetHeight - el.clientHeight - elBt - elBb);
  const ancestorClip = effectiveClipBox(el.parentElement);
  const elClip = {
    left: Math.max(ancestorClip.left, rect.left + elBl),
    top: Math.max(ancestorClip.top, rect.top + elBt),
    right: Math.min(ancestorClip.right, rect.right - elBr - elSbX),
    bottom: Math.min(ancestorClip.bottom, rect.bottom - elBb - elSbY),
  };
  const walker = document.createTreeWalker(el, NodeFilter.SHOW_TEXT);
  const clippedTexts = [];
  let visibleTextCount = 0;
  while (walker.nextNode()) {
    const node = walker.currentNode;
    const text = (node.textContent || "").trim();
    if (!text) continue;
    const parent = node.parentElement;
    if (!parent || parent.closest("svg")) continue;
    if (!isChainVisible(parent)) continue;
    const range = document.createRange();
    range.selectNodeContents(node);
    const tr = range.getBoundingClientRect();
    if (tr.width <= 0 || tr.height <= 0) {
      clippedTexts.push({ text, reason: "zero-rect" });
      continue;
    }
    visibleTextCount += 1;
    const nodeClip = effectiveClipBox(parent);
    const clip = {
      left: Math.max(elClip.left, nodeClip.left),
      top: Math.max(elClip.top, nodeClip.top),
      right: Math.min(elClip.right, nodeClip.right),
      bottom: Math.min(elClip.bottom, nodeClip.bottom),
    };
    const pcs = getComputedStyle(parent);
    const parentTruncated =
      (pcs.display !== "inline" && pcs.overflowX !== "visible" && parent.scrollWidth > parent.clientWidth + 1) ||
      (pcs.display !== "inline" && pcs.overflowY !== "visible" && parent.scrollHeight > parent.clientHeight + 1);
    if (
      parentTruncated ||
      tr.top < clip.top - 1 ||
      tr.bottom > clip.bottom + 1 ||
      tr.left < clip.left - 1 ||
      tr.right > clip.right + 1
    ) {
      clippedTexts.push({
        text,
        parentTruncated,
        textRect: { top: tr.top, bottom: tr.bottom, left: tr.left, right: tr.right },
        clip,
      });
    }
  }
  return {
    found: true,
    selector,
    width: rect.width,
    height: rect.height,
    visibleWidth: Math.max(0, elClip.right - elClip.left),
    visibleHeight: Math.max(0, elClip.bottom - elClip.top),
    left: rect.left,
    top: rect.top,
    right: rect.right,
    bottom: rect.bottom,
    clientWidth: el.clientWidth,
    scrollWidth: el.scrollWidth,
    clientHeight: el.clientHeight,
    scrollHeight: el.scrollHeight,
    visible: isChainVisible(el),
    text: (el.innerText || "").trim(),
    visibleTextCount,
    clippedTexts,
  };
}

export function assertUsageDetailReadable(metrics, label = "usage-detail") {
  assert(metrics?.found, `${label}: usage detail popover was not rendered`);
  assert(metrics.visible, `${label}: usage detail popover is hidden`);
  assert(
    metrics.width >= 180 && metrics.height >= 80 && metrics.visibleWidth >= 170 && metrics.visibleHeight >= 70,
    `${label}: usage detail popover height/width collapsed or clipped by ancestor (box=${metrics.width}x${metrics.height}, visible=${metrics.visibleWidth}x${metrics.visibleHeight})`,
  );
  assert(
    metrics.scrollHeight <= metrics.clientHeight + 1 && metrics.scrollWidth <= metrics.clientWidth + 1,
    `${label}: usage detail popover content clipped by scroll bounds (scroll ${metrics.scrollWidth}x${metrics.scrollHeight} > client ${metrics.clientWidth}x${metrics.clientHeight})`,
  );
  assert(
    metrics.visibleTextCount >= 3 && metrics.text.includes("当前上下文"),
    `${label}: usage detail popover missing readable context usage text (${JSON.stringify(metrics.text.slice(0, 80))})`,
  );
  assert.equal(
    metrics.clippedTexts.length,
    0,
    `${label}: usage detail popover clipped text glyphs: ${JSON.stringify(metrics.clippedTexts.slice(0, 3))}`,
  );
}

export function inspectTextUnclippedInContainer({ containerSelector, expectedSubstring }) {
  const isChainVisible = (start) => {
    for (let node = start; node && node.nodeType === 1; node = node.parentElement) {
      const s = getComputedStyle(node);
      if (s.display === "none" || s.visibility === "hidden" || s.visibility === "collapse" || Number(s.opacity) <= 0) {
        return false;
      }
    }
    return true;
  };
  const container = document.querySelector(containerSelector);
  if (!container) return { found: false, reason: "missing-container", containerSelector, expectedSubstring };
  const walker = document.createTreeWalker(container, NodeFilter.SHOW_TEXT);
  let targetNode = null;
  let fallbackNode = null;
  while (walker.nextNode()) {
    const cur = walker.currentNode;
    if ((cur.textContent || "").includes(expectedSubstring)) {
      if (!fallbackNode) fallbackNode = cur;
      if (cur.parentElement && isChainVisible(cur.parentElement)) {
        targetNode = cur;
        break;
      }
    }
  }
  const chosen = targetNode ?? fallbackNode;
  if (!chosen || !chosen.parentElement) {
    return { found: false, reason: "missing-text", containerSelector, expectedSubstring };
  }
  const el = chosen.parentElement;
  const range = document.createRange();
  range.selectNodeContents(chosen);
  const tr = range.getBoundingClientRect();
  const clip = { left: 0, top: 0, right: window.innerWidth, bottom: window.innerHeight };
  for (let node = el; node && node !== document.documentElement; node = node.parentElement) {
    const ns = getComputedStyle(node);
    if (ns.display === "inline") continue;
    const clipsX = ns.overflowX !== "visible";
    const clipsY = ns.overflowY !== "visible";
    if (!clipsX && !clipsY) continue;
    const nr = node.getBoundingClientRect();
    const bl = parseFloat(ns.borderLeftWidth) || 0;
    const bt = parseFloat(ns.borderTopWidth) || 0;
    const br = parseFloat(ns.borderRightWidth) || 0;
    const bb = parseFloat(ns.borderBottomWidth) || 0;
    const sbX = Math.max(0, node.offsetWidth - node.clientWidth - bl - br);
    const sbY = Math.max(0, node.offsetHeight - node.clientHeight - bt - bb);
    if (clipsX) {
      clip.left = Math.max(clip.left, nr.left + bl);
      clip.right = Math.min(clip.right, nr.right - br - sbX);
    }
    if (clipsY) {
      clip.top = Math.max(clip.top, nr.top + bt);
      clip.bottom = Math.min(clip.bottom, nr.bottom - bb - sbY);
    }
  }
  return {
    found: true,
    containerSelector,
    expectedSubstring,
    visible: isChainVisible(el),
    textRect: { left: tr.left, top: tr.top, right: tr.right, bottom: tr.bottom, width: tr.width, height: tr.height },
    clip,
  };
}

export function assertTextUnclipped(metrics, label = "container-text") {
  assert(metrics?.found, `${label}: expected text ${JSON.stringify(metrics?.expectedSubstring)} not found (${metrics?.reason})`);
  assert(metrics.visible, `${label}: text element is hidden`);
  const { textRect, clip } = metrics;
  assert(
    textRect.width > 0 && textRect.height >= 10,
    `${label}: text rect collapsed (${textRect.width}x${textRect.height})`,
  );
  assert(
    textRect.top >= clip.top - 1 &&
      textRect.bottom <= clip.bottom + 1 &&
      textRect.left >= clip.left - 1 &&
      textRect.right <= clip.right + 1,
    `${label}: text clipped inside container (text=${JSON.stringify(textRect)}, clip=${JSON.stringify(clip)})`,
  );
}

export function inspectModelLabelReadability(buttonSelector = 'button[aria-label^="选择下一回合模型"]') {
  const isChainVisible = (start) => {
    for (let node = start; node && node.nodeType === 1; node = node.parentElement) {
      const s = getComputedStyle(node);
      if (s.display === "none" || s.visibility === "hidden" || s.visibility === "collapse" || Number(s.opacity) <= 0) {
        return false;
      }
    }
    return true;
  };
  const button = document.querySelector(buttonSelector);
  if (!button) return { found: false, buttonSelector };
  const br = button.getBoundingClientRect();
  const bcs = getComputedStyle(button);
  const bBl = parseFloat(bcs.borderLeftWidth) || 0;
  const bBt = parseFloat(bcs.borderTopWidth) || 0;
  const bBr = parseFloat(bcs.borderRightWidth) || 0;
  const bBb = parseFloat(bcs.borderBottomWidth) || 0;
  const walker = document.createTreeWalker(button, NodeFilter.SHOW_TEXT);
  let textNode = null;
  let fallbackNode = null;
  while (walker.nextNode()) {
    const cur = walker.currentNode;
    if (!(cur.textContent || "").trim()) continue;
    if (cur.parentElement?.closest("svg")) continue;
    if (!fallbackNode) fallbackNode = cur;
    if (cur.parentElement && isChainVisible(cur.parentElement)) {
      textNode = cur;
      break;
    }
  }
  const chosen = textNode ?? fallbackNode;
  if (!chosen || !chosen.parentElement) {
    return { found: false, reason: "missing-label-text", buttonSelector };
  }
  const labelEl = chosen.parentElement;
  const text = (chosen.textContent || "").trim();
  const range = document.createRange();
  range.selectNodeContents(chosen);
  const tr = range.getBoundingClientRect();
  const clip = {
    left: Math.max(0, br.left + bBl),
    top: Math.max(0, br.top + bBt),
    right: Math.min(window.innerWidth, br.right - bBr),
    bottom: Math.min(window.innerHeight, br.bottom - bBb),
  };
  for (let node = labelEl; node && node !== document.documentElement; node = node.parentElement) {
    const ns = getComputedStyle(node);
    if (ns.display === "inline") continue;
    const clipsX = ns.overflowX !== "visible";
    const clipsY = ns.overflowY !== "visible";
    if (!clipsX && !clipsY) continue;
    const nr = node.getBoundingClientRect();
    const bl = parseFloat(ns.borderLeftWidth) || 0;
    const bt = parseFloat(ns.borderTopWidth) || 0;
    const brw = parseFloat(ns.borderRightWidth) || 0;
    const bbw = parseFloat(ns.borderBottomWidth) || 0;
    const sbX = Math.max(0, node.offsetWidth - node.clientWidth - bl - brw);
    const sbY = Math.max(0, node.offsetHeight - node.clientHeight - bt - bbw);
    if (clipsX) {
      clip.left = Math.max(clip.left, nr.left + bl);
      clip.right = Math.min(clip.right, nr.right - brw - sbX);
    }
    if (clipsY) {
      clip.top = Math.max(clip.top, nr.top + bt);
      clip.bottom = Math.min(clip.bottom, nr.bottom - bbw - sbY);
    }
  }
  return {
    found: true,
    buttonSelector,
    text,
    visible: isChainVisible(labelEl),
    buttonClientWidth: button.clientWidth,
    buttonScrollWidth: button.scrollWidth,
    labelClientWidth: labelEl.clientWidth,
    labelScrollWidth: labelEl.scrollWidth,
    textRect: { left: tr.left, top: tr.top, right: tr.right, bottom: tr.bottom, width: tr.width, height: tr.height },
    clip,
  };
}

export function assertModelLabelReadable(metrics, label = "model-label") {
  assert(metrics?.found, `${label}: model picker button or label not found (${metrics?.reason ?? "missing-button"})`);
  assert(metrics.visible, `${label}: model label is hidden`);
  assert(metrics.text.length >= 2, `${label}: model label text too short (${JSON.stringify(metrics.text)})`);
  assert(
    metrics.labelClientWidth >= 24 && metrics.labelScrollWidth <= metrics.labelClientWidth + 1,
    `${label}: model label truncated or too narrow (text=${JSON.stringify(metrics.text)}, clientWidth=${metrics.labelClientWidth}, scrollWidth=${metrics.labelScrollWidth})`,
  );
  assert(
    metrics.buttonScrollWidth <= metrics.buttonClientWidth + 1,
    `${label}: model button horizontally clipped (clientWidth=${metrics.buttonClientWidth}, scrollWidth=${metrics.buttonScrollWidth})`,
  );
  const { textRect, clip } = metrics;
  assert(
    textRect.left >= clip.left - 1 &&
      textRect.right <= clip.right + 1 &&
      textRect.top >= clip.top - 1 &&
      textRect.bottom <= clip.bottom + 1,
    `${label}: model label glyphs clipped (text=${JSON.stringify(textRect)}, clip=${JSON.stringify(clip)})`,
  );
}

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

async function waitFor(session, script, label, timeoutMs = 15_000) {
  const deadline = Date.now() + timeoutMs;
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

// Runs in the rendered browser, not against declared CSS or screenshot pixels.
function inspectUpdateContrast(surface) {
  const entry = document.querySelector('#workspace-session-sidebar > .update-entry');
  const panel = document.querySelector('#update-panel');
  const token = (root, name) => {
    const probe = document.createElement('span');
    probe.style.backgroundColor = `var(--${name})`;
    root.append(probe);
    const color = getComputedStyle(probe).backgroundColor;
    probe.remove();
    return color;
  };
  const rgb = css => {
    const m = css.match(/^rgba?\((\d+), (\d+), (\d+)(?:, ([\d.]+))?\)$/);
    if (!m) throw new Error(`Unsupported computed color: ${css}`);
    return [...m.slice(1, 4).map(Number), Number(m[4] ?? 1)];
  };
  const over = (f, b) => {
    const a = f[3] + b[3] * (1 - f[3]);
    return a ? [...f.slice(0, 3).map((v, i) => (v * f[3] + b[i] * b[3] * (1 - f[3])) / a), a] : [0, 0, 0, 0];
  };
  const luminance = color => color.slice(0, 3).map(v => v / 255)
    .map(v => v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4)
    .reduce((sum, v, i) => sum + v * [0.2126, 0.7152, 0.0722][i], 0);
  const expected = [[entry, surface === 'row' ? 'side' : surface === 'hover' ? 'hover' : 'sel']];
  if (surface !== 'row') {
    expected.push([panel, 'panel'], [panel.querySelector('[aria-label="发版说明"]'), 'panel']);
    if (surface === 'hover-action-0') expected.push([panel.querySelector('footer button:first-child'), 'hover']);
    if (surface === 'hover-action-1') expected.push([panel.querySelector('footer button.primary'), 'update-primary-hover']);
  }
  const surfaces = expected.map(([el, name]) => ({
    token: name, expected: token(el, name), actual: getComputedStyle(el).backgroundColor,
  }));
  const text = [];
  for (const root of surface === 'row' ? [entry] : [entry, panel]) {
    const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
    while (walker.nextNode()) {
      const node = walker.currentNode;
      if (!node.textContent.trim()) continue;
      const el = node.parentElement;
      const chain = [];
      for (let p = el; p; p = p.parentElement) chain.unshift(getComputedStyle(p));
      const background = chain.reduce((base, style) => {
        if (style.opacity !== '1' || style.backgroundImage !== 'none') throw new Error('Cannot measure layered update text');
        return over(rgb(style.backgroundColor), base);
      }, [0, 0, 0, 0]);
      if (background[3] !== 1) throw new Error('Update text has no opaque background');
      const fg = luminance(over(rgb(getComputedStyle(el).color), background));
      const bg = luminance(background);
      text.push({ text: node.textContent.trim(), ratio: (Math.max(fg, bg) + 0.05) / (Math.min(fg, bg) + 0.05) });
    }
  }
  return { surfaces, text };
}

async function checkUpdateContrast(session, theme, state) {
  const { surfaces, text } = await execute(session, `return (${inspectUpdateContrast})(arguments[0])`, [state]);
  assert(text.length >= (state === 'row' ? 1 : 5), `${theme}/${state}: missing text`);
  for (const { token, expected, actual } of surfaces) assert.equal(actual, expected, `${theme}/${state}: expected --${token}`);
  for (const sample of text) assert(sample.ratio >= 4.5, `${theme}/${state}: ${sample.text} has ${sample.ratio.toFixed(2)}:1 contrast`);
  return { theme, state, minimum: Math.min(...text.map(sample => sample.ratio)), text };
}

async function hoverElement(session, selector) {
  const origin = await command('POST', `/session/${session}/element`, { using: 'css selector', value: selector });
  await command('POST', `/session/${session}/actions`, { actions: [{ type: 'pointer', id: 'mouse', parameters: { pointerType: 'mouse' }, actions: [{ type: 'pointerMove', duration: 0, origin, x: 0, y: 0 }] }] });
}

// Exercise the production composer and ring together, not the isolated M296 controls.
async function verifyComposerRing(session, url, theme) {
  const route = `/session/${session}`;
  const shell = '[data-testid="workspace-composer-shell"]';
  const ring = `${shell} [data-testid="context-usage-ring"]`;
  const input = `${shell} textarea`;
  const detail = '[data-testid="context-usage-detail-portal"]';
  const draft = '保留草稿';
  const actions = (source) => command('POST', `${route}/actions`, { actions: [source] });
  const keys = (...values) => actions({ type: 'key', id: 'cf031-keys', actions: [
    ...values.map(value => ({ type: 'keyDown', value })),
    ...values.reverse().map(value => ({ type: 'keyUp', value })),
  ] });
  const clickPoint = async (selector, fraction = 0.5) => {
    const point = await execute(session, `
      const el = document.querySelector(arguments[0]);
      const r = el.getBoundingClientRect();
      const x = Math.floor(r.left + r.width * arguments[1]), y = Math.floor(r.top + r.height / 2);
      return { x, y, hit: el.contains(document.elementFromPoint(x, y)) };
    `, [selector, fraction]);
    assert(point.hit, `${selector} obscured at ${point.x},${point.y}`);
    await actions({ type: 'pointer', id: 'cf031-mouse', parameters: { pointerType: 'mouse' }, actions: [
      { type: 'pointerMove', origin: 'viewport', duration: 0, x: point.x, y: point.y },
      { type: 'pointerDown', button: 0 }, { type: 'pointerUp', button: 0 },
    ] });
    return point;
  };
  const checkFocus = async (selector) => waitFor(session,
    `return document.activeElement === document.querySelector('${selector}')`, `focus on ${selector}`);
  const openAndDismiss = async (label) => {
    await waitFor(session, `
      const panel = document.querySelector('${detail}');
      return document.querySelector('${ring}')?.getAttribute('aria-expanded') === 'true' &&
        panel?.getBoundingClientRect().width > 0 && panel.contains(document.activeElement);
    `, `cf031 ${label} opens and focuses usage detail`);
    const detailReadability = await execute(session, `return (${inspectUsageDetailReadability})(arguments[0])`, [detail]);
    assertUsageDetailReadable(detailReadability, `cf031-${theme}-${label}`);
    await screenshot(session, `cf031-${theme}-${label}`);
    await keys('\uE00C'); // Escape
    await waitFor(session, `return !document.querySelector('${detail}') &&
      document.querySelector('${ring}')?.getAttribute('aria-expanded') === 'false'`, 'detail closed');
    await checkFocus(ring);
    assert(await execute(session, `return document.querySelector('${input}').value === arguments[0] &&
      !document.querySelector('[data-message-role="user"], ${shell} button[aria-label="停止后续生成"]')`, [draft]),
      'ring interaction must preserve the draft without submitting');
  };
  await command('POST', `${route}/window/rect`, { width: 1280, height: 800 });
  await command('POST', `${route}/url`, { url: `${url.split('?')[0]}?cf031&theme=${theme}` });
  await waitFor(session, `return document.documentElement.dataset.theme === '${theme}' &&
    document.querySelector('${ring}')?.getAttribute('aria-label')?.includes('42%') &&
    document.querySelector('${input}:enabled') && window.innerWidth >= 1024`, 'wide active workspace');
  await clickPoint(input);
  await checkFocus(input);
  for (const char of draft) await keys(char);
  await waitFor(session, `return document.querySelector('${input}').value === '${draft}'`, 'typed draft');
  const samples = [];
  for (const width of [1280, 800]) {
    if (width === 800) {
      await clickPoint(input);
      await checkFocus(input);
      await command('POST', `${route}/window/rect`, { width, height: 700 });
      await waitFor(session, 'return window.innerWidth < 1024', 'narrow workspace');
    }
    await checkFocus(input);
    const geometry = await execute(session, `
      const hint = document.querySelector('${shell} [data-testid="composer-shortcut-hint"]');
      const r = document.querySelector('${ring}').getBoundingClientRect();
      const card = document.querySelector('${shell} [data-testid="message-input-control-row"]').getBoundingClientRect();
      const bar = document.querySelector('${shell} [data-testid="composer-utility-toolbar"]');
      const model = bar.querySelector('button[aria-label^="选择下一回合模型"]').getBoundingClientRect();
      const centerDelta = Math.abs((r.top + r.bottom - model.top - model.bottom) / 2);
      return { width: innerWidth, dpr: devicePixelRatio, hidden: getComputedStyle(hint).display === 'none',
        inside: bar.contains(document.querySelector('${ring}')) && r.top >= card.top && r.bottom <= card.bottom &&
          r.left >= model.right && r.right <= card.right && centerDelta <= 2, centerDelta };
    `);
    assert(geometry.hidden && geometry.inside, `cf031 ${theme}: ${JSON.stringify(geometry)}`);
    await screenshot(session, `cf031-${theme}-${width}-focused`);
    const point = await clickPoint(ring);
    await openAndDismiss(`${width}-center`);
    await clickPoint(input);
    await checkFocus(input);
    const edge = await clickPoint(ring, 0.85);
    await openAndDismiss(`${width}-edge`);
    samples.push({ ...geometry, point, edge });
  }
  for (const [label, key] of [['enter', '\uE007'], ['space', '\uE00D']]) {
    await clickPoint(input);
    await checkFocus(input);
    // Follow the real V6 toolbar order from the editor without programmatically focusing the ring.
    for (const next of ['button[aria-label="附加文件"]', 'button[aria-label^="选择下一回合模型"]']) {
      await keys('\uE004');
      await checkFocus(`${shell} ${next}`);
    }
    await keys('\uE004');
    await checkFocus(ring);
    await keys(key);
    await openAndDismiss(label);
  }
  return { case: `cf031-workspace-ring-${theme}`, status: 'pass', samples };
}

async function runAcceptance() {
  const menu = menuRole && await import('../tests/windows-menu-session.mjs');
  const config = menu && await menu.preflight({ application, endpoint, webviewUserDataFolder, evidenceDir });
  const created = await command("POST", "/session", {
    capabilities: { alwaysMatch: { browserName: "wry", "tauri:options": { application, webviewOptions: { userDataFolder: webviewUserDataFolder } } } },
  });
  const session = created.sessionId;
  if (!session) throw new DriverFailure(`tauri-driver returned no session id: ${JSON.stringify(created)}`);
  const results = [];
  try {
    if (menu) {
      return [await menu.runMenuSession(config, {
        execute: (script, args) => execute(session, script, args),
        command: (route, body) => command('POST', `/session/${session}${route}`, body),
        screenshot: name => screenshot(session, name),
      })];
    }
    if (realGreeting && await execute(session, `return !!document.querySelector('main[aria-label="M296 Windows real app GUI"]')`)) {
      throw new AssertionFailure("M326 requires the production chat window, not the synthetic acceptance UI");
    }
    if (realGreeting) {
      await waitFor(session, `return !!document.querySelector('button[aria-label="新建会话"]')`, "production session sidebar");
      await execute(session, `document.querySelector('button[aria-label="新建会话"]').click()`);
      await waitFor(session, `return !!document.querySelector('textarea')`, "new conversation composer");
      await execute(session, `
        const forbidden = /无法自动继续|接续中断回合/;
        const scan = () => { if (forbidden.test(document.body.innerText)) window.__m326Forbidden = true; };
        new MutationObserver(scan).observe(document.body, { subtree: true, childList: true, characterData: true });
        scan();
        const t = document.querySelector('textarea');
        Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value').set.call(t, '你好');
        t.dispatchEvent(new Event('input', { bubbles: true }));
      `);
      await waitFor(session, `const b = document.querySelector('button[aria-label="发送"]'); return b && !b.disabled`, "enabled send button");
      await execute(session, `document.querySelector('button[aria-label="发送"]').click()`);
      const outcome = await waitFor(session, `
        if (window.__m326Forbidden) return 'forbidden';
        const inputs = document.querySelectorAll('[data-message-role="user"]');
        const replied = Array.from(document.querySelectorAll('[data-message-role="assistant"][data-message-final="true"]')).some(el => {
          const text = el.innerText.trim();
          return text && !/没有可用模型|模型不可用|请求失败|调用失败|MODEL_UNAVAILABLE/.test(text);
        });
        return inputs.length === 1 && inputs[0].innerText.trim() === '你好' && replied && !document.querySelector('button[aria-label="停止后续生成"]') ? 'reply' : null;
      `, "settled greeting from the real provider", 120_000);
      assert.equal(outcome, "reply", "fresh conversation showed a false interruption");
      await screenshot(session, "m326-fresh-greeting");
      return [{ case: "m326-real-app-fresh-greeting", status: "pass" }];
    }
    results.push({ case: "m326-real-app-fresh-greeting", status: "needs-real-machine", reason: "Run this verifier with CODEFACTORY_M326_REAL_APP pointing to the installed candidate and an available model." });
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
      const detailReadability = await execute(session, `return (${inspectUsageDetailReadability})('[data-testid="context-usage-detail-portal"]')`);
      assertUsageDetailReadable(detailReadability, `usage-ring-${viewport.name}`);
      await screenshot(session, `usage-ring-${viewport.name}`);
      await execute(session, "document.querySelector('[data-testid=\"context-usage-ring\"]')?.click()");
      assert.equal(await execute(session, "return document.querySelector('[data-testid=\"context-usage-detail-portal\"]') === null"), true, "usage detail did not close");
      results.push({ case: `usage-ring-${viewport.name}`, status: "pass" });
    }

    await execute(session, "[...document.querySelectorAll('button')].find((b)=>b.textContent?.includes('打开合成项目'))?.click()");
    await waitFor(session, "return document.querySelector('[data-testid=\"project-state\"]')?.textContent?.includes('项目已打开')", "synthetic project");
    await waitFor(session, "return document.querySelector('[data-testid=\"m325-ended-fixture\"]')?.textContent?.includes('会话已结束，结果已保留')", "M325 ended session with stale active snapshot");
    assert.equal(await execute(session, "return document.querySelector('[data-testid=\"m325-ended-fixture\"] [data-testid=\"inline-turn-status\"]') === null"), true, "M325 stale snapshot must not show an active turn");
    const endedReadabilityBefore = await execute(session, `return (${inspectTextUnclippedInContainer})(arguments[0])`, [{
      containerSelector: '[data-testid="m325-ended-fixture"]',
      expectedSubstring: "会话已结束，结果已保留",
    }]);
    assertTextUnclipped(endedReadabilityBefore, "m325-ended-stale-snapshot");
    await screenshot(session, "m325-ended-stale-snapshot");
    results.push({ case: "m325-ended-stale-snapshot", status: "pass" });
    const attachmentOpened = await execute(session, "const b=document.querySelector('[data-testid=\"m296-add-synthetic-attachments\"]'); if(!b)return false; b.click(); return true;");
    assert.equal(attachmentOpened, true, "add attachment entry was not available");
    await waitFor(session, "return document.body.innerText.includes('image.png') && document.body.innerText.includes('40mb.bin')", "synthetic attachments");
    const endedReadabilityAfter = await execute(session, `return (${inspectTextUnclippedInContainer})(arguments[0])`, [{
      containerSelector: '[data-testid="m325-ended-fixture"]',
      expectedSubstring: "会话已结束，结果已保留",
    }]);
    assertTextUnclipped(endedReadabilityAfter, "attachments-picker-ended-notice");
    await screenshot(session, "attachments-picker");
    results.push({ case: "attachments-picker-image-and-40mb", status: "pass" });
    results.push({ case: "whole-window-native-drop", status: "needs-real-machine", reason: "GitHub-hosted Windows has no reliable UI Automation file-drag source; release-installed verification remains assigned to the orchestrator." });

    await execute(session, "const t=document.querySelector('textarea'); if(!t)return false; const setter=Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype,'value').set; setter.call(t,'运行合成主路径'); t.dispatchEvent(new Event('input',{bubbles:true})); return true;");
    await execute(session, "const b=[...document.querySelectorAll('button')].find((el)=>`${el.getAttribute('aria-label')||''} ${el.getAttribute('title')||''}`.includes('发送')); b?.click()");
    await waitFor(session, "return document.querySelector('[aria-label=\"助手回复\"]')?.textContent?.includes('合成端点回复')", "synthetic reply");
    assert.equal(await execute(session, "return document.body.innerText.includes('正在做')"), false, "settled synthetic turn still displayed 正在做");
    await screenshot(session, "primary-path-settled");
    results.push({ case: "project-message-reply-settled", status: "pass" });

    await execute(session, `document.querySelector('[data-testid="ui-refresh-open"]').click()`);
    const composer = '[data-testid="message-input-control-row"]';
    for (const [theme, panel, ink, submitBackground] of [
      ["light", "rgb(255, 255, 255)", "rgb(110, 110, 115)", "rgb(29, 29, 31)"],
      ["dark", "rgb(32, 32, 35)", "rgb(156, 156, 163)", "rgb(236, 236, 238)"],
    ]) {
      await execute(session, `
        const root = document.documentElement;
        const controls = document.querySelector(arguments[1]);
        // Flush both styles so WebView2 starts the color transitions before
        // getAnimations() takes the snapshot. Assert exact final colors below.
        controls.getBoundingClientRect();
        root.dataset.theme = arguments[0];
        controls.getBoundingClientRect();
        return Promise.all(controls.getAnimations({ subtree: true })
          .filter(animation => animation.transitionProperty === 'color' || animation.transitionProperty === 'background-color')
          .map(animation => animation.finished));
      `, [theme, composer]);
      for (const state of ["idle", "running"]) {
        if (state === "running") {
          await execute(session, `
            const t = document.querySelector('textarea');
            Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value').set.call(t, 'Composer verification');
            t.dispatchEvent(new Event('input', { bubbles: true }));
          `);
          await waitFor(session, `const b = document.querySelector('button[aria-label="发送"]'); return b && !b.disabled`, "enabled composer send");
          await execute(session, `document.querySelector('button[aria-label="发送"]').click()`);
          await waitFor(session, `return document.querySelector('[data-testid="ui-refresh-message"]')?.textContent === 'Composer verification'`, "composer payload");
        }
        const metrics = await execute(session, `
          const card = document.querySelector(arguments[0]);
          if (!card) return null;
          const toolbar = card.querySelector('[role="toolbar"]');
          const controls = Array.from(toolbar.querySelectorAll('button'));
          // V6 centers the circular submit action beside taller hit targets.
          const centers = controls.map(b => {
            const rect = b.getBoundingClientRect();
            return rect.top + rect.height / 2;
          });
          const submit = controls.at(-1);
          return { panel: getComputedStyle(card).backgroundColor, radius: getComputedStyle(card).borderRadius,
            noOverflow: toolbar.scrollWidth <= toolbar.clientWidth + 1,
            ink: controls.map(b => getComputedStyle(b).color),
            backgrounds: controls.map(b => getComputedStyle(b).backgroundColor),
            circular: getComputedStyle(submit).borderRadius === '50%' && submit.offsetWidth === submit.offsetHeight,
            actions: controls.map(b => (b.getAttribute('aria-label') || '').split('：')[0]),
            aligned: Math.max(...centers) - Math.min(...centers) <= 1,
          };
        `, [composer]);
        const clear = "rgba(0, 0, 0, 0)";
        assert.deepEqual(metrics, { panel, radius: "18px", noOverflow: true, ink: [ink, ink, ink, panel],
          backgrounds: [clear, clear, clear, submitBackground], circular: true, aligned: true,
          actions: ["附加文件", "选择下一回合模型", "会话权限", state === "idle" ? "发送" : "停止后续生成"] });
        const modelReadability = await execute(session, `return (${inspectModelLabelReadability})('${composer} button[aria-label^="选择下一回合模型"]')`);
        assertModelLabelReadable(modelReadability, `ui-r1-r2-${theme}-${state}-model`);
        await screenshot(session, `ui-r1-r2-${theme}-${state}`);
      }
      await execute(session, `document.querySelector('button[aria-label="停止后续生成"]').click()`);
      await waitFor(session, `return !!document.querySelector('button[aria-label="发送"]:disabled')`, "composer stopped and cleared");
    }
    results.push({ case: "ui-r1-r2-composer-light-dark-idle-running", status: "pass" });
    await execute(session, `document.querySelector('[data-testid="ui2-sidebar-open"]').click()`);
    const windowRect = await command("GET", `/session/${session}/window/rect`);
    const frameHeight = windowRect.height - await execute(session, "return innerHeight");
    await command("POST", `/session/${session}/window/rect`, { width: 1200, height: 900 + frameHeight });
    const sidebarContrast = [];
    for (const theme of ["light", "dark"]) {
      const metrics = await execute(session, `
        document.documentElement.dataset.theme = arguments[0];
        const rows = [...document.querySelectorAll('[data-session-row]')];
        const rail = rows[0]?.closest('.scrollbar-auto-hide');
        if (!rail) return null;
        const bounds = rail.getBoundingClientRect();
        const failures = [];
        const measure = ${sidebarGeometry};
        return { count: rows.length, failures, height: innerHeight, groups: [...rail.querySelectorAll('section')].map(el => el.getAttribute('aria-label')),
          fits: rows.every(el => {
            const title = el.querySelector('[data-session-title]');
            const slot = el.querySelector('[data-session-slot]')?.getBoundingClientRect();
            if (!title || !slot) { failures.push({id: el.dataset.sessionRow, missing: !title ? 'title' : 'slot'}); return false; }
            const style = getComputedStyle(title);
            const list = el.closest('ul').getBoundingClientRect();
            const inset = getComputedStyle(rail);
            const scrollport = {left: list.left - parseFloat(inset.paddingLeft), right: list.right + parseFloat(inset.paddingRight)};
            const geometry = measure(rail, el.getBoundingClientRect(), title.getBoundingClientRect(), slot, scrollport);
            const fits = geometry.fits && el.textContent === title.textContent && el.scrollWidth <= el.clientWidth + 1 &&
              style.fontSize === '15px' && style.lineHeight === '22px' && style.textOverflow === 'ellipsis' &&
              style.whiteSpace === 'nowrap' && title.scrollHeight <= title.clientHeight + 1;
            if (!fits) failures.push({id: el.dataset.sessionRow, ...geometry, font: style.fontSize, line: style.lineHeight,
              overflow: style.textOverflow, whitespace: style.whiteSpace, titleOnly: el.textContent === title.textContent,
              width: [el.clientWidth, el.scrollWidth], titleHeight: [title.clientHeight, title.scrollHeight]});
            return fits;
          }),
          visible: rows.filter(el => {const box=el.getBoundingClientRect(); return box.top>=bounds.top && box.bottom<=bounds.bottom;}).length,
          bg: getComputedStyle(rail.parentElement).backgroundColor };
      `, [theme]);
      assert(metrics && metrics.count === 22 && metrics.fits, `UI-R8: expected 22 single-line 40px rows with 15/22px titles and centered 16px receipt slots: ${JSON.stringify(metrics)}`);
      assert(metrics.height >= 900 && metrics.visible >= 16, `UI-R8: sidebar density ${JSON.stringify(metrics)}`);
      assert.deepEqual(metrics.groups, []);
      assert.equal(metrics.bg, theme === "light" ? "rgb(243, 243, 241)" : "rgb(20, 20, 22)");
      const measured = await execute(session, `return (${inspectSidebarContrast})()`);
      sidebarContrast.push({ theme, minimum: assertSidebarContrast(measured, theme) });
      await screenshot(session, `ui-r3-sidebar-${theme}`);
    }
    results.push({ case: "ui-r3-r8-grouped-sidebar-light-dark", status: "pass", contrast: sidebarContrast });
    await execute(session, `document.querySelector('[data-testid="ui2-sidebar-close"]').click()`);
    await command("POST", `/session/${session}/window/rect`, { width: 800, height: 600 });
    await execute(session, `document.querySelector('[data-testid="ui4-open"]').click()`);
    const step = '[data-tool-status="done"] button[aria-expanded]';
    const log = '[role="region"][aria-label="操作详情"]';
    for (const theme of ["light", "dark"]) {
      await execute(session, `document.documentElement.dataset.theme = arguments[0]`, [theme]);
      await waitFor(session, `return document.querySelector('[data-testid="inline-turn-status"]')?.innerText === '正在想下一步…'`, "plain running status");
      assert.equal(await execute(session, `const b = document.querySelector(arguments[0]); return b?.getAttribute('aria-expanded') === 'false' && b.innerText.includes('67 通过') && !document.querySelector(arguments[1]);`, [step, log]), true, "test summary must start collapsed");
      await screenshot(session, `ui4-${theme}-collapsed-running`);
      await execute(session, `document.querySelector(arguments[0]).click()`, [step]);
      await waitFor(session, `const log = document.querySelector('[role="region"][aria-label="操作详情"]'); return log && log.clientHeight <= 192 && log.scrollHeight > log.clientHeight && log.textContent.includes('日志结束');`, "bounded full log");
      assert.equal(await execute(session, `const answer = document.querySelector('[data-message-row="ui4-result"] [data-segment="final"]'); return !!answer && answer.getBoundingClientRect().bottom <= window.innerHeight;`), true, "the conclusion must remain in view");
      await screenshot(session, `ui4-${theme}-expanded`);
      await execute(session, `document.querySelector(arguments[0]).click(); document.querySelector('[data-testid="ui4-wait"]').click();`, [step]);
      await waitFor(session, `const text = document.querySelector('[data-testid="inline-turn-status"]')?.innerText ?? ''; return text.includes('暂停：现在没有可用的模型') && text.includes('充值后自动继续');`, "plain unavailable notice");
      await screenshot(session, `ui4-${theme}-waiting`);
      await execute(session, `document.querySelector('[data-testid="ui4-wait"]').click();`);
    }
    results.push({ case: "ui-r5-r6-r8-process-and-status-light-dark", status: "pass" });
    const contrast = [];
    const url = await execute(session, "return location.href");
    for (const theme of ["light", "dark"]) {
      await command("POST", `/session/${session}/url`, { url: `${url.split("?")[0]}?ui5&theme=${theme}` });
      await waitFor(session, `return !!document.querySelector('#workspace-session-sidebar > .update-entry')`, "UI-5 sidebar update row");
      const layout = await execute(session, `
        const sidebar = document.querySelector('#workspace-session-sidebar');
        const notice = sidebar.lastElementChild;
        const bounds = notice.getBoundingClientRect();
        const header = document.querySelector('header[aria-label="会话工具栏"]').getBoundingClientRect();
        return { collapsed: notice.getAttribute('aria-expanded') === 'false' && !document.querySelector('#update-panel'),
          oneRow: bounds.height === 40 && notice.scrollHeight <= notice.clientHeight,
          belowHeader: bounds.top >= header.bottom,
          atBottom: sidebar.getBoundingClientRect().bottom - bounds.bottom < 12 };
      `);
      assert.deepEqual(layout, { collapsed: true, oneRow: true, belowHeader: true, atBottom: true });
      await hoverElement(session, 'header[aria-label="会话工具栏"]');
      contrast.push(await checkUpdateContrast(session, theme, 'row'));
      await screenshot(session, `ui-r7-r8-${theme}-row`);
      await execute(session, `document.querySelector('#workspace-session-sidebar > .update-entry').click()`);
      await waitFor(session, `
        const panel = document.querySelector('#update-panel');
        const row = document.querySelector('#workspace-session-sidebar > .update-entry');
        return row.getAttribute('aria-expanded') === 'true' && panel && getComputedStyle(panel).opacity === '1'
          && panel.querySelector('h3')?.textContent === '修复启动崩溃' && panel.querySelector('li strong')?.textContent === '更稳定'
          && panel.querySelector('blockquote')?.textContent.includes('保留本地记录')
          && panel.querySelector('pre code')?.textContent.includes('update-ready')
          && panel.querySelector('footer button:first-child')?.textContent === '稍后'
          && panel.querySelector('footer button.primary')?.textContent === '更新并重启';
      `, "UI-5 formatted release notes");
      contrast.push(await checkUpdateContrast(session, theme, 'open'));
      await screenshot(session, `ui-r7-r8-${theme}-notes`);
      for (const [selector, state] of [
        ['#workspace-session-sidebar > .update-entry', 'hover'],
        ['#update-panel footer button:first-child', 'hover-action-0'],
        ['#update-panel footer button.primary', 'hover-action-1'],
      ]) {
        await hoverElement(session, selector);
        await waitFor(session, `return document.querySelector('${selector}').matches(':hover')`, `UI-5 ${state}`);
        contrast.push(await checkUpdateContrast(session, theme, state));
        await screenshot(session, `ui-r7-r8-${theme}-${state}`);
      }
      await execute(session, `document.querySelector('#update-panel footer button:first-child').click()`);
      await waitFor(session, `return !document.querySelector('#update-panel') &&
        document.querySelector('#workspace-session-sidebar > .update-entry[aria-expanded="false"]')?.textContent.includes('99.5.0')`, "UI-5 later closes only the panel");
      await execute(session, `document.querySelector('#workspace-session-sidebar > .update-entry').click()`);
      await waitFor(session, `return document.querySelector('#update-panel h3')?.textContent === '修复启动崩溃'`, "UI-5 update can be reopened");
    }
    results.push({ case: "ui-r7-r8-sidebar-update-light-dark", status: "pass", contrast });
    for (const theme of ["light", "dark"]) {
      results.push(await verifyComposerRing(session, url, theme));
    }
    return results;
  } catch (error) {
    await screenshot(session, `failure-${error instanceof DriverFailure ? "driver" : "assertion"}`).catch(() => {});
    if (error instanceof DriverFailure || error instanceof AssertionFailure) throw error;
    throw new AssertionFailure(error instanceof Error ? error.message : String(error));
  } finally {
    await command("DELETE", `/session/${session}`).catch(() => {});
  }
}

const isDirectRun = process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isDirectRun) {
  assert(application, "CODEFACTORY_ACCEPTANCE_APP is required");
  assert(webviewUserDataFolder, "WEBVIEW2_USER_DATA_FOLDER is required");
  await mkdir(evidenceDir, { recursive: true });
  let lastError;
  for (let attempt = 1; attempt <= maxAttempts; attempt += 1) {
    try {
      const results = await runAcceptance();
      const receipt = { status: menuRole ? "collected" : "pass", scale, attempt, results };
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
}

