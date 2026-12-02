# M296：在 GitHub windows-latest 上跑真实 app 界面验收（Windows 真机替代）

## 背景（用户 2026-11-27 拍板：先做方案 1，不行再考虑自托管 Windows runner）
- Windows 上的界面问题（用量圈乱跳 M295、拖文件不进附件 M289）目前只能靠用户手测发现。
- 现有 CI：`ci.yml`、`scenario-execution.yml`、`unattended-long-task-nightly.yml` 有 windows-latest，但只跑单测/后台场景；真实 app GUI 验收 `lock-independent-desktop-acceptance.yml` 的 `remote-real-app-gui` 只在 macos-latest。

## 规格（放到 `docs/specs/feature-specs/m296-windows-real-app-gui.md`）
- R1：新增 windows-latest 作业：构建与发布一致的 Windows 版 CodeFactory（可复用 release.yml 的 Windows 构建步骤/缓存），启动真实 app（WebView2），用 Tauri 官方 WebDriver（tauri-driver + 与 WebView2 版本匹配的 msedgedriver）驱动界面。使用隔离的数据目录/HOME 与合成模型端点，不碰任何真实凭据。
- R2：缩放矩阵：100% / 125% / 150%（优先真实系统缩放；做不到时用 `WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=--force-device-scale-factor=…` 并在规格写明与真机的差异）。窗口尺寸含常见与窄窗口。
- R3：首批验收用例（每个用例都截图，失败也截图）：
  a) M295 用量圈：点击前后圈的屏幕坐标不变（容差 ≤1px），详情框出现且完整在窗口内，再点收起；
  b) M289 附件：通过「添加附件」入口加入一张合成图片与一个 40MB 文件，出现在附件栏；整窗拖放用 Tauri 拖放事件或 Windows UI Automation 尽力自动化，做不到可靠时明确标为「需真机」并说明原因；
  c) 基础主路径：打开项目、发一条消息（合成端点回复）、看到回复，会话结束后不显示「正在做」（与 M293 对齐）。
- R4：截图与日志上传为 CI artifact，命名包含用例与缩放；在 job summary 里列出每个用例结果与截图链接，编排方能直接查看。
- R5：触发条件：改动涉及前端/窗口/附件/Tauri 配置的 PR（按 scenario 映射或路径过滤）以及每次发版前；先作为非必需检查运行至少 5 次稳定后，再在 PR 中提议纳入必需检查（纳入由编排方决定，不在本 PR 直接改 ruleset）。
- R6：稳定性：每个用例有超时与一次重试；区分「app 启动失败/驱动失败」与「断言失败」，前者不得静默当通过。

## 约束
- 新增/修改 `.github/workflows/*` 属信任根：本 PR 授权修改，scenario-gate 会因此失败，编排方用 gate-dance 合并；不要为绕过门禁改 validator。
- 改文件只用 edit_file / write_file；场景缺口只追加 `docs/testing/scenario-mappings.json`；不碰凭据、settings.json、其他会话 PR，不动任何 merge-queue: hold 标签。规格文件在工作区外，用 bash cat 只读查看。
- 本地（macOS）无法跑 Windows 作业：在 PR 上用 workflow 实跑验证，贴出成功 run 链接与截图 artifact。

## 实现说明

- CI 使用 `WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=--force-device-scale-factor=1|1.25|1.5` 模拟 WebView2 缩放，而不是修改 GitHub 托管 runner 的真实 Windows 显示缩放。它覆盖 WebView 布局、CSS 像素与设备像素换算，但不能证明 Windows 桌面合成器、系统菜单或多显示器 DPI 切换行为；这些差异由编排方在发版安装后的真机验收覆盖。
- 整窗原生文件拖放在 GitHub 托管 Windows 会话中没有稳定、可复现的外部文件拖动源，收据明确标记 `needs-real-machine`；CI 仍通过真实 Tauri/WebView2 界面验证「添加附件」入口、合成图片和 40MB 文件。

## 交付
PR 正文 `R | 是否完成 | 证据` 列 R1–R6，附至少一次全部用例的 Windows run 链接；默认紧急度（不写 Release-Urgency 行）。
