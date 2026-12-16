// SPDX-License-Identifier: Apache-2.0
import test from 'node:test';
import assert from 'node:assert/strict';
import { sidebarGeometry } from './sidebar-contrast.mjs';

for (const scale of [1, 1.25, 1.5]) {
  test(`center at scale ${scale} rejects one physical pixel in either direction`, () => {
    const rail = {clientLeft: 0, clientWidth: 266, getBoundingClientRect: () => ({left: 0, width: 272})};
    const row = {top: 40 / scale, height: 40};
    const measure = pixels => sidebarGeometry(rail, row, {left: 16}, {
      right: 250, width: 16, height: 16, top: row.top + 12 + pixels / scale,
    });
    const aligned = measure(0);
    assert.equal(aligned.fits, true, JSON.stringify(aligned));
    for (const delta of [-1, 1, 0.000001]) assert.equal(measure(delta).fits, false);
  });
}

test('WebView2 fractional scrollport and rounded rects preserve physical pixel negatives', () => {
  for (const scale of [1, 1.25, 1.5]) {
    const right = scale === 1.25 ? 266.4 : 266;
    const rail = {clientLeft: 0, clientWidth: 266, getBoundingClientRect: () => ({left: 0, width: 272})};
    const row = {top: Math.fround(120.1), height: 40};
    const slot = {right: Math.fround(right - 16), top: Math.fround(132.1), width: 16, height: 16};
    const measure = (dx = 0, dy = 0) => sidebarGeometry(rail, row, {left: 16}, {...slot, right: slot.right + dx, top: slot.top + dy}, {left: 0, right});
    assert.equal(measure().fits, true, JSON.stringify(measure()));
    for (const pixel of [-1, 1]) {
      assert.equal(measure(pixel / scale).fits, false);
      assert.equal(measure(0, pixel / scale).fits, false);
    }
  }
});

for (const [mode, width] of [['overlay',272], ['classic',266], ['wide gutter',255]]) {
  test(mode, () => {
    const rail = { clientLeft: 0, clientWidth: width, getBoundingClientRect: () => ({left: 8, right: 280}) };
    const row = { top: 20, height: 40 };
    const title = { left: 24 };
    const slot = { right: 8 + width - 16, top: 32, width: 16, height: 16 };
    const measure = () => sidebarGeometry(rail, row, title, slot);
    assert.equal(measure().rightInset, 16);
    assert.equal(measure().fits, true);
    for (const [obj,key] of [[title,'left'],[slot,'right'],[slot,'width'],[slot,'height'],[slot,'top'],[row,'height']]) {
      obj[key]++;
      assert.equal(measure().fits, false, key);
      obj[key]--;
    }
  });
}
