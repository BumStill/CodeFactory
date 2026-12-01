# PM-1c 工作会话终态结算验收账本

规格：`docs/specs/feature-specs/pm-runtime-core.md`

| 需求 | 状态 | 证据 |
| --- | --- | --- |
| R1 Ended 按真实结果映射为 done / blocked / failed | done | `src-tauri/src/agent/thin_state.rs` 的 `worker_outcome_status` 使用 cancelled 协议前缀及 `failure_signature` / `consecutive_failures`；`commands::pm_runtime::tests::pm1c_thin_state_save_maps_terminal_outcomes_and_wakes_pm` 通过 |
| R2 failed / blocked 产生 pending decision 并唤醒 PM | done | `commands::pm_runtime::tests::pm1c_thin_state_save_maps_terminal_outcomes_and_wakes_pm` 字段级断言 decision 数量与 PM 唤醒 JSON 的 status |
| R3 启动 reconcile_runtime 使用同一映射 | done | `src-tauri/src/commands/pm_runtime.rs` 调用共享 `worker_outcome_status`；`commands::pm_runtime::tests::pm1c_reconcile_runtime_reuses_terminal_outcome_mapping` 通过 |
| R4 三种终态从真实 thin_state::save 入口测试，先红后绿 | done | 首次有效红灯显示 cancelled 的实际台账状态为 done；修复后 `cargo test --manifest-path src-tauri/Cargo.toml pm1c_` 三项通过 |
| R5 非 PM 工作会话行为不变 | done | `commands::pm_runtime::tests::pm1c_non_pm_terminal_save_remains_a_noop_for_the_pm_ledger` 断言无台账、decision 或 PM 消息 |
