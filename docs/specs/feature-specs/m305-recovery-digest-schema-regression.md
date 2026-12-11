# M305（紧急）：v1.148.0 回归——工具恢复摘要查询不存在的列，后台任务/唤醒/记忆/PM 工具全部报错

Release-Urgency: immediate

## 真机证据（12-02 10:43，v1.148.0）
- PM 会话 8e41853a 调 pm_create_work_item：台账已写入、工作会话已启动，但工具返回 error：
  `settle generic Tool recovery contract: error returned from database: (code: 1) no such column: updated_at`，PM 回合随即中断（第二个工作项没登记）。
- 根因：PR #1137（PM-1e，提交 c9f3b8f）新增 `src-tauri/src/agent/tool_recovery.rs::session_system_state_digest`，其中
  `SELECT id,status,COALESCE(command,''),COALESCE(updated_at,0) FROM background_tasks ...`
  —— 生产库 background_tasks 没有 updated_at 列（列为 id session_id root_turn_id command cwd source status exit_code pid process_started_at output_path created_at finished_at timeout_sec wake_state）。
- 该摘要被 `schedule_wakeup | wakeup_cancel | background_task_start | background_task_stop | memory_save` 的 precondition 以及 `session_tasks` 资源（delegate_tasks / dispatch_parallel_tasks / pm_*）的 settle 使用 → 这些工具在任何会话里都会报错。后台等待 CI、定时唤醒是所有交付会话的常用路径，属于全局回归。
- 测试为何没抓到：测试用手写 CREATE TABLE 夹具，列与生产迁移不一致。

## 需求
- R1：修正 session_system_state_digest（及同文件 pm_runtime_digest、session_tasks_digest 等所有新加 SQL）只引用生产 schema 真实存在的列；background_tasks 用 finished_at/wake_state 等真实字段表达变化。
- R2：防同类：新增测试——用应用**真实的建表/迁移入口**（与生产启动相同的 ensure_schema/migrate 链）创建数据库，然后对 tool_recovery.rs 里每一个 digest 函数、以及 plan_for 覆盖的每个工具名实际执行一次 precondition + settle，断言不报错。不得用手写 CREATE TABLE。
- R3：settle 失败（观察/摘要查询本身出错）时，若工具副作用已真实落库，不得把回合直接打断成 error 而让 agent 失去后续步骤；至少要返回可继续的结果并记录观察失败（与 M287 活性不变式一致）。说明取舍。
- R4：PR 列出受影响工具清单与修复前后真实入口测试结果。先红后绿。
- R5：PM 工具在 standard 权限的 PM 会话里仍逐次审批（session.policy.ask）——PM-1e R2 要求台账写入无需审批。查清 PM 会话的权限从哪来（project_pm_sessions.permission_mode=standard），按 R2 处理：PM 台账写入（create/update/message）在 PM 会话内免审批；pm_start_worker 保持「工作会话权限不高于 PM」。

## 不做
- 不放宽 bash/MCP 不可核对改动的拒绝。
