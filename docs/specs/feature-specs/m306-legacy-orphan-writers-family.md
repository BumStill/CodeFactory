# M306：legacy_orphan 终态写入审计与未完成工作保护

## 背景与证据

- M293 会话 117b2604 在 `deliver_changes` 因 PR 正文含未展开 `$(` 被正确拒绝后，objective d7b2e845 于 10:35:47 被置为 `legacy_orphan`，但 `objective_events` 无对应事件。
- 会话随后被判定为没有未结算 objective，工作区中的未提交改动未交付，未完成工作被静默判死。
- 同族先例包括 M303（审批）与 M304（重启杀后台任务）；M304 R2 仅覆盖 `thin_state::close_objective`。

## Requirements Traceability

| Req ID | 需求 | 最低证据 |
| --- | --- | --- |
| R1 | 穷举所有把 objective 置为终态（`legacy_orphan` / `completed` / `cancelled` / `failed`）的生产写入点，列出触发条件、触发者及是否写 `objective_events`。 | 本规格中的写入点表；源码扫描守卫。 |
| R2 | 所有终态迁移必须在同一事务写 `objective_events`，事件包含 `event_type`、`actor`、`reason`、前一状态；抽取共用函数，新增直接写入点应使测试失败。 | 事务级集成测试；终态写入扫描守卫。 |
| R3 | 查明 10:35:47 的写入点及误判原因；工作区有未提交改动或交付未完成时不得置 `legacy_orphan`，应保持 `active` 并为会话补一次继续唤醒。 | 真实数据库、真实 Git 工作区集成测试。 |
| R4 | 真实入口重放“`deliver_changes` 拒绝 → 回合结束 → 监督/活性循环”，断言 objective 保持 `active`、会话收到继续唤醒且无 `legacy_orphan`；合法孤儿仍收束且有事件。不得手写建表。 | 使用应用 `storage::db::connect` 迁移入口的集成测试，先红后绿。 |

## Primary User Path

用户的交付工具调用被安全拒绝后，回合结束并触发监督/活性循环；系统识别工作区未提交改动或尚未完成的交付，保留原 objective 为 `active`，创建一次系统继续唤醒，使同一会话继续完成原任务。

## Applicable Harnesses

- Spec Harness：R1-R4 与测试逐项映射。
- Compatibility Harness：兼容历史 objective、旧会话和既有终态记录。
- Observation Harness：终态事件与继续唤醒均为可审计持久证据。
- Payload Harness：真实 Git 工作区未提交文件作为保护条件。
- AI Collaboration Harness：实现限于终态迁移、活性监督和对应测试。

## 终态生产写入点表（实施前基线）

| 写入点 | 触发条件 | 触发者 | 实施前 objective_events |
| --- | --- | --- | --- |
| `objective.rs::apply_decision_inner` | Objective 决策收束为 completed/cancelled/failed | agent loop / incident controller / supervisor | 有 `decision_applied` |
| `objective.rs::retire_legacy_objective_on_thin_session` | legacy 控制面遇到由 thin 会话接管的非终态 objective | objective store | 无 |
| `liveness_store.rs::project_unfinished_objectives` | objective 超过 stale 阈值 | liveness supervisor | 无（仅写 session_liveness_events） |
| `execution_workspace.rs::repair_session_split_locked` | 同会话存在多个工作区，捐赠 objective 被合并收束 | workspace supervisor | 无 |
| `thin_state.rs::close_objective` | thin 会话真实结束且无可继续后台任务 | thin state projector | 有（M304） |
| `commands/chat.rs` 合并收束路径 | waiting_system 且已观测 merged | chat command reconciliation | 无独立 status_transition 事件 |
| `permission_intent.rs` 取消路径 | 用户明确拒绝/取消授权后收束 | permission intent | 由对应控制面事务记录意图；需统一终态事件 |

> 测试夹具中的直接 SQL 不属于生产写入点；生产代码新增直接终态 SQL 必须由扫描守卫拒绝。

## 测试矩阵

| 场景 | 预期 |
| --- | --- |
| 交付工具被拒且真实工作区有未提交改动 | objective 保持 active；仅一条 pending 继续唤醒；无 legacy_orphan |
| 交付未完成 | objective 保持 active；创建继续唤醒 |
| 真正无工作且超过 stale 阈值 | objective 迁移为 legacy_orphan；同事务写 status_transition，detail 含 actor/reason/previous_status |
| 终态事件写失败 | 整个终态事务回滚，不留下终态 objective |
| 新增生产直接终态 SQL | 扫描守卫失败 |

## 不做

- 不修改 `deliver_changes` 对 PR 正文中未展开 `$(` 的拒绝规则。
- 不改变与本缺陷无关的交付、权限或会话语义。
- 真机安装版验收由编排方在发版后完成。
