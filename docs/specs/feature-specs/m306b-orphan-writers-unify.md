# M306b：legacy_orphan 写入点统一（PR #1142 审计遗留）

## 背景
PR #1142（M306）修了活性监督路径：liveness_store.rs 新增 transition_legacy_orphan（同事务写 status_transition 事件），并让「工作区有未提交改动/交付未完成」的会话保持 active 且得到一次继续唤醒。真实误杀路径已修 ✓。
但 M306 R2 要求的「所有终态写入点走同一共用函数 + 源码扫描守卫」没做。origin/main 仍直接写 legacy_orphan、不经该函数的生产代码：
- src-tauri/src/agent/execution_workspace.rs ~4264、~4267
- src-tauri/src/agent/objective.rs ~6152
- src-tauri/src/agent/thin_state.rs ~716（M304 加过事件，但是另一套）
另：新增迁移 src-tauri/migrations/0028_objective_continuation_wakes.sql 为 0 字节空文件。

## 需求
- R1：把上述写入点（及穷举到的其它生产写入点）统一改为调用一个共用终态迁移函数；该函数基于 PR #1139（M293）引入的 objective 终态事务 helper 扩展，统一写 objective_events（event_type、actor、reason、previous_status）。不得保留第二套。
- R2：守卫测试：扫描 src-tauri/src 非测试代码，`SET status='legacy_orphan'`（及其它终态字面量写入）只允许出现在该共用函数内；新增绕过即失败。
- R3：execution_workspace.rs 那两处的判定条件也要遵守 M306 R3：工作区有未提交改动或交付未完成时不得置孤儿。
- R4：处理空迁移 0028：若无用则删除并确认 sqlx 迁移校验/已应用库不受影响（已应用的迁移记录如何处理要说明）；若有用补内容。务必先查清删除已应用迁移对现有用户数据库的影响，选不会让启动失败的方案。
- R5：测试用应用真实建库入口；先红后绿。
