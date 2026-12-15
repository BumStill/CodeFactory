# UI refresh 2026-12 — shared spec (all UI-* tasks)

## Background and user decision
- 2026-12-10 the user approved the redesign direction ("可以，按这个方向拆单派"). The user's complaint: the current UI is ugly.
- Design source (read these first): `/Users/leo/.codefactory/agent-tools/ui-design/`
  - `A-light.png` (main view, light), `B-dark-changes-panel.png` (dark + right "Changes" panel), `C-before-after.png` (today vs. target, item by item)
  - `ds.css` = the design tokens and component styles; `a-light.html`, `b-dark.html`, `c-compare.html` = the HTML the PNGs were rendered from. `crops/` = screenshots of today's UI.
- Principles: conclusions louder than process; no internal vocabulary on screen (paths, branch names, "受管 worktree", model ids with deadlines, merge-queue/Release-Urgency); one accent colour; status = green/amber/red dots only; light and dark both first-class.
- Spec location in repo: `docs/specs/feature-specs/ui-refresh-2026-12.md` (UI-1 creates it with this whole table; later tasks append only Implementation Notes).

## Requirements Traceability
| Req ID | Requirement | Minimum evidence |
| --- | --- | --- |
| UI-R1 | Design tokens: neutral palette, one accent, ok/warn/bad, radii, fonts, light + dark values exactly as `ds.css` `:root` / `.dark`. All touched components use tokens, no hard-coded colours. | lightModeAudit green; token file; light+dark screenshots |
| UI-R2 | Composer: one rounded box; inside only attach, model picker, permission mode, send/stop. Same neutral styling for all controls (no red stop square, no yellow "信任" pill, no permanent hint line under the box). | Real-app screenshots light+dark, idle and running |
| UI-R3 | Sidebar: one single-line 40px row per session, grouped 需要你 / 进行中 / 今天 / 昨天 / 更早; status dot or spinner left, short 12px status right (e.g. 待确认, CI 18 分, #1212). Titles are a short summary, never the raw first sentence; 15px with 22px line height, prioritized at narrow widths. Project digital-human entry at top. | 22 rows without horizontal overflow; screenshot showing ≥16 fully visible rows on a 900px-high window (640px of rows); grouping test |
| UI-R4 | Header: only session title + project chip; path, branch and worktree info move to "⋯ → 工作区信息". A "变更 · N 个文件" button opens the right Changes panel (files, diff, checks) as in B. | Screenshots; no absolute path visible in header |
| UI-R5 | Process output: tool steps collapse into one card line by default ("跑测试 · 67 通过", "读了 6 个文件，跑了 3 条命令 · 1 分 12 秒"); expand shows commands/logs in smaller mono text. Conversation column max width ~720px. | Real-app stream: collapsed by default, expand works, long log does not push the conclusion off screen |
| UI-R6 | Status line in plain words ("正在想下一步…"); model-unavailable notice as in C row 6. No model ids, deadlines or elapsed counters. | Screenshot of running + waiting-for-model states |
| UI-R7 | Update notice: one row at the sidebar bottom, never overlapping the header; release notes rendered as Markdown, not raw `###`. | Screenshot with an available update |
| UI-R8 | Windows parity for every item above. | windows-real-app-gui CI screenshots |

## Applicable Harnesses
Spec, Viewport (light + dark, real app via the dev wrapper or headless acceptance page), Compatibility (Windows).

## Constraints
- Do not remove functionality; only move/restyle. Anything moved must stay reachable (menu, panel, or hover).
- Don't change backend behaviour. No new user settings.
- Real-app acceptance is required (AGENTS.md "UX 行为变更必须实地验证"): list the concrete scenarios walked in the PR.

## 共用视觉验收门禁

- 每项 UI 任务都必须在浅色和深色的真实渲染验收中，自动断言所改文字在实际背景上的对比度至少为 4.5:1，覆盖相关交互状态及输入占位文字（如适用）。
- 侧栏、选中、悬停和输入面板分别使用 `ds.css` 的 `--side`、`--sel`、`--hover`、`--panel`，浅色模式不得出现深灰色交互块。
- 在授权进入合并队列前，必须将候选版本的浅色、深色截图分别与 `A-light.png`、`B-dark-changes-panel.png` 对照，并在 PR 中记录截图、自动检查结果和视觉复核结论。

## Implementation Notes

- UI-5（UI-R7 / UI-R8）：更新可用时，在工作区侧栏底部显示一行；展开可阅读 Markdown 发版说明、稍后处理或立即安装。下载、等待安全重启、失败恢复和安装仍沿用现有流程。
- 验收覆盖浅色／深色、窄视口、键盘展开、关闭提示，以及 Windows WebView2 对等行为；使用合成版本信息，不运行真实安装。
- UI-2（UI-R3、UI-R8 侧栏部分）：以会话现有状态与本地日历日分组，完成行显示真实 PR 号或更新时间；明暗主题都验证标题、状态、时间及搜索占位文字对比度。不改变持久化、调度或工具权限。保留搜索、会话操作与无界面切换入口。
- UI-4（UI-R5、UI-R6、UI-R8）：覆盖工具输出默认折叠、完整日志可展开且高度受限、流式跟随底部与用户上滚后保持位置。运行状态使用简短文案；等待模型时保留原因与恢复信息。浅色、深色与 Windows 分别验证。

## Implementation Notes — UI-3

- UI-R4：项目标签取原项目目录名；路径、分支及执行工作区状态在「更多会话操作 → 工作区信息」查看。变更数量按文件去重；右侧沿用现有 Git 文件列表、DiffViewer 和交付检查数据。
- UI-R8：同一套前端组件处理 Windows 与 macOS 路径，并在两种主题及宽、窄窗口验证。
