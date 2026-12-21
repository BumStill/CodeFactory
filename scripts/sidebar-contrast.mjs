// SPDX-License-Identifier: Apache-2.0
// Serialized into Chromium and WebView2; keep these functions self-contained.
export function sidebarGeometry(rail, row, title, slot, scrollport) {
  const bounds = rail.getBoundingClientRect();
  const left = scrollport?.left ?? bounds.left + rail.clientLeft;
  const right = scrollport?.right ?? left + rail.clientWidth;
  const leftInset = title.left - left;
  const rightInset = right - slot.right;
  const centerOffset = slot.top + slot.height / 2 - row.top - row.height / 2;
  // DOMRect positions may originate in binary32. Budget only the rounding of
  // the two measured positions, not CSS layout units or physical pixels.
  const roundoff = (a, b) => {
    const halfUlp = x => scrollport && Math.fround(x) === x ? 2 ** (Math.floor(Math.log2(Math.abs(x))) - 24) : 0;
    return halfUlp(a) + halfUlp(b) + Number.EPSILON * Math.max(16, Math.abs(a), Math.abs(b));
  };
  const centerRoundoff = roundoff(slot.top, row.top);
  return { leftInset, rightInset, centerOffset, roundoff: centerRoundoff, scrollportWidth: right - left,
    clientWidth: rail.clientWidth, outerWidth: bounds.width,
    height: row.height, slotWidth: slot.width, slotHeight: slot.height,
    fits: Math.abs(leftInset - 16) <= roundoff(title.left, left) && Math.abs(rightInset - 16) <= roundoff(slot.right, right) &&
      Math.abs(centerOffset) <= centerRoundoff && row.height === 40 && slot.width === 16 && slot.height === 16 };
}

export function inspectSidebarContrast() {
  const rows = [...document.querySelectorAll('[data-session-row]')];
  const search = document.querySelector('input[aria-label="搜索会话"]');
  const selected = rows.find(row => row.querySelector('[aria-current="page"]'));
  if (!search || !selected || !rows.length) throw new Error('Missing sidebar search or selected session');
  const rgb = css => {
    const match = css.match(/^rgba?\((\d+), (\d+), (\d+)(?:, ([\d.]+))?\)$/);
    if (!match) throw new Error(`Unsupported computed color: ${css}`);
    return [...match.slice(1, 4).map(Number), Number(match[4] ?? 1)];
  };
  const over = (front, back) => {
    const alpha = front[3] + back[3] * (1 - front[3]);
    if (!alpha) return [0, 0, 0, 0];
    return [...front.slice(0, 3).map((v, i) => (v * front[3] + back[i] * back[3] * (1 - front[3])) / alpha), alpha];
  };
  const luminance = channels => channels.slice(0, 3).map(v => v / 255)
    .map(v => v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4)
    .reduce((sum, v, i) => sum + v * [0.2126, 0.7152, 0.0722][i], 0);
  const measure = (element, label, pseudo, graphic) => {
    if (!element || !element.getClientRects().length || (!graphic && !pseudo && element !== search && !element.textContent.trim())) throw new Error(`Missing ${label}`);
    const layers = [];
    for (let node = element; node; node = node.parentElement) layers.unshift(getComputedStyle(node));
    const backdrop = layers.reduce((base, style) => {
      if (style.opacity !== '1' || style.backgroundImage !== 'none') throw new Error(`Unsupported background for ${label}`);
      return over(rgb(style.backgroundColor), base);
    }, [0, 0, 0, 0]);
    if (backdrop[3] !== 1) throw new Error(`Transparent background for ${label}`);
    const style = getComputedStyle(element, pseudo);
    const foreground = rgb(graphic ? getComputedStyle(graphic)[graphic.matches('circle') ? 'stroke' : 'backgroundColor'] : style.color);
    if (pseudo) foreground[3] *= Number(style.opacity);
    const light = luminance(over(foreground, backdrop));
    const dark = luminance(backdrop);
    return { label, ratio: (Math.max(light, dark) + 0.05) / (Math.min(light, dark) + 0.05) };
  };
  if (search.value || !search.placeholder) throw new Error('Search placeholder is not displayed');
  const samples = [measure(search, 'search placeholder', '::placeholder'), measure(search, 'search input text')];
  const searchBg = getComputedStyle(search.closest('label')).backgroundColor;
  for (const [index, row] of rows.entries()) {
    samples.push(measure(row.querySelector('[data-session-title]'), `row ${index + 1} title`));
    const slot = row.querySelector('[data-session-slot]');
    const graphic = slot.querySelector('circle, :scope > span');
    if (graphic) samples.push(measure(slot, `row ${index + 1} indicator`, null, graphic));
    if (row.textContent !== row.querySelector('[data-session-title]').textContent) throw new Error('Unexpected visible row metadata');
  }
  return { searchBg, selectedBg: getComputedStyle(selected).backgroundColor, samples };
}

export function assertSidebarContrast(metrics, theme) {
  const side = theme === 'light' ? 'rgb(243, 243, 241)' : 'rgb(20, 20, 22)';
  const selected = theme === 'light' ? 'rgb(230, 230, 226)' : 'rgb(42, 42, 47)';
  if (metrics.searchBg !== side || metrics.selectedBg !== selected) {
    throw new Error(`${theme}: expected search --side and selected --sel, got ${metrics.searchBg} and ${metrics.selectedBg}`);
  }
  for (const { label, ratio } of metrics.samples) {
    if (!(ratio >= 4.5)) throw new Error(`${theme}: ${label} contrast ${ratio.toFixed(2)}:1 is below 4.5:1`);
  }
  return Math.min(...metrics.samples.map(sample => sample.ratio));
}
