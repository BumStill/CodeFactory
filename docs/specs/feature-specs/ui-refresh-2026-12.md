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
| UI-R3 | Sidebar: one row (32px) per session, grouped 需要你 / 进行中 / 今天 / 昨天 / 更早; status dot or spinner left, short status right (e.g. 待确认, CI 18 分, #1212). Titles are a short summary, never the raw first sentence. Project digital-human entry at top. | Screenshot showing ≥20 rows on a 900px-high window; grouping test |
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

## Additional acceptance — all UI refresh tasks

- 亮色与暗色截图中，本任务修改的所有文字与实际背景的对比度必须 ≥ 4.5:1；在验收脚本中用浏览器计算样式自动断言，不以截图目测替代。
- 默认面板、输入和侧面、悬停、选中状态使用 `ds.css` 的 `--panel`、`--side`、`--hover`、`--sel`；亮色模式不得出现深灰色块。
- 进入合并队列前，分别对照 `A-light.png` 和 `B-dark-changes-panel.png` 检查实际截图，并记录比对结果。

## Implementation Notes — UI-3

- UI-R4：项目标签取原项目目录名；路径、分支及执行工作区状态在「更多会话操作 → 工作区信息」查看。变更数量按文件去重；右侧沿用现有 Git 文件列表、DiffViewer 和交付检查数据。
- UI-R8：同一套前端组件处理 Windows 与 macOS 路径，并在两种主题及宽、窄窗口验证。
