# M309：任务工作区用完不回收，磁盘持续增长（Mac 本机 198GB）

## 现象（编排方实测，12-02）
- `~/Library/Application Support/com.codefactory.app/execution-workspaces/<repo>/` 下有 336 个任务工作区，合计 198GB。
- 其中 172 个工作区里有 `.codefactory-cache/cargo-target-*`（M270 沙箱内任务专属编译缓存），单个 8–11GB。
- 数据库 `execution_workspaces` 状态：closed 218、cleanup_pending 135、active 191、incident 5。`cleanup_pending` 135 个从未真正清理；`active` 191 个里大部分对应早已结束的会话。

## 根因方向（需实施方确认）
1. `cleanup_pending` 没有可靠的执行者把它推进到 closed 并删除目录（参见 feedback：挂等待前先确认谁会改变这个状态）。
2. 会话结束/PR 合并后工作区仍是 active，没有回收入口。
3. CF-BUILD 编译缓存上限（`scripts/build-cache-budget.mjs` / `src-tauri/src/build_cache.rs`）只管主 checkout 的 `.codefactory-cache`，没有覆盖任务工作区里的 `cargo-target-*`。

## 需求
- R1 工作区回收：会话 ended 或其 PR 已合并/关闭、且工作区干净（无未提交、无未推送）时，删除工作区目录和其中缓存，状态改为 closed。脏的或未推送的保留并记录原因。
- R2 `cleanup_pending` 必须有执行者：启动时和定期（如每小时）推进；删除失败有界重试（Windows os error 32 复用 #561 的模式），超过上限转 incident 并记录原因，不得永远挂起。
- R3 任务工作区内的 `cargo-target-*` 纳入 CF-BUILD 统一上限和 14 天闲置回收，同一套 `.codefactory-in-use` 心跳规则，正在构建的不删。
- R4 每次回收写审计（时间、路径、大小、原因），沿用 `build-cache-audit.jsonl`。
- R5 不新增界面按钮，不改用户可见流程。

## 验收
- 测试用真实启动数据库（connect_startup）和真实 git worktree：已合并且干净的工作区被删、脏工作区保留、正在构建的缓存不删、cleanup_pending 被推进。
- 真机：装新版后一小时内 execution-workspaces 总量显著下降，PR 写明前后数据（个数、GB、各状态计数）。
