# M311：发版等待环节把「被取消的检查」判成失败且无法自愈（第二次复发）

## 现象（12-02 23:26，Auto Release run 46910965319）
- 版本号 PR #1151（bump 1.153.0）上的 `remote-real-app-gui`（workflow「Lock-independent Desktop Acceptance」，run 46911068980）运行 15 分钟后 **cancelled**。该 workflow `timeout-minutes: 45`，`concurrency` 是 `group: lock-independent-desktop-<PR号>` 加 `cancel-in-progress: true`。15 分钟就被取消，大概率是同一个 PR 上的新一次运行把它挤掉了。
- `auto-release.yml` 的「Wait for guarded version bump merge」步骤报：`transient infrastructure failure on remote-real-app-gui but no rerunnable workflow run id was found; rerun Auto Release to replan`，整次发版失败，需要人工重触发。
- 上一次类似情况：v1.149.0 那次，runner 在 setup 阶段 EIO 被误判为真实失败。

## 需求
- R1 等待逻辑能为每个必需检查正确找到它所属的 workflow run id，包括 `remote-real-app-gui` 这种和 `windows-real-app-gui` 共用一个 workflow 的检查。找不到时按检查名和 head SHA 回查，不能直接放弃。
- R2 被 concurrency 取消的运行：如果同一 head 上已经有更新的同名运行，就等那一次的结果，不算失败；如果没有，自动重跑一次，并计入现有的有界重试次数。
- R3 评估 `lock-independent-desktop` 的 concurrency：版本号 PR 和合并队列更新分支时，是否不该互相取消。如需修改 workflow（信任根），在 PR 里说明，由编排方走 gate-dance。
- R4 测试用真实形态的 GitHub API 响应夹具：同一 workflow 多个 job、cancelled 结论、同一 head 多次运行。

## 验收
- 回放本次场景：不再失败，而是等新一次运行的结果或自动重跑一次；真机下一次发版全程无需人工重触发。

## 补充（12-03 00:46，第二个现象）
M310 合并提交 cb1ba49 在 main 上**完全没有 push 事件触发的 workflow run**：查 `actions/runs?head_sha=` 结果为空，GitHub 丢了这次 push 事件。但 `commits/cb1ba49/check-runs` 里 governance-baseline 是 success，大概来自合并队列在同一树上的运行。Auto Release 连续两次以「no governance-baseline run on main yet」fail-closed，只能等下一次合并。
- R5 等待逻辑在 push run 缺失时，要能用该 SHA 的 check-runs 结论做等价确认（必须是同一 SHA、同一检查名、success），并在日志写明来源；仍然找不到才 fail-closed。等待上限内若始终没有 push run，日志要明确写「GitHub 未投递 push 事件」，不要只说 yet。
