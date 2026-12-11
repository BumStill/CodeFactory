const { chromium } = require('playwright');
const path = require('path');
(async () => {
  const files = process.argv.slice(2);
  const browser = await chromium.launch();
  for (const f of files) {
    const page = await browser.newPage({ deviceScaleFactor: 2, viewport: { width: 1440, height: 900 } });
    await page.goto('file://' + path.resolve(f));
    await page.evaluate(() => document.fonts.ready);
    await page.waitForTimeout(500);
    const dims = await page.evaluate(() => ({ w: document.body.scrollWidth, h: document.body.scrollHeight }));
    await page.setViewportSize({ width: dims.w, height: dims.h });
    await page.screenshot({ path: f.replace(/\.html$/, '.png') });
    await page.close();
    console.log('shot', f, dims);
  }
  await browser.close();
})();
