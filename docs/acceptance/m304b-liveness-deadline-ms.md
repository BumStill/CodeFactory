# M304b liveness deadline 验收账本

| Requirement | 状态 | 证据 |
|---|---|---|
| R1 后台任务 liveness 截止时间使用毫秒 | done | `src-tauri/src/commands/chat.rs::m304b_real_background_task_uses_millisecond_deadline_and_expires`：真实 start 写入 epoch ms，断言 deadline 为 created_at + timeout_sec*1000；`src-tauri/src/agent/liveness_store.rs` 注明 background/wake/delivery 单位。 |
| R2 background_tasks 时间字段家族排查 | done | `docs/specs/feature-specs/m304b-liveness-deadline-ms.md` 的“时间字段家族排查”覆盖 Rust 工具、liveness、TypeScript 数据源及 SessionBackgroundTasks。 |
| R3 真实任务超时产生 deadline_exceeded | done | `src-tauri/src/commands/chat.rs::m304b_real_background_task_uses_millisecond_deadline_and_expires` 使用真实 ensure_schema/start，截止前无事件、截止后断言 deadline_exceeded 与 liveness_deadline_exceeded。 |
| R4 前端时间显示正确 | done | `src/lib/backgroundTasks.ts` 将 task 时间定义为 epoch ms；`src/components/SessionBackgroundTasks.tsx` 当前不读取或渲染 task 时间，不存在 1970 或遥远未来日期展示。 |
| R5 恢复唤醒真正启动新回合 | done | `src-tauri/src/commands/chat.rs::m304b_restart_wake_admission_starts_a_new_turn`：真实 SystemWake admission 后断言新 root turn 为 planning/active、run control active、thin state running。 |

## 最终验证

- 聚焦 M304b 测试：2 passed。
- liveness_store 回归：14 passed。
- thin state 回归：10 passed。
- Rust workspace：2560 tests passed。
- 前端：169 files、1171 tests passed；`pnpm build` 通过。
- 真机发版后验收：编排方观察安装重启后的后台恢复唤醒自动产生新回合，无需手工发消息。
