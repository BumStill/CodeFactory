# M309d：遗留会话的「活动中」工作区永远不进清理 + M309c 漏掉的三类卡死

Release-Urgency: immediate（磁盘，用户优先级）

## 现场（2026-12-04 10:30，v1.157.2 已装 14 小时，只读取证）
M309c 效果明显：目录 332→129、占用 129G→49G、cleanup_pending 170→12、incident 66→21。但验收线「待清理+人工 ≤ 个位数」未达标（33），且发现更大的漏网：
- **77 个 `state='active'` 的工作区没有任何 thin_session_state 记录**（旧路径会话，updated_at 从 2026-09-08 到 2026-12-02），没有 PR 号。它们永远不会进入清理——清理只从会话结束触发。
- incident 21：
  - 12 个 `workspace_cleanup_retry_exhausted`（12-03 13:56–14:47，M309c 安装前）：`managed repository root unavailable: No such file or directory`、`not a git repository`、1 个 `detached HEAD`。这正是 M309c R4 要处理的情形，但 R2 只把「快照类」历史 incident 重新入队，这批没被重新处理。
  - 1 个 `git branch -D` 失败（分支被别处检出）。
  - 4 个 `workspace_cleanup_snapshot_retry_exhausted`：「Git object database is inside removal subtree」——工作区自带 .git 目录（不是 worktree）。
  - 4 个 `workspace_identity_conflict`：目录早已不存在（10-22 至 11-30）。

## 要求
- R1 孤儿活动工作区：没有活着的会话（无 thin_session_state、或会话已 ended、或 sessions 表无记录）且超过 24 小时无更新的 `active` 工作区，转入正常清理流程（先快照/救援提交，再删）。有未推送提交的照 M309c 规则保存救援 ref，绝不丢数据。
- R2 R4 类历史 incident 重新入队：失败原因为「仓库根不存在 / 不是 git 仓库 / detached HEAD」的 incident，按 M309c R4 处理（归档未忽略文件 → 删除 → 关闭）；detached HEAD 时以当前 HEAD 建救援 ref 再清理。
- R3 目录已不存在的工作区（identity_conflict 且路径缺失）：直接 closed，写明原因。
- R4 工作区自带 .git（object database 在删除范围内）：在该仓库内把未推送内容打成救援 ref/归档后再删；不能证明安全就保留并写一条清楚的人话原因，不再重试。
- R5 分支删除失败（被其他 worktree 检出）：跳过删分支、其余照常清理并关闭，不进 incident。
- R6 先写失败测试，fixture 用真实形态：无会话记录的 active 工作区（含 dist/node_modules/target、有/无未推送提交）、缺失目录、自带 .git 的工作区。
- R7 验收（编排者真机做）：安装后 1 小时，active 工作区数 ≈ 正在运行/等待的会话数（±3），cleanup_pending + incident ≤ 9，目录数与占用继续下降；附前后对照。
