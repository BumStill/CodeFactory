# M315（P0）：读会话状态时反复调用 GitHub，把整小时 API 额度烧光

Release-Urgency: immediate

## 现场（2026-12-03 17:00，v1.156.0，只读取证）
- 30 秒内抓到 CodeFactory 主进程（`/Applications/CodeFactory.app/Contents/MacOS/codefactory`）派生 73 个不同的 `gh pr view <N> --json mergeCommit --jq .mergeCommit.oid`，PR 号是早已合并的 1026/1055/917/758/1041……，每个号 30 秒内被查 11–14 次。折合约 **8,700 次/小时**，GitHub GraphQL 额度 5,000/小时（与合并队列、发版、所有会话交付共用）。
- 后果：16:49 合并队列 `drain-queue` 报 `GraphQL: API rate limit already exceeded` 失败，发版 PR #1161 卡住；会话 8cca10a4 的 deliver_changes 90 分钟内 9 次同样报超限。之前多次「CI/交付莫名卡住」也可能同源。
- 来源：`src-tauri/src/agent/thin_derive.rs` `closeout_gh_merge_commit`（M262 引入），由 `closeout_result` 调用；调用点在**派生会话状态**的路径（thin_derive.rs ~1779、background_tasks.rs ~1272）。也就是说：每次读取一个「PR 已合并」的会话状态，就打一次 GitHub。

## 要求
- R1 读路径零网络：派生/读取会话状态（thin_derive、状态列表、界面轮询、dispatch status）不得发起任何 GitHub / 网络调用。需要外部事实时，只读数据库里已记录的观测。
- R2 不可变事实只查一次：PR 的合并提交号一旦取得就写入数据库（例如 thin_external_observations 或交付引用表），之后永远从库里读；结束说明（closeout reason）在会话结束时生成一次并持久化，不在每次读状态时重算。
- R3 全局 GitHub 调用闸门：CodeFactory 应用自身由 Rust 代码直接发起的 `gh` 调用经过同一入口，带计数与速率上限（例如每小时 ≤ 1,000 次，按调用方分项记录）；超出时排队/降频并写一条可见日志，绝不让单一来源把共享额度烧光。查到额度剩余 < 500 时只允许交付/合并关键路径。智能体自行在 shell 或 Docker 中运行的 `gh` 不在此闸门范围内。
- R4 测试（先写失败测试）：fixture 含 ≥50 个已结束、PR 已合并的会话；对状态派生连续调用 100 次，断言 `gh` 调用次数 = 0（读路径）且每个 PR 的合并提交最多查 1 次（结算路径）。用可注入的命令执行器计数，不得 mock 掉被测代码本身。
- R5 验收：安装后 1 小时，用 `ps` 采样 + 闸门计数确认应用发起的 gh 调用 < 300 次/小时；`gh api rate_limit` 的 graphql used 在同一小时内 < 1,500；合并队列无超限失败。

## 不做
- 不改 M262 「按真实合并提交判断」的语义，只改「何时查、查几次、存哪」。
