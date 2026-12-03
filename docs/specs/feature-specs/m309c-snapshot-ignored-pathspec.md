# M309c：回收前快照 100% 失败，大批工作区转入 incident（M309b #1158 真机验收未过）

Release-Urgency: immediate

## 真机数据（v1.156.0 安装 13:42，+1 小时，同口径）
| | 安装前 | +1h |
|---|---|---|
| 目录数 | 338 | 332 |
| 占用 | 107G | 129G |
| cleanup_pending | 249 | 170 |
| incident | 5 | 66 |

失败分布：
- `workspace_cleanup_snapshot_failed` 108（pending）+ `retry_exhausted` 里同因 59（incident）。
- `merge_unproven` 48：「已登记 PR，但不能证明它与当前工作区一致」45 个；另有 2 个写着「远端确认 PR 已合并，但本地授权尚未对齐」。
- `managed repository root unavailable` 4、`not a git repository` 1、`identity_conflict` 5、`inspection_failed` 6。

## 根因（已确认）
快照命令 `git add -A -- . ':(exclude,top).codefactory-cache' ':(exclude,top)target' ':(exclude,top)src-tauri/target' ':(exclude,top)dist' ':(exclude,top)node_modules'`。`dist/`、`node_modules/`、`src-tauri/target` 本身已在 `.gitignore` 里，pathspec 点名被忽略路径时 git 报「The following paths are ignored by one of your .gitignore files」并以非零退出，于是每个真实工作区都失败。测试夹具里没有 `dist`/`node_modules` 目录，所以没测出来（同族：夹具与生产形态不一致）。

## 需求
- R1 快照不再在 pathspec 里点名被 .gitignore 忽略的路径。依赖 .gitignore 排除；只对未被忽略的缓存目录做排除，或改用临时 index（`GIT_INDEX_FILE`）加 `git add -A` 再 `write-tree`/`commit-tree`，不改动工作区真实 index。
- R2 因快照失败转入 incident（`workspace_cleanup_retry_exhausted` 且原因是快照失败）的 59 个要自动重新进入回收，不需要人工。incident 只留给真正需要人判断的情况。
- R3 `merge_unproven`「已登记 PR 但不能证明一致」：PR 已 MERGED 时，用 PR 的 head SHA 判断：工作区 HEAD 等于 PR head，或是其祖先，且工作区干净 → 删。不一致 → rescue 后删。「本地授权尚未对齐」不应阻止回收。
- R4 repo 根目录不存在 / 不是 git 仓库的工作区：没有可救援的 git 状态，目录直接删除（先把目录里非忽略文件打包进 `.codefactory-cache/rescue/<id>.tar.gz` 或确认为空），状态改 closed，写明原因。
- R5 测试夹具必须包含真实形态：工作区里存在 `dist/`、`node_modules/`、`src-tauri/target/`、`.codefactory-cache/`，用仓库真实 .gitignore。先让新测试在当前代码上失败，再修。
- R6 PR 写明修复前后同口径计数（目录数、占用、各状态）。

## 验收
- 真机：装新版后 1 小时内 cleanup_pending 加 incident 降到个位数，目录数明显下降；用同一口径统计，编排方复核。
