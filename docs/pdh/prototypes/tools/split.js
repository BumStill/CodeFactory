// 按入口拆分原型：一个入口一张图。用法：node tools/split.js
const { chromium } = require('playwright');
const fs = require('fs'); const path = require('path');
const root = path.resolve(__dirname, '..');
const specs = [
 { src:'07-weekly-delivery', outs:[
   { out:'07a-weekly-im', title:'原型 07a · 周报触达 · IM', sub:'团队版发到项目群，管理层一页纸推送到私聊', blocks:[0,2], legend:{1:1,4:2,5:3} },
   { out:'07b-weekly-email', title:'原型 07b · 周报触达 · 邮件', sub:'业务方版由 PDH 专用邮箱发出，回复由 PDH 识别并更新事项', blocks:[1], legend:{2:1,3:2} } ]},
 { src:'09-risk-ppm', outs:[
   { out:'09a-risk-im', title:'原型 09a · 风险整改 · IM', sub:'PDH 在私聊里提出风险与整改方案，PM 在 IM 里批准；催办和进度播报也在 IM', blocks:[0,1,2], legend:{1:1,2:2} },
   { out:'09b-risk-ppm', title:'原型 09b · 风险整改 · PPM', sub:'风险与整改任务记在 PPM 原有的风险登记册里，PDH 面板挂在记录旁', blocks:[3], legend:{3:1,4:2,5:3,6:4} } ]},
 { src:'10-change-ppm', outs:[
   { out:'10a-change-email', title:'原型 10a · 变更驱动 · 邮件', sub:'业务方在邮件里提出范围外需求，抄送 PDH', blocks:[0], legend:{1:1} },
   { out:'10b-change-im', title:'原型 10b · 变更驱动 · IM', sub:'先问 PM 要不要立变更，再向申请人澄清、向评审人催表态', blocks:[1,2], legend:{2:1,3:2} },
   { out:'10c-change-ppm', title:'原型 10c · 变更驱动 · PPM', sub:'变更单在 PPM 原有的变更流程中起草，影响分析与方案对比在 PDH 面板', blocks:[3], legend:{4:1,5:2,6:3,7:4} } ]},
 { src:'12-scheduling-ppm', outs:[
   { out:'12a-scheduling-ppm', title:'原型 12a · 需求开发排期 · PPM', sub:'计划页里的概率化排期草案、约束识别与方案对比；写回 PPM 只作为提案', blocks:[0], legend:{2:1,3:2,4:3,5:4,6:5} },
   { out:'12b-scheduling-im', title:'原型 12b · 需求开发排期 · IM', sub:'排期会前私聊推送草案；一周后在研发群里用实际进度校准', blocks:[1,2], legend:{1:1,7:2} } ]},
 { src:'13-kickoff-ppm', outs:[
   { out:'13a-kickoff-im', title:'原型 13a · 项目启动 · IM', sub:'PDH 入群自我说明；接入进度和待确认事项私聊发给 PM', blocks:[0,1], legend:{1:1,2:2} },
   { out:'13b-kickoff-ppm', title:'原型 13b · 项目启动 · PPM', sub:'宪章、价值树、经验推荐与授权级别，PM 在两周内逐项确认', blocks:[2], legend:{3:1,4:2,5:3} } ]},
];
(async () => {
 const browser = await chromium.launch();
 for (const s of specs) {
  const page = await browser.newPage({ viewport:{ width:1440, height:900 } });
  await page.goto('file://' + path.join(root, s.src + '.html'));
  await page.evaluate(() => document.fonts.ready);
  for (const o of s.outs) {
   const html = await page.evaluate((o) => {
    document.querySelectorAll('body > .lab').forEach(l => { const w = document.createElement('div'); const nx = l.nextElementSibling; l.before(w); w.append(l, nx); });
    const blocks = [...document.querySelectorAll('.lab')].map(l => l.parentElement);
    const rects = blocks.map(b => b.getBoundingClientRect());
    const legend = {}; document.querySelectorAll('.legend span').forEach(sp => { legend[sp.querySelector('i').textContent.trim()] = sp.innerHTML.replace(/<i>.*?<\/i>/, ''); });
    const topPins = [...document.querySelectorAll('body > .pin')];
    const head = document.head.outerHTML;
    let bodyW = 0; const parts = [];
    for (const bi of o.blocks) {
      const b = blocks[bi], r = rects[bi];
      const clone = b.cloneNode(true);
      clone.querySelectorAll('.pin').forEach(p => { const n = p.textContent.trim(); if (o.legend[n]) p.textContent = o.legend[n]; else p.remove(); });
      clone.style.position = 'relative'; clone.style.width = r.width + 'px'; clone.style.flex = 'none';
      for (const p of topPins) {
        const n = p.textContent.trim(); if (!o.legend[n]) continue;
        const pr = p.getBoundingClientRect(); const cx = pr.left + pr.width/2, cy = pr.top + pr.height/2;
        if (cx < r.left - 16 || cx > r.right + 16 || cy < r.top - 16 || cy > r.bottom + 16) continue;
        const np = document.createElement('div'); np.className = 'pin'; np.textContent = o.legend[n];
        np.style.left = (pr.left - r.left) + 'px'; np.style.top = (pr.top - r.top) + 'px';
        clone.appendChild(np);
      }
      bodyW += r.width; parts.push(clone.outerHTML);
    }
    bodyW += 18 * (o.blocks.length - 1) + 48;
    const leg = Object.entries(o.legend).sort((a,b)=>a[1]-b[1]).map(([old, nu]) => `<span><i>${nu}</i>${legend[old]}</span>`).join('');
    return `<!doctype html><html lang="zh">${head}<body style="width:${Math.ceil(bodyW)}px">
<div class="shot-title"><b>${o.title}</b>${o.sub}</div>
<div style="display:flex;gap:18px;align-items:flex-start">${parts.join('\n')}</div>
<div class="legend">${leg}</div>
</body></html>`;
   }, o);
   fs.writeFileSync(path.join(root, o.out + '.html'), html);
   console.log('wrote', o.out);
  }
  await page.close();
 }
 await browser.close();
})();
