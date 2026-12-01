# PM 运行时验收账本

规格：`docs/specs/feature-specs/pm-runtime-core.md`

| 需求 | 状态 | 证据 |
| --- | --- | --- |
| R1 Ended 按真实结果映射为 done / blocked / failed | done | `src-tauri/src/agent/thin_state.rs` 的 `worker_outcome_status` 使用 cancelled 协议前缀及 `failure_signature` / `consecutive_failures`；`commands::pm_runtime::tests::pm1c_thin_state_save_maps_terminal_outcomes_and_wakes_pm` 通过 |
| R2 failed / blocked 产生 pending decision 并唤醒 PM | done | `commands::pm_runtime::tests::pm1c_thin_state_save_maps_terminal_outcomes_and_wakes_pm` 字段级断言 decision 数量与 PM 唤醒 JSON 的 status |
| R3 启动 reconcile_runtime 使用同一映射 | done | `src-tauri/src/commands/pm_runtime.rs` 调用共享 `worker_outcome_status`；`commands::pm_runtime::tests::pm1c_reconcile_runtime_reuses_terminal_outcome_mapping` 通过 |
| R4 三种终态从真实 thin_state::save 入口测试，先红后绿 | done | 首次有效红灯显示 cancelled 的实际台账状态为 done；修复后 `cargo test --manifest-path src-tauri/Cargo.toml pm1c_` 三项通过 |
| R5 非 PM 工作会话行为不变 | done | `commands::pm_runtime::tests::pm1c_non_pm_terminal_save_remains_a_noop_for_the_pm_ledger` 断言无台账、decision 或 PM 消息 |

## PM-1d 后端会话队列送达

| 需求 | 状态 | 证据 |
| --- | --- | --- |
| R0a 后端创建的 PM/worker 会话不依赖前端列表即可送达 | done | `src/stores/chat.queue.test.ts` 覆盖 project_pm 刷新、worker 精确加载、刷新失败保留；完整队列回归 19/19 通过；`src-tauri/src/commands/session.rs` 的 `find_session` 只为精确后端查询，不把 worker 加入侧栏 |
| R0b 同族后端建会话与入队入口逐项核对 | done | `pm_send`、`start_worker`、`message_worker`、`worker_transition` 都写入 `queued_dispatch_messages`，由 `superviseQueuedDeliveryCycle` 经 `list_sessions` / `find_session` 和 `send_message` 送达；`create_and_send` 创建顶层会话后走同一监督路径 |
| R0c 真实应用主路径 | handed-off | 按用户最新决定，由编排方在发版安装后执行：`pm_send` 两项 → 两个 worker 真正开回合 → 一项结束 → PM 消息表出现唤醒消息 → 台账结算。会话内已完成 exact desktop candidate 的 remote-real-app-gui，PM 业务路径仍以发版后编排方证据为准 |
