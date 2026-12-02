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

## PM-1e 工具观察契约

| 需求 | 状态 | 证据 |
| --- | --- | --- |
| R1 PM 工具持久观察契约 | done | `src-tauri/src/agent/tool_backend.rs::pm1e_real_tool_backend_allows_pm_ledger_write_and_rejects_ordinary_session` 通过真实 `DesktopToolBackend::execute`，写后回读 work item/worker；`ToolRecoveryStore` 统一会话摘要包含 PM 表 |
| R2 PM 工具权限分级 | done | `src-tauri/src/agent/tool_backend.rs::pm1e_real_tool_backend_allows_pm_ledger_write_and_rejects_ordinary_session` 同时证明 PM 成功、普通会话拒绝；`every_native_tool_outside_the_read_only_whitelist_defaults_to_mutation` 验证 `pm_worker_status` 只读 |
| R3 非文件系统状态工具家族审计 | done | `docs/specs/feature-specs/pm-runtime-core.md` 的 PM-1e R3 表逐项列出 PM、plan、delegate/parallel、wakeup、background、memory、skill、未知 native 与 MCP 的观察和失败边界；tool backend 测试通过 |
| R4 TEST_FILE_MODIFIED 误报 | done | `src-tauri/src/tools/test_path.rs::rejects_non_test_paths` 覆盖 `docs/specs/*.md`、`docs/spec/*.md` 反例；`detects_filename_conventions` 保留真实 `.spec.*` 与 `*_spec.rb` 正例 |
| R5 真实工具网关测试 | done | `src-tauri/src/agent/tool_backend.rs::pm1e_real_tool_backend_allows_pm_ledger_write_and_rejects_ordinary_session` 使用生产 schema、objective/binding/tool_call 与 `DesktopToolBackend::execute`，断言 PM 落台账并启动 worker、普通会话拒绝且零落库 |
| R6 真实应用验收 | deferred | 原因：任务规格明确由编排方在发版后执行 | 后续：PM-1e 发版后验收任务核对两工作项、worker 开工、PM 唤醒与台账结算 |

## PM-1g worker 会话模式与终态结算

| 需求 | 状态 | 证据 |
| --- | --- | --- |
| R1 PM/worker 显式主路径模式 | done | `commands::pm_runtime::tests::pm1g_real_startup_db_uses_explicit_thin_mode_and_reconciles_legacy_objective` 使用生产 startup DB 断言 PM 与 worker 均显式为 `thin` |
| R2 objective 终态统一结算 | done | `ObjectiveStore::apply_decision_inner` 的共同收敛点按 completed/failed/cancelled 映射到 done/failed/blocked；同一 PM-1g 测试将 worker 切为 legacy 后走生产 completion 并断言实时 done |
| R3 历史 running 漂移修复 | done | `src-tauri/src/commands/pm_runtime.rs::pm1g_real_startup_db_uses_explicit_thin_mode_and_reconciles_legacy_objective` 恢复台账为 running、保留 completed objective 且无 thin 终态，再断言 `reconcile_runtime` 结算、PM 唤醒和下一项补位 |
| R4 PM schema ownership | done | `commands::pm_runtime::tests::pm1g_pm_runtime_never_owns_the_sessions_schema` 禁止源码创建 sessions；`storage::db` 统一 repair `parent_session_id` |
| R5 真实入口集成 | done | `cargo test --manifest-path src-tauri/Cargo.toml pm1g_` 通过生产 startup DB、真实 ObjectiveStore completion、台账、queue 与 schedule_next 断言 |
| R6 真实应用验收 | deferred | 原因：任务规格明确由编排方发版后执行 | 后续：PM-1g 发版后核对 completed worker 的台账结算、PM 唤醒和补位 |
