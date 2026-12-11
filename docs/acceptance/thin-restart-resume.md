# 重启接续验收账本（含 M332）

| 需求 | 状态 | 证据 |
| --- | --- | --- |
| R1 | done | `src-tauri/src/agent/thin_restart.rs::m189_final_answer_survives_three_recovery_sweeps`；`src-tauri/src/agent/thin_restart.rs::reconcile_never_closes_a_thin_turn_because_its_objective_is_terminal`。 |
| R2 | done | `src-tauri/src/agent/thin_restart.rs::restart_resumes_a_turn_interrupted_a_minute_ago` 与 `src-tauri/src/agent/thin_restart.rs::restart_marks_pending_tool_calls_as_interrupted`。M332 旧审批启动准入回归先红后绿，审批失效结算与显式停止回归均通过。 |
| R3 | done | `src-tauri/src/agent/thin_restart.rs::m189_restart_claim_survives_real_process_restart` 使用独立进程验证中断后认领。 |
| R4 | deferred | 原因：本机 E2E-001 worker 在注入进程中断前提前退出，未取得完成收据，也未验证安装版审批弹窗。后续：CI 的跨进程交付 smoke 验证无人值守交付，再用安装版检查审批重新发出。 |
