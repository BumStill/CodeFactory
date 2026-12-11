# M304：应用重启杀掉后台等待任务 → 会话被判孤儿直接结束（M303 R4 同族复发）

## 真机证据（12-01，v1.142.0→v1.143.0 自动安装）
- CM-2 会话 8b7ee5e7 依赖未合并的 CM-1，用后台任务 `sleep 1800; git fetch; gh pr view 1124 ...`（bg-7df434ab…）每 30 分钟复查。
- 16:19 自动安装重启应用：该后台进程被杀，background_tasks.status=lost、wake_state=cancelled。
- 16:18:39 objective dac5e5a7 被置 legacy_orphan（objective_events 里**没有**对应状态迁移事件）；随后会话结束，原因「会话没有未结算的 objective；迟到系统唤醒已取消，未启动新回合」。
- 同一时刻另一个会话 be37692b 也被置 legacy_orphan。
- 结果：等待依赖的工作静默丢失，无人再复查，用户看不到失败（违反「不许停在中间态 / 不许静默停摆」）。
- background_tasks.created_at/finished_at 显示为 1970-01-22，疑似秒/毫秒单位写错（顺带核实）。

## 需求
- R1：重启时 lost 的后台任务若带唤醒（wake_state=enqueued/armed 等），恢复流程必须给会话补一次恢复唤醒（「后台任务因应用重启中断，请核对事实后继续」），不得取消唤醒、不得把 objective 置 legacy_orphan。
- R2：objective 任何状态迁移（含 legacy_orphan）必须写 objective_events，带原因与触发者。
- R3：未完成工作（有活动 objective、等待外部条件）在重启后只能进入「继续」或真实不可恢复终态并向用户可见说明；legacy_orphan 不得用于此类会话（复核 M303 R4 为何没拦住）。
- R4：核实并修正 background_tasks 时间戳单位。
- R5：家族表：列出所有在启动恢复里会把 objective/会话结束或取消唤醒的入口，逐个说明是否可能误伤等待中的会话。
- R6：测试必须用真实入口：建会话 + 带唤醒的后台任务 → 模拟进程重启（杀进程 + 走启动恢复）→ 断言会话收到恢复唤醒并开新回合、objective 仍 active、有迁移事件。先红后绿。真实应用验收：发版安装时由编排方观察一个等待中的会话跨重启存活。

## 不做
- 不改安装/监视脚本的重启时机（问题在应用内恢复，不在何时重启）。

## 启动恢复家族表（R5）

| 入口 | 终态/取消行为 | 等待中会话保护 |
| --- | --- | --- |
| `background_tasks::reconcile` | `running` 且进程丢失 → `lost` | 对带唤醒的任务原子恢复 objective 为 `active`、写 `background_restart_recovery` 事件，并补 `pending` 恢复唤醒；不得取消 |
| `background_tasks::drain_pending_wakes` / `settle_objectiveless_wake` | 仅在有真实 completed/cancelled 或合并收尾收据时结束并取消唤醒 | `active` objective 与恢复事件阻止“无未结算 objective”误判 |
| `thin_state::close_objective` | 结束回合可将无完成证据的旧 objective 标成 `legacy_orphan` | 存在 `running` 且带唤醒后台任务时保持 `active`；真实迁移写 `status_transition` 事件及 actor/reason |
| `background_tasks::cancel_session_wakeups` / `reclaim_session` | 显式停止/结案时取消待触发唤醒并停止任务 | 只由明确终态入口调用，不属于启动恢复；不用于 lost 对账 |
| `liveness_store` 陈旧 objective 对账 | 超过阈值且无活 owner 时可置 `legacy_orphan` | 运行后台任务/待触发 wake 是 owner；既有 `session_liveness_events` 记录原因和触发者，M304 不扩改该入口 |
| `execution_workspace` 旧 workspace/测试兼容清理 | 仅对 workspace 已裁决的 legacy objective 收口 | 不在后台任务启动恢复路径；现有 workspace 收据与事件门禁保持不变 |

## Implementation Notes

- Primary User Path：会话等待外部条件并持有后台任务 → 应用进程重启 → 后台进程丢失 → 启动对账补发恢复唤醒 → 同一 objective 继续。
- Applicable Harnesses：Spec；Compatibility（旧秒级时间戳与旧 `legacy_orphan` 行）；Observation（objective event 字段级断言）；Release（真实安装跨重启由编排方发版后验收）；AI Collaboration。
- 测试矩阵：跨进程建库并启动真实后台 shell；父进程模拟重启杀进程后走 `reconcile` + `drain_pending_wakes`；断言恢复文本、objective active、event actor/reason、thin waiting；另测新写与旧值归一化后的 epoch milliseconds。
- AI Collaboration：context scope 限于后台任务持久恢复、thin objective 收口和时间戳；assumption 为带唤醒任务代表未完成工作；review point 为所有终态写入须有事件且显式停止语义不变；validation result 记入 PR。
- 真实应用验收由编排方发版安装后完成：建立一个等待外部条件且有后台任务的会话，安装触发应用重启，确认收到“后台任务因应用重启中断”恢复唤醒、自动开启新回合、objective 仍 active，并核对 objective_events 的 actor/reason。
