import { spawn } from "node:child_process";
import { mkdir, access } from "node:fs/promises";
import { chromium, managedShell } from "./managed-headless.mjs";
import path from "node:path";
const root = process.cwd();
const artifacts = path.join(root,".codefactory-cache/window-screenshots");
const port = 1469;
const url = `http://127.0.0.1:${port}/settled-turn-status-acceptance.html`;
const assert = (condition, message) => { if (!condition) throw new Error(message); };
let browser;
let log = "";
const server = spawn(process.execPath,["node_modules/vite/bin/vite.js","--host","127.0.0.1","--port",String(port),"--strictPort"],{cwd:root,stdio:["ignore","pipe","pipe"]});
server.stdout.on("data",data => {log += data;});
server.stderr.on("data",data => {log += data;});
try {
  await mkdir(artifacts,{recursive:true});
  let ready = false;
  for (let i=0;i<100;i++) {
    if (server.exitCode !== null) throw new Error(`Vite exited: ${log}`);
    try { if ((await fetch(url)).ok) {ready=true;break;} } catch {}
    await new Promise(resolve => setTimeout(resolve,200));
  }
  assert(ready,"Vite readiness timeout");
  let executablePath = managedShell ?? process.env.CODEFACTORY_CHROMIUM_PATH;
  if (!managedShell) for (const candidate of [chromium.executablePath(),...(process.platform === "win32" ? [path.join(process.env.ProgramFiles ?? "C:/Program Files", "Google/Chrome/Application/chrome.exe"), path.join(process.env["ProgramFiles(x86)"] ?? "C:/Program Files (x86)", "Microsoft/Edge/Application/msedge.exe")] : []),"/Applications/Google Chrome.app/Contents/MacOS/Google Chrome","/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge","/usr/bin/chromium","/usr/bin/google-chrome"]) {
    if (executablePath) break;
    try {await access(candidate); executablePath=candidate;break;} catch {}
  }
  assert(executablePath,"No installed browser found");
  browser = await chromium.launch({executablePath,headless:true,args:process.env.CI ? ["--no-sandbox"] : []});
  const scenarios = [["model", "model"], ["model-no-reset", "model"]];
  if (!process.argv.includes("--model-only")) scenarios.unshift(["stopped",null],["settled",null],["waiting","waiting_wake"],["running","running"]);
  for (const [theme,width] of [["light",1366],["dark",1366],["light",375],["dark",375]]) {
    for (const [scenario,expected] of scenarios) {
      const page = await browser.newPage({viewport:{width,height:768}});
      await page.goto(`${url}?theme=${theme}&case=${scenario}`);
      await page.getByText("合成回答").waitFor();
      const box = await page.getByText("合成回答").boundingBox();
      assert(box && box.y >= 0 && box.y + box.height <= 768,"answer is not on screen, so the page proves nothing");
      const strip = page.getByTestId("thin-state");
      if (expected === "model") {
        const status = page.getByTestId("inline-turn-status");
        await status.waitFor();
        const row = page.locator('aside [data-session-row="synthetic"]');
        const slot = row.locator('[data-session-slot]').and(row.getByRole('img', { name: '等模型', exact: true }));
        await slot.waitFor({ state: 'visible' });
        assert((await row.innerText()).trim() === '模型等待合成会话', 'sidebar must show only the session title');
        assert(await row.locator('.animate-spin, [aria-label="运行中"]').count() === 0, 'model wait falsely indicates execution');
        const metrics = await slot.evaluate(el => {
          const box = el.getBoundingClientRect();
          const rail = el.closest('.scrollbar-auto-hide');
          const right = rail.getBoundingClientRect().left + rail.clientLeft + rail.clientWidth;
          return {width: box.width, height: box.height, rightInset: right - box.right, children: el.childElementCount};
        });
        assert(metrics.width === 16 && metrics.height === 16 && metrics.rightInset === 16 && !metrics.children,
          `ordinary model wait must leave the right slot empty, without an action dot: ${JSON.stringify(metrics)}`);
        const content = await status.innerText();
        const phrases = ["充值后自动继续", "OpenRouter 缺少可用凭据"];
        if (scenario === "model") phrases.push("ChatGPT 订阅用量已达上限", "OpenAI 今日预算已用完", "自动尝试继续");
        else assert(!/最早|自动尝试继续|Invalid Date/.test(content), "model notice invented a recovery time");
        for (const phrase of phrases) assert(content.includes(phrase), `missing ${phrase}`);
        assert(await status.getByRole("button").count() === 0, "model notice offered a recovery button");
        assert(!/SUBSCRIPTION_QUOTA_CAP|DAILY_BUDGET_EXHAUSTED|QUOTA_EXCEEDED|CREDENTIAL_UNAVAILABLE/i.test(content), "raw failure code leaked");
        const bounds = await status.boundingBox();
        assert(bounds && bounds.y >= box.y + box.height && bounds.y + bounds.height <= 768, "model notice is outside the conversation viewport");
      } else if (expected) assert(await strip.getAttribute("data-thin-state") === expected,`${scenario} lost its status`);
      else {
        await page.getByTestId("settled-turn-status").waitFor();
        assert(await strip.count() === 0,"settled turn still claims it is running");
        assert(await page.getByRole("button",{name:"重置会话状态"}).count() === 0,"settled turn still offers reset");
      }
      assert(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth),`horizontal overflow at ${width}`);
      await page.screenshot({path:path.join(artifacts,`settled-turn-status-${scenario}-${theme}-${width}.png`),fullPage:true});
      await page.close();
    }
  }
  console.log("settled turn status headless acceptance passed");
} finally {
  await browser?.close();
  server.kill();
}
