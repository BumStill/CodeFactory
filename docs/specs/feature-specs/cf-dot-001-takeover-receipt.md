# CF-DOT-001 后台订阅派单接手回执

状态：后台代码已接入，分层验证通过；锁屏整链未验收，not live。

- 交接：调度方显式提供候选源码、测试和旧回执。原隔离工作树未恢复到执行挂载；原件和旧工作树不动。按授权在当前隔离挂载继续。主线基线 `f1ca7674a`；开工时未发现同一任务已有 PR。
- 实现：现有 `create_and_send` 内部协议支持 `subscription_only: true`，要求稳定 `client_request_id`，拒绝模型覆盖。新会话固定在 ChatGPT 登录订阅路由，不写全局设置。周上限取 80% 与既有周上限中较低者，五小时保留原配置；近线保护为提前 2 个百分点，使用来源可信、未跨重置且未过期的读数。持久发送记录在 POST 前拒绝已发送且未确认的请求，以及请求摘要相同的再次发送。普通派单入口、UI、菜单、设置项和界面文案不变。
- 验证：真实 Node CLI 与产品专用 Unix socket 对接记录型 host（11 项）；内存 SQLite 恢复与写前栅栏（32 项，含三项准入契约）；派单桥接回归（26 项）；会话物化相关回归（7 项）；本地 ChatGPT SSE 解析（1 项）；付费路由前置拒绝（1 项，模拟端点收到 0 个请求）；`pnpm build` 通过。以上不等于完整桌面验收，未发送真实模型请求、未读取真实凭据、未写真实设置或数据库。
- 发布门禁：需要使用隔离桌面实例、合成配额和模拟模型网络，实测锁屏状态下 CLI→派单→固定新会话→本地模拟响应；再断言重复请求只产生一个初始发送，失败/旧读数/近线没有重试与付费回退。现有 socket 夹具替换了桌面 host，无法为这一门禁出证。不得用真实账号或已安装生产实例替代。
- 当前门禁证据：`pnpm exec vitest run src/lib/desktopDispatch.test.ts src/App.dispatch-lifetime.test.tsx` 返回 0（26 项通过）。`CXD-003` 场景映射通过只读验证；`git add -- docs/testing/scenario-registry.json` 被 M302 拒绝（仓库信任根暂存受限），映射保留在当前工作树，未绕过门禁。`node scripts/verify-dispatch-bridge-headless.mjs` 返回 1：Chrome 在 macOS Mach bootstrap 启动时报 `Permission denied (1100)`，未运行浏览器断言。该夹具本身也不能替代隔离桌面锁屏整链。需要调度方提供受支持的场景注册交付路径及可运行隔离桌面验收的执行宿主；在取得验收证据前不推送、不合并、不发布。
- 独立产品缺陷：同一任务续接未恢复原隔离挂载；详见本地 `cf-dot-001-resume-blocker.md`，不纳入此功能交付。
