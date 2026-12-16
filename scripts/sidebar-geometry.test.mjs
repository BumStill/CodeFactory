// SPDX-License-Identifier: Apache-2.0
import test from 'node:test';
import assert from 'node:assert/strict';
import { sidebarGeometry } from './sidebar-contrast.mjs';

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
