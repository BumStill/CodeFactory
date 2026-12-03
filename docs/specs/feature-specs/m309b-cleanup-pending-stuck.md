# M309b：「待清理」工作区几乎删不掉（M309 #1149 真机复核）

Release-Urgency: immediate

## 真机数据（v1.153.0 安装后 15 分钟，12-03 00:43）
- 编译缓存回收生效：execution-workspaces 从 198G 降到 105G。
- 目录一个没少：仍是 338 个。状态：active 79、cleanup_pending 249（安装前 135）、closed 220（只多了 1 个）、incident 5。
- cleanup_pending 按 failure_code 分布：
  - `workspace_cleanup_merge_unproven` 124 个，原因写的是「no canonical PR is recorded for this managed workspace」。
  - failure_code 为空 114 个，且都没有 canonical_pr_number，看起来根本没被处理过。
  - `workspace_cleanup_dirty` 8 个；`workspace_cleanup_pr_closed_unmerged` 2 个；`workspace_rescued` 1 个。
- 结论：M309 的回收只认「有登记 PR 且已合并」这一条路。大量早期工作区、续接会话的工作区、只读或调研性质的工作区从来没有 PR，于是全部卡死在 cleanup_pending。这正是规格 R2 要避免的「没有执行者推进的永久等待」。

## 需求
- R1 没有登记 PR 的工作区，按 git 事实判断能不能删，不靠 PR 登记：
  - 工作区干净：没有未提交、没有未跟踪（忽略 `.codefactory-cache` 和构建产物）。
  - 而且下面任一条成立：分支 HEAD 已被 origin/main 包含（`merge-base --is-ancestor`）；分支相对它的 base_sha 没有任何新提交；分支的每个提交都能在远端某个分支或已合并 PR 的 head 上找到。
  - 满足就删除目录、删除本地分支，状态改为 closed。
- R2 squash 合并的情况：分支提交不在 main 祖先链上，但 `gh` 能查到该 head 分支对应的 PR 已 MERGED，算已合并（沿用 worktrees:closeout 的判定，不得用 merge-base 否定 squash 合并）。
- R3 真有未合并独有提交的工作区：先把改动存进 `refs/codefactory/rescue/...`（沿用现有 rescue 机制）再删目录，状态记 closed，failure_detail 写清 rescue ref。这样不会丢改动，也不会永久占盘。dirty 的同样先 rescue 再删。
- R4 failure_code 为空的 114 个：查清为什么从没被处理，比如每轮只处理前 N 个，或者 lease 一直被占着，并修复。
- R5 每次启动加每小时推进一次，直到 cleanup_pending 清空或转 incident；incident 必须写明人能看懂的原因。
- R6 测试用 `connect_startup` 真实库加真实 git worktree，覆盖：无 PR 且干净且已被 main 包含 → 删；无 PR 且有独有提交 → rescue 后删；squash 合并 → 删；dirty → rescue 后删。

## 验收
- 真机：装新版后 1 小时内，cleanup_pending 降到个位数，execution-workspaces 目录数和占用明显下降。PR 写明前后计数。
