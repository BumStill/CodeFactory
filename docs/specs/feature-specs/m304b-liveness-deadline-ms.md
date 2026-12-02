# M304b：后台任务时间戳改毫秒后，活性截止时间算错（PR #1131 审计遗留）

## 问题
PR #1131 把 background_tasks.created_at/finished_at 改为 epoch 毫秒（并迁移旧数据），但
`src-tauri/src/agent/liveness_store.rs` 约 315 行仍按「秒」计算后台任务截止时间：
`created_at.saturating_add(*timeout_sec).saturating_mul(1_000)`
现在 created_at 已是毫秒，结果是 (毫秒+秒)×1000，截止时间落在数万年后 → 卡死的后台任务永远不会被活性监督判超时（M287 活性不变式对后台任务失效）。

## 需求
- R1：截止时间改为 `created_at + timeout_sec*1000`（毫秒），并核对同文件其它 owner（wake next_at 为秒、delivery next_check_at 等）单位注释清楚。
- R2：家族排查：全仓库所有读取 background_tasks 时间字段的地方（Rust 与前端 src/lib/backgroundTasks.ts、SessionBackgroundTasks 等展示），逐个确认单位；列表写进 PR。
- R3：测试：用真实 ensure_schema + start 写入的任务（毫秒），断言活性截止时间 = created_at + timeout*1000，且超过后被判 deadline_exceeded。先红后绿。
- R4：前端若展示后台任务时间，确认显示的是正确日期（不是 1970 也不是遥远未来）。

## 不做
- 不改 M304 已合并的重启恢复逻辑。

## 追加 R5（v1.145.0 真机验收发现，12-02 06:23）
M304 的恢复唤醒**写进了对话但没开回合**：
- 会话 fd4871b0 的后台任务 bg-f87e3ad6… 在安装重启时 lost；06:23:06 写入 user 消息「后台任务因应用重启中断，请核对事实后继续…」。
- 之后 7 分钟无任何 assistant 回合；thin_session_state=waiting_wake（waiting_for=后台任务，wake_source=系统 PR 监视订阅 PR#1133），wakeup_schedules 无 pending；health-watch 报 thin stalled。
- 需编排方手工发消息才继续。
- 本任务实施期间安装 v1.146.0 再次重启应用：被中断的“同步 + 重验”命令经历 3 次自动恢复仍未推进，最终转为询问用户后才继续，作为同族真实样本纳入 R5 验收。
要求：重启恢复补的唤醒必须真正启动新回合（与 M304 R1/R6「开新回合」一致）；查清为何消息落库却没开回合（是否被 waiting_wake 的 wake_source 判定挡住、或恢复发生在前端就绪前）；测试断言「新回合已开始」（chat_turn_state / assistant 消息出现），不能只断言消息入库。

## Implementation Notes

### 时间字段家族排查（R2/R4）

| 读取位置 | 字段与单位 | 处理结论 |
| --- | --- | --- |
| `agent/background_tasks.rs` | `created_at` / `finished_at`：epoch ms；`timeout_sec`：秒 | 写入和旧值迁移均为毫秒，任务超时仍使用 `Duration::from_secs` |
| `agent/liveness_store.rs` | 后台 `created_at`：epoch ms；`timeout_sec`：秒 | 截止时间为 `created_at + timeout_sec*1000`；真实 start 测试覆盖超时后 `deadline_exceeded` |
| `agent/liveness_store.rs` | wake `next_at`：epoch 秒 | 转毫秒后再加 supervisor interval，代码注释明确 |
| `agent/liveness_store.rs` | delivery `next_check_at`：epoch ms | 直接使用，代码注释明确 |
| `tools/background_task.rs` | 后台 `created_at` / `finished_at`：epoch ms | 工具列表输出原始审计值，不做日期换算 |
| `lib/backgroundTasks.ts` | `BackgroundTaskRow.created_at` / `finished_at`：epoch ms | 类型透传；当前 UI 不渲染日期 |
| `SessionBackgroundTasks.tsx` | 不读取后台任务时间字段 | 仅显示状态、来源、退出码，不存在 1970/遥远未来日期展示 |

- Primary User Path：真实后台任务启动并写毫秒时间 → liveness 投影正确截止时间 → 超时后记录 deadline_exceeded；重启恢复唤醒准入后新建 active turn 并把 thin state 切为 running。
- Applicable Harnesses：Spec、Compatibility（已迁移的毫秒数据）、Observation（lease/event 字段断言）、Release（真机恢复回合由编排方发版后验收）、AI Collaboration。无 UI 布局改动，不触发 Viewport Harness。
- AI Collaboration：context scope 限于 liveness deadline、system wake admission 与时间字段消费者；assumption 为成功准入的 SystemWake 已拥有真实 executor；review point 为取消/停止入口不得被重开；validation result 记录于验收账本与 PR。
