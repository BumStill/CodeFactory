# M306b 验收账本

规格：`docs/specs/feature-specs/m306b-orphan-writers-unify.md`

| 需求 | 状态 | 证据 |
| --- | --- | --- |
| R1 | done | `src-tauri/src/agent/objective.rs::transition_objective_in_tx`；`src-tauri/src/agent/thin_state.rs::m306b_thin_terminal_event_records_previous_status_and_is_atomic` 验证审计字段、失败回滚和重复收尾不重复写事件。 |
| R2 | done | `src-tauri/tests/m306b_terminal_writer_guard.rs::m306b_no_production_terminal_objective_literals` 扫描生产源码，含正反样本。 |
| R3 | done | `src-tauri/src/agent/execution_workspace.rs::m306b_split_repair_does_not_orphan_dirty_or_delivering_donor` 覆盖脏工作区、未完交付及合法收束。 |
| R4 | deferred | 原因：修改或删除已发布的 0028 会破坏 SQLx 迁移校验；候选保留历史字节，由 0029 幂等建表。`src-tauri/src/storage/db.rs::m306b_reopens_released_0028_and_applies_continuation_schema` 已通过。后续：在 PR #1153 的 Spec Amendment 确认该兼容方案。 |
| R5 | done | `src-tauri/src/agent/thin_state.rs::m306b_thin_terminal_event_records_previous_status_and_is_atomic`、`src-tauri/src/agent/execution_workspace.rs::m306b_split_repair_does_not_orphan_dirty_or_delivering_donor`、`src-tauri/src/storage/db.rs::m306b_reopens_released_0028_and_applies_continuation_schema` 经应用入口建库并观察到先红后绿。`a7fad19e` 的 6 项必需 CI 全通过；本地全量失败名单与隔离基线一致（72 个测试、11 个目标），不记作本地全绿。 |
