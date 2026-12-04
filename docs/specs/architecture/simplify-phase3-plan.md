# 减法阶段 3a：旧层盘点与删除顺序

本 PR 只交付计划，不启用迁移、不改变运行行为。需求原文见 [3a 规格](../feature-specs/simplify-phase3a.md)。代码行号固定在 `97ce540d51787252156c9fd2799aad6b179f6ca2`；除另注，Rust 路径相对 `src-tauri/src/`。表的决策是未来目标，不是现场已删。现库实际 116 张（含 `_sqlx_migrations`、FTS shadow，不含 `sqlite_%`）；规格 115 是历史数，未取得同口径的历史表名清单，不猜哪张是新增。下表覆盖现库 116 张，目标从严按物理表计（含 shadow），≤39。

## R1｜旧层切除边界

行数 `wc -l`，含测试、空行；是文件体量，不是可删承诺。替代指未来设计；薄层亦有旧依赖，先改调用边再删定义。入口和风险：

| 文件 | 行 | 调用/依赖证据 | 去处、删除风险 |
|---|---:|---|---|
| `agent/objective.rs` | 19016 | `agent/background_tasks.rs:1394` 实际查未交付目标；`agent/thin_derive.rs:2256` 所在晚唤醒路径还走旧诊断 | S4 从会话记录重放工作、停止、结算与恢复事实；不能用无 objective 判 ended，不能提前回收分支 |
| `agent/objective_supervisor.rs` | 4597 | `lib.rs:2659,2670,2735` 启动恢复及监督线程 | S3 接管各域事实，S4 删除通用巡检；重启不能丢活跃会话，不能重做副作用 |
| `agent/objective_diagnostics.rs` | 780 | `agent/thin_derive.rs:2256` 实际查死进程；`agent/history_session_smoke.rs:1029,1140` | S4 用运行事件/执行者事实，保留只读诊断及受控 reset 语义；防孤儿 run 被当活跃 |
| `commands/objective_health.rs` | 1830 | `lib.rs:2878` Tauri 命令注册；本文件 `:492` 读旧适配器能力 | S4 保持健康入口和兼容字段，改用会话状态与执行者；不能以删除端点掩盖故障 |
| `commands/objective_health_m287.rs` | 10 | `commands/mod.rs:32` 以 `#[path]` 挂接；本文件 `:7–10` 重导出 base；`lib.rs:2878` 注册命令 | S4 保留需兼容的输出，删除旧探针；防编排误读 |
| `agent/delivery.rs` | 20094 | `agent/background_tasks.rs:1573–1575` 调 Git 基元；`:12227` 是该文件挂的场景测试 | S2 拆出真实使用的 Git/工作区/授权原语，GitHub 是 PR/CI 单一真相；勿丢暂存范围、停止隔离、工作区身份 |
| `agent/delivery_run.rs` | 6766 | `agent/execution_workspace.rs:5518` 依赖 schema；`agent/delivery_recovery_smoke.rs:256` 查持久 run | S2 保留 active run 的收据、幂等键和授权撤销，移除本地交付状态机；避免重推或重复开 PR |
| `tools/delivery.rs` | 8347 | `tools/delivery.rs:275–276` 实际分流到薄入口；`agent/delivery_recovery_smoke.rs:432,442` 调 seed/rebind | S2 单路由薄入口而非删工具；原语和授权 clamp 先迁，旧测试未迁不能删 |
| `tools/delivery_m285.rs` | 17 | `tools/mod.rs:12` 注册 | S2 分流边界随薄路径收口；保留调用契约 |
| `tools/delivery_m285_policy.rs` | 88 | `tools/delivery.rs:275`、`tools/delivery_thin_m285.rs:144,165,169` | 不按旧文件整体删除；授权限制、撤销和拒绝并入唯一入口，防权限提升 |
| `tools/delivery_m285_tests.rs` | 374 | `tools/mod.rs:14`，文件 `:4` 调 policy | 把断言移到仍生产通行的路径，不能删门禁 |
| `agent/delivery_scenario_tests.rs` | 1371 | `agent/delivery.rs:12227` 测试子模块；文件 `:698` 调 delivery run | S2 重接相同断言到薄入口；避免只剩 mock happy path |
| `agent/delivery_scenario_repair.rs` | 162 | `agent/delivery_scenario_tests.rs:636` 子模块 | S2 测试迁移，保留真实 repair 拒绝和身份验证 |
| `agent/delivery_scenario_socket.rs` | 66 | `agent/delivery_scenario_tests.rs:639` 子模块 | S2 保留隔离 dispatch/socket 断言；勿测到真实用户实例 |
| `agent/delivery_recovery_smoke.rs` | 461 | `lib.rs:622,663` parent/worker 实入口 | S2 保留跨进程 receipt/rebind 检查，否则可能重放变更 |
| `agent/provider_recovery.rs` | 2277 | `agent/model_transport.rs:38` 生产导入，`:3919` 测试调用 store | S3 小范围 transport retry + 按回合记录输出游标/重试原因；防重复输出、错路由或消耗预算 |
| `agent/tool_recovery.rs` | 2078 | `agent/model_transport.rs:953`、`agent/tool_backend.rs:1325` | S3 副作用收据保留于事件流，未知结果不能盲重放 |
| `agent/browser_recovery.rs` | 1917 | `agent/tool_backend.rs:32,44` permit/action；`agent/objective_supervisor.rs:920,929` | S3 浏览器连接、租约和 permit 仍由实际执行者负责；只删跨域协调存储，防串 session |
| `agent/context_recovery.rs` | 626 | `agent/model_transport.rs:190,877` 接授权、查当前恢复 | S3 按会话记录恢复上下文；保留重试限额和授权绑定，别把补偿回合算成用户指令 |
| `agent/auth_recovery.rs` | 335 | `codex_auth.rs:435` 来源类型；`agent/objective_supervisor.rs:1014` 查 disposition | S3 真实 auth 结果/用户授权事件替换，保留来源核验；不把登录丢失变成自动重试死循环 |
| `agent/update_recovery.rs` | 589 | `agent/objective_supervisor.rs:798` 调 update resume；`commands/update_safety.rs:724` 写安装收据 | S3 保留安装收据/身份检查及启动接续；不能把安装完成与任务完成混为一谈 |
| `agent/liveness.rs` | 233 | `agent/execution_workspace.rs:541–542` PR wait 校验，`agent/liveness_store.rs:38` | S4 不变式取类型化执行者；保护未结算工作区 |
| `agent/liveness_store.rs` | 1217 | `agent/execution_workspace.rs:4934,4947` 回收保护；`agent/objective_supervisor.rs:1426` 周期调用 | S4 以事件、执行锁和工作区救援代替并行 lease；防双 executor、活跃根误删 |
| `commands/session_liveness.rs` | 31 | `lib.rs:2879` 指标命令入口 | S4 保留只读聚合契约，从会话事件求值；避免失去故障计数 |
| `agent/stop_fence.rs` | 626 | `commands/chat.rs:740,749` 停止交付并持久化通知 | S2 迁移 fence 存储，保留 stop 实际隔离；防停止后继续变更 |
| `tools/wakeup.rs`（部分） | 277 | `tools/mod.rs:275` 实际调 `execute_schedule`；本文件 `:145` 默认 `AgentDecided`；`agent/background_tasks.rs:1150,1170` 查/写计划 | S1 禁止模型自排定时唤醒，保留显式用户提醒、后台任务实际完成通知；不要误删后台命令的 source 字段 |

复核入口：`git grep -nE 'objective_health_m287|delivery_scenario_|spawn_objective_recovery_supervisor|AgentDecided' -- src-tauri/src`；`git grep -nE '::(objective|delivery_run|thin_state|thin_derive|thin_restart)::' -- src-tauri/src`。相邻而非整删：`startup_recovery.rs`（176 行，`lib.rs:2532,2601`）保留启动证据；`thin_derive.rs`/`thin_restart.rs`/`thin_state.rs` 是当前调用者，不是新的唯一真相：例如 `agent/background_tasks.rs:1361–1386` 同时推导结算与未完成交付，`:1394` 回查 objective，`:1412` 写薄状态。`tools/delivery_thin.rs`（855 行）受 `tools/delivery.rs:276` 调用，`tools/delivery_thin_m285.rs`（291 行，`:144–169`）仍判授权。S2/S4 迁移这些交叉点才允许移除旧表，不能只移除模块声明。

## R2｜表盘点

只读打开本机现库，不启动 app、不连 dispatch、不取正文或标识。以下命令只输出 schema 名称与聚合计数（活库计数会继续变；用一个读事务复核行数）：

```sh
set -eo pipefail
db="$HOME/Library/Application Support/com.codefactory.app/codefactory.db"
{ printf 'BEGIN;\n'; sqlite3 -readonly "$db" "SELECT printf('SELECT %Q,count(*) FROM \"%w\";',name,name) FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name;"; printf 'COMMIT;\n'; } | sqlite3 -readonly "$db"
```

合并 = 迁移必要事实并切走独立读写端，旧物理表最终移除；删除 = 无新主存储，仍需形成回滚包、查外键和确认不再读写。E = 新增唯一 append-only `session_events`（按会话排序、事件 ID 去重、事件版本可演进）；W = `execution_workspaces`；P = `permission_intents`；J = `evolution_jobs`；PM = `pm_work_items`；U = `model_usage_events`。下列是读写锚点而非所有调用者；SQL 复核：`git grep -inE "(from|join|into|update|delete from|table) +${table}([^a-z_0-9]|$)" -- src-tauri`，也须检查动态 SQL、迁移、FK/触发器、诊断与测试。保留表的引用可用同命令复核。

| 表 | 行数 | 决策 | 读写/归宿 |
|---|---:|---|---|
| `_sqlx_migrations` | 5 | 保留 | 迁移历史 |
| `assembly_manifests` | 0 | 合并 | E；`agent/memory_manifest.rs:299,476` |
| `auth_capability_receipts` | 0 | 合并 | E；`agent/auth_recovery.rs:173,197` |
| `background_tasks` | 2204 | 保留 | 实际后台作业身份 |
| `benchmark_runs` | 0 | 保留 | 基准实体 |
| `benchmark_trials` | 0 | 合并 | `benchmark_runs`，保留单 trial 关联；`benchmark.rs:1329,1810` |
| `browser_recovery_contracts` | 6 | 合并 | E；`agent/browser_recovery.rs:296`、`src-tauri/migrations/0014_browser_recovery_contracts.sql:213` |
| `candidate_reviews` | 0 | 合并 | J；`commands/evolution.rs:422,824` |
| `candidate_revisions` | 0 | 合并 | J；`commands/evolution.rs:456,812` |
| `chat_plan_events` | 2618 | 合并 | E；`agent/tool_backend.rs:4289,4328` |
| `chat_run_controls` | 15702 | 合并 | E；`agent/background_tasks.rs:1374`、`agent/history_session_smoke.rs:855` |
| `chat_session_cancel_intents` | 184 | 合并 | E；`agent/background_tasks.rs:1402`、`agent/execution_workspace.rs:9083` |
| `chat_task_segments` | 9330 | 合并 | E；`agent/history_session_smoke.rs:135`、`agent/persistence.rs:1121` |
| `chat_turn_state` | 9330 | 合并 | E；`agent/background_tasks.rs:749,2278` |
| `checkpoints` | 9214 | 保留 | checkpoint 浏览/恢复 |
| `closeout_scope_boundary` | 1 | 合并 | E；`agent/thin_derive.rs:4634,4639` |
| `context_recovery_intents` | 0 | 合并 | E；`agent/context_recovery.rs:296,360` |
| `cost_entries` | 51 | 保留 | 历史成本，不假设可从 U 重建 |
| `delivery_identity_revisions` | 261 | 合并 | E；`agent/delivery_run.rs:1355,2687` |
| `delivery_mutation_intents` | 546 | 合并 | E；`agent/delivery_recovery_smoke.rs:179`、`agent/delivery_run.rs:1719` |
| `delivery_run_events` | 309387 | 合并 | E（只带不可重建事实，老数据可归档）；`agent/delivery_run.rs:333,1119` |
| `delivery_runs` | 165 | 合并 | E；`agent/delivery_run.rs:361,881` |
| `delivery_stop_fences` | 156 | 合并 | E；`agent/delivery_run.rs:594,2912` |
| `endpoint_daily_balances` | 11 | 保留 | 预算来源 |
| `evolution_activation_receipts` | 0 | 合并 | J；`commands/evolution.rs:443,1019` |
| `evolution_active_memory` | 0 | 合并 | J；`agent/user_context.rs:115,348` |
| `evolution_eval_case_results` | 0 | 合并 | J；`commands/evolution.rs:672,1335` |
| `evolution_eval_runs` | 0 | 合并 | J；`commands/evolution.rs:425,570` |
| `evolution_job_events` | 1392 | 合并 | J；`commands/evolution.rs:158`、`commands/learning.rs:496` |
| `evolution_jobs` | 174 | 保留 | Evolution 实体，保留审核版本/撤销关联 |
| `execution_workspace_cleanup_attempts` | 183 | 合并 | W；`agent/execution_workspace.rs:1869,3171` |
| `execution_workspace_repo_locks` | 0 | 合并 | W，同一 repo 原子排他；`agent/execution_workspace.rs:3848,3875` |
| `execution_workspace_rescues` | 4 | 合并 | W；`agent/execution_workspace.rs:984,1020` |
| `execution_workspaces` | 562 | 保留 | 管理根、分支、救援身份 |
| `feature_flags` | 0 | 合并 | `user_preferences`；`agent/memory_manifest.rs:259,276` |
| `gate_events` | 5587 | 合并 | E；`agent/permission_gateway.rs:584,1632` |
| `improvement_candidates` | 0 | 合并 | J；`commands/evolution.rs:455,798` |
| `knowledge_chunks` | 0 | 保留 | 知识检索 |
| `knowledge_documents` | 0 | 保留 | 文档元数据 |
| `knowledge_fts` | 0 | 保留 | SQLite FTS 虚表；`knowledge.rs:373` |
| `knowledge_fts_config` | 1 | 保留 | SQLite FTS 管理读写 |
| `knowledge_fts_content` | 0 | 保留 | 同上 |
| `knowledge_fts_data` | 2 | 保留 | 同上 |
| `knowledge_fts_docsize` | 0 | 保留 | 同上 |
| `knowledge_fts_idx` | 0 | 保留 | 同上 |
| `knowledge_fts_pending` | 0 | 保留 | 应用索引待处理队列；`knowledge.rs:372–373` |
| `knowledge_libraries` | 0 | 保留 | 知识库实体 |
| `learning_events` | 11 | 合并 | E/J，按主体；`agent/user_context.rs:126,298` |
| `memories` | 0 | 保留 | 用户记忆 |
| `memory_settings` | 0 | 合并 | `user_preferences`；`agent/long_term_memory.rs:291,300` |
| `messages` | 141095 | 保留 | 消息内容；E 仅记录消息身份与顺序，不重复正文 |
| `model_availability_waits` | 17 | 合并 | E；`agent/background_tasks.rs:1139,3349` |
| `model_route_attempts` | 12129 | 合并 | E；`agent/persistence.rs:51,1423` |
| `model_transient_retries` | 2 | 合并 | E；`agent/thin_state.rs:1125`、`agent/usage_windows.rs:434` |
| `model_usage_events` | 67642 | 保留 | 使用量明细 |
| `objective_bindings` | 9197 | 合并 | E；`agent/browser_recovery.rs:1271`、`src-tauri/migrations/0010_permission_intents.sql:147` |
| `objective_decisions` | 2589 | 合并 | E；`agent/objective.rs:4392,7821` |
| `objective_events` | 24960 | 合并 | E；`agent/background_tasks.rs:768,3260` |
| `objective_evidence` | 50 | 合并 | E；`agent/objective.rs:5131,7689` |
| `objective_incidents` | 32 | 合并 | E；`agent/history_session_smoke.rs:242,327` |
| `objective_recovery_attempts` | 125 | 合并 | E；`agent/context_recovery.rs:144,504` |
| `objective_remediations` | 2063 | 合并 | E；`agent/browser_recovery.rs:400,1359` |
| `objectives` | 762 | 合并 | E；`agent/browser_recovery.rs:1264`、`src-tauri/migrations/0010_permission_intents.sql:142` |
| `pending_steer_messages` | 8 | 合并 | E；`commands/interjections.rs:114,144` |
| `permission_action_receipts` | 1 | 合并 | P/E；`agent/permission_intent.rs:1017`、`src-tauri/migrations/0010_permission_intents.sql:161` |
| `permission_intents` | 950 | 保留 | 授权事实和作用域，不可用日志替代强校验 |
| `pm_decisions` | 1 | 合并 | PM；`agent/tool_recovery.rs:1048`、`commands/pm_runtime.rs:267` |
| `pm_events` | 8 | 合并 | PM；`agent/tool_recovery.rs:1047`、`commands/pm_runtime.rs:231` |
| `pm_idempotency` | 3 | 合并 | PM，保留唯一约束；`commands/pm_runtime.rs:222` |
| `pm_work_items` | 3 | 保留 | PM 工作项 |
| `project_pm_sessions` | 2 | 保留 | PM 会话关联 |
| `provider_output_checkpoints` | 15233 | 合并 | E；`agent/model_transport.rs:4782`、`agent/provider_recovery.rs:838` |
| `provider_route_attempts` | 18366 | 合并 | E；`agent/model_transport.rs:3691`、`agent/provider_recovery.rs:670` |
| `provider_route_episodes` | 1462 | 合并 | E；`agent/model_transport.rs:5339`、`agent/provider_recovery.rs:470` |
| `queued_dispatch_messages` | 31 | 合并 | E；`agent/tool_recovery.rs:1049`、`commands/queued_delivery.rs:171` |
| `recovery_capabilities` | 12 | 删除 | `agent/objective.rs:2305` 读、`:2325` 写；只在域适配器改用实际执行能力后删注册副本 |
| `retrieval_events` | 2 | 合并 | E；`commands/evidence.rs:226`、`knowledge.rs:1483` |
| `session_audit_events` | 12964 | 合并 | E；`agent/background_tasks.rs:1505,1614` |
| `session_delivery_refs` | 91 | 合并 | E；`agent/stop_fence.rs:318`、`commands/git_remote.rs:622` |
| `session_liveness_events` | 8846 | 合并 | E；`agent/liveness_store.rs:164,183` |
| `session_liveness_leases` | 52 | 合并 | E；`agent/liveness_store.rs:109,485`；唯一执行者由运行事务/锁保证 |
| `session_title_attempts` | 937 | 合并 | E；`session_title.rs:504,970` |
| `session_title_jobs` | 0 | 合并 | E；`session_title.rs:464,482` |
| `sessions` | 620 | 保留 | 会话身份，不作为第二套状态机 |
| `side_effect_observation_contracts` | 3779 | 合并 | E；`agent/tool_backend.rs:1925,2346` |
| `side_effect_receipts` | 6834 | 合并 | E；`agent/browser_recovery.rs:1290`、`src-tauri/migrations/0014_browser_recovery_contracts.sql:113` |
| `task_attempts` | 0 | 合并 | `task_runs`；`storage/tasks.rs:138,207` |
| `task_dependencies` | 0 | 合并 | `task_runs`；`storage/tasks.rs:862,873` |
| `task_journal` | 0 | 合并 | E，任务键可查；`agent/journal.rs:157,587` |
| `task_runs` | 104 | 保留 | 有独立身份的任务记录 |
| `thin_delivery_refs` | 202 | 合并 | E；`agent/background_tasks.rs:2326`、`agent/objective.rs:3105` |
| `thin_delivery_revocations` | 3 | 合并 | E；`agent/thin_derive.rs:616`、`commands/session.rs:206` |
| `thin_external_observations` | 195 | 删除 | `agent/thin_derive.rs:187,319` 写、`:459,648` 读；现态问 GitHub，保留活跃身份/去重事件不保留观察副本 |
| `thin_invalid_pr_history` | 2 | 合并 | E；`agent/thin_derive.rs:121` |
| `thin_pr_failure_wakes` | 197 | 合并 | E；`agent/thin_derive.rs:273,683` |
| `thin_pr_progress` | 6 | 删除 | `agent/background_tasks.rs:1562` 读、`agent/thin_derive.rs:286` 写；实际 PR/CI 状态来自 GitHub，保留 E 的通知去重键 |
| `thin_restart_claims` | 25 | 合并 | E；`agent/thin_restart.rs:105,504` |
| `thin_restart_interruptions` | 110 | 合并 | E；`agent/thin_derive.rs:1732`、`agent/thin_restart.rs:25` |
| `thin_session_state` | 356 | 删除 | `agent/thin_state.rs:243` 写、`:293` 读、`:199–200` 触发器；先搬历史状态中的独有事实，投影重算，不另存权威状态 |
| `thin_system_wake_roots` | 6985 | 合并 | E；`agent/background_tasks.rs:1400`、`agent/long_term_memory.rs:543` |
| `thin_wait_notes` | 96 | 合并 | E；`agent/thin.rs:57,63` |
| `thin_wake_streak` | 6 | 合并 | E；`agent/background_tasks.rs:1581,1789` |
| `tool_calls` | 61852 | 保留 | 工具参数/输出实体，E 保留引用和结果事实 |
| `tool_recovery_call_links` | 6844 | 合并 | E；`agent/objective.rs:6878`、`agent/tool_backend.rs:1705` |
| `tool_recovery_contracts` | 3049 | 合并 | E；`agent/tool_recovery.rs:207`、`src-tauri/migrations/0015_tool_recovery_contracts.sql:138` |
| `tool_recovery_reconciliations` | 154 | 合并 | E；`agent/tool_backend.rs:5351`、`agent/tool_recovery.rs:707` |
| `update_install_receipts` | 21 | 保留 | 跨安装进程证据，不绑旧 objective |
| `update_install_receipts_retired` | 0 | 合并 | `update_install_receipts` 保留撤销状态；`commands/update_safety.rs:436,2421` |
| `usage_budget_receipts` | 0 | 合并 | U；`commands/costs.rs:711`、`commands/usage_acceptance_tests.rs:869` |
| `usage_migration_receipts` | 1 | 合并 | `usage_tracking_metadata`；`storage/db.rs:689`、`commands/usage_acceptance_tests.rs:568` |
| `usage_tracking_metadata` | 1 | 保留 | 可重放账务迁移的版本/回执 |
| `user_preferences` | 4 | 保留 | 用户配置，不混入 E |
| `vision_descriptions` | 9 | 保留 | 视觉投影缓存，与架构减法无关 |
| `wakeup_alerts` | 156 | 合并 | E；`agent/background_tasks.rs:1728`、`agent/objective_diagnostics.rs:412` |
| `wakeup_schedules` | 6690 | 保留 | 以后只接受用户明确设定的提醒，旧 agent 记录归档 |
| `workspace_recovery_budget` | 132 | 合并 | W/E，实际 claim 才扣预算；`agent/background_tasks.rs:1357,1424` |

合计：32 张保留、80 张合并、4 张删除；新建 E 一张，全部收缩后预计 33 张。实际物理表数以只读 SQL 为准，不把停止读写算作删表；若另需物理表保存约束，须逐张列出并仍守住总预算。

## R3｜实施顺序（五个独立 PR）

**通用发布门**：每片先写并运行本片过不了的真实入口验收，再改实现。Rust 基线为当前 `git ls-files 'src-tauri/*.rs' | while IFS= read -r f; do wc -l < "$f"; done | awk '{s+=$1}END{print s}'` 的 285742 行，包含 Rust 测试/生成但已追踪文件等；与体检 25.4 万未证实同口径。切片行数是净减预算，不是实测；每片记录前后同命令与同口径 SQL，未抵预算时列明剩余文件，不得为凑数删断言。五片现有预算合计净减 **32,200 行**，预计剩 **253,542 行**（285,742 − 32,200）；达到严格小于 150,000 行还需至少净减 **103,543 行**。本计划不承诺填平该差额，不调整任何一片的 Rust 预算。

### 差额候选（体量不是可删量）

| 候选 | 实测体量 | 是否建议另审 |
|---|---:|---|
| 旧层之外的独立 Rust 测试和场景脚手架样本 | 9,454 行 | 是。优先审重复夹具和重复入口；保留行为断言与真实路径。未统计嵌入产品模块内的测试，不把样本当全量。 |
| CI／治理和相邻运维脚本 | 30,786 行（约 3.1 万） | 是，单独评估维护成本，保留信任根与门禁；不在 Rust 口径内，不能抵扣 103,543 行。 |
| 旧层之外的产品功能样本（视觉、会话标题、学习、成本） | 8,403 行 | 是，须先核对使用与用户承诺；不建议仅凭行数移除。 |
| M316 的零使用功能候选（知识库、基准测试、记忆相关模块） | 7,656 行 | 由 M316 单独审，不在五片重复记账。是候选文件总长，含共用逻辑；不含混在 Evolution 等模块中的待辨认代码，不是已删除行数。以 M316 的空表与真实调用核对决定去留。 |

统计可复算：以本节 Rust 基线同一追踪文件集逐文件 `wc -l`。脚手架样本取 `tests/` 路径、`_test.rs` / `_tests.rs` 或 `_smoke` 后接下划线、点或斜杠，排除包含 `delivery_scenario` 或 `delivery_recovery` 的路径；产品样本取 `src-tauri/src/vision/`、`session_title.rs`、`commands/{learning,costs}.rs`；M316 样本取 `src-tauri/src/` 下 `knowledge.rs`、`knowledge_watch.rs`、`tools/knowledge.rs`、`commands/knowledge.rs`、`benchmark.rs`、`benchmark_consistency.rs`、`commands/benchmark.rs`、`agent/long_term_memory.rs`。脚本按 `git ls-files .github scripts tools` 中 `py/mjs/js/sh/ps1/yml/yaml/ts` 扩展名合计。候选不是对五片之后的完整分类，不可相加当成净减量。

**独立上线与回滚：先扩后缩（expand/contract）。** 每片先做兼容的增量变更，新路径上线后停止读写本片旧表；本片切换的旧表连同结构和数据原样保留，可只供旧版读取。常规回滚只需停止新版并装回 N-1，旧版继续使用原表；用合成旧库验证旧版能打开并跑通主路径，不增设回写或双写。旧版只会看到兼容数据，不承诺能解释仅新版记录的状态；回退前结束或暂停进行中的任务，验证不会重复外部动作。单用户桌面应用已有每日数据库备份，异常恢复时兜底，不作为常规回滚步骤。

**物理收缩另行验收。** 上一片的新路径稳定运行满一个发布版本，并确认旧表已无活跃读写、N-1 也不再依赖后，才可在下一片或最后一片删除旧表。S5 当片刚停用的表须等 S5 稳定一个版本再清理；未满足条件就推迟物理删除，不为表数达标提前删除。编排方每片发版安装后在真实应用验证以下入口，并查安装前后会话、PR 和工作区证据；本 PR 无运行变更，不操作真实应用。

1. **S1：M314 的有执行者等待。** 只允许后台任务结束、PR/CI 状态变化、等待用户三种会话等待；精确的 release run 结束挂为具体后台任务完成信号，不引入第四种等待；用户显式提醒独立调度，不能成为模型自动续跑入口。无执行者继续在本回合推进或转问用户，写 `events.log`。迁移 pending `agent_decided`：有可验证任务/PR 身份才接到对应观察者，不按 prompt 猜目标；否则进入 waiting_user 并说明，不误 ended。用共享观察者限速，同一变化去重、重连重读；禁止通用定时兜底。合入 M314 R1–R8、R9/R10：下一工具调用边界交付 steer，stop 明示转交/被丢弃的排队消息；R12 旧入口退役前按 after_sec 接受双字段且明确告知（可复用 `4e7534297`，需独立核验可用），退役后双字段不能打开旧路径；重复错误到阈值转换为可执行处理或等用户。`connect_startup` 下重启、无 actor、PR 红→绿只唤醒一次、后台完成、权限等用户和实际双字段用合成旧库复现。真实 `RTE-005`、`HLT-003`、`HLT-004`、`UI-005`；首个 24 小时新增 agent 定时 = 0、无孤儿等待、每小时同签名重复 ≥5 的会话为 0；连续 3 次无进展和重复错报警要留事件。预算净 Rust −200 行；物理表 116→116（第一片用现表）。回退前停止当前执行器；回退验收不复活已取消的 timer，新旧执行器不能同时消费。
2. **S2：交付唯一入口（含 M314 R11）。** 先按当前仓库+分支向 GitHub 查 PR，找到即记录 PR 身份并进入 CI/PR 事件等待，不做重复交付、不重复提示；保留 ceiling、撤销、stop、scope、关闭 PR 与 head 变化的拒绝语义。先迁 Git 原语和测试，再停止读写 `delivery_run*`，原表保留。真实 `CXD-002`、`HLT-001`、`HLT-004`、`RTE-004`；安装版对同分支二次调用只见同一 PR，过期 head/撤销授权不能入队，push 完成后重启不再推。净 Rust −12000；至少停止读写 `thin_external_observations`、`thin_pr_progress`，原表保留；检验回退不会重发已知变更。
3. **S3：按域保留实际执行者，移除恢复镜像。** transport 写已接受输出与重试事实；browser/tool 依赖 permit、实际收据与幂等键；auth 不越过授权；update 不越过安装回执。先改 startup 的域调用，保留未证实副作用为待核验而非自动重试。真实 `RTE-001`/`002`/`003`（完整 ID：`RTE-001`、`RTE-002`、`RTE-003`）、`UI-004`、`UI-009`、`HLT-002`；在实际工作区重连、重启、重获权限，不复制输出/动作。净 Rust −4000；至少停止读写六张旧表（auth、browser、context、provider 三表），原表保留；结果未知时不能因缺收据重放。
4. **S4：切走 Objective/liveness 和并行薄状态。** 先把 run、暂停、停止、排队、项目回收边界和最终验证写成事实；`connect_startup` 重读记录，只有未结算且有执行源才续，不能用失效 objective 判结束。健康与诊断保留 API 兼容，按事件输出执行源、未满足检查和下一行动。真实 `HLT-002`、`HLT-003`、`HLT-004`、`HLT-005`、`CXD-001`、`RTE-004`、`UI-003`。安装版暂停/重启/继续与活跃及停止 worktree 不能相混。净 Rust −14000；至少停止读写八张 objective 表和 liveness 双表，原表保留；验证回退不会重启用户已停止的会话。
5. **S5：合表与清最后的双写。** 审核 R2 每个剩余依赖，按业务主键/约束维持检索、权限、账务、审核等语义，删除旧 schema 初始化和重复投影；避免跨业务大 JSON 把外键/唯一约束变成约定。真实 `DAT-001`、`KB-001`、`UI-010`、`UI-011`、`CXD-002`、`RTE-005`；安装版比对历史知识索引、审核回滚、成本、授权账本及排队状态。净 Rust −2000。本片停止读写最后一批旧表并原样保留；仅对满足稳定期和 N-1 兼容条件的前片旧表执行物理删除。全部收缩后物理表 ≤39（含 E 和所有保留项）；重跑 SQLite 写争用和升级／降级验收，未满足条件的表不删。

## R4｜冻结单处置

| 待处理 | 判定 | 核对依据、接手点 |
|---|---|---|
| M313 | 仍需做，S1 后复核；S4 移除根因 | 原单要求重启时间线，`agent/background_tasks.rs:1394` 仍查 open objective，不能凭去 timer 假定修好。复用 S1 restart 用例，S4 还要证实 active worktree 未被回收。 |
| M307 | 删除旧层后自然消失（仅旧误判路径；S4 验证） | 冻结单指出旧 `failed_internal` 且无 unmet check；旧 decision 表退出后用真实验收/具体失败事实，PM 已验收工作不能重试。用原单合成形状验证，不宣称现在已修。 |
| M292 | 仍需做，S5 后 | 原单是 `/v1/models` 能力过滤而非会话状态；保留 `custom_models`，以 `UI-015` 模型目录回归。 |
| M297 | 仍需做，S2 后 | `src/components/ModelPicker.tsx:235` 渲染选择器；薄交付不会自行删 UI。独立验证内部 default 不写 trailer。 |
| M294 | 仍需做，S2 后 | squash 队列/release planner 独立于 app 交付状态机；原单证据 `6ba2da874`。另走信任根审批，不在此修改。 |
| CM-1b | 仍需做，S5 后且任何云端开放执行之前 | 冻结单 #1124 审计是云节点授权边界、费用与拉黑；删除桌面旧层不覆盖该进程。保持无云工具，不以冻结为由开放。 |
| CM-2 | 新功能冻结期不做 | 原单依赖云 ModelRouter，自动模型/effort 路由不是旧层收口。 |

## R5｜外部复用评估（不引入依赖）

固定 `openai/codex@854d10d553c75b248cbec5abf42f93b241d2d78c`：[LICENSE](https://github.com/openai/codex/blob/854d10d553c75b248cbec5abf42f93b241d2d78c/LICENSE) Apache-2.0；[execpolicy](https://github.com/openai/codex/blob/854d10d553c75b248cbec5abf42f93b241d2d78c/codex-rs/execpolicy/src/lib.rs#L7-L31) 导出 `Policy`、`Decision`、`PrefixRule`、`PolicyParser`；[sandboxing](https://github.com/openai/codex/blob/854d10d553c75b248cbec5abf42f93b241d2d78c/codex-rs/sandboxing/src/lib.rs#L1-L70) 导出 `SandboxManager`、spawn 和平台适配，涉及 protocol、Windows 和 Linux 辅助程序、macOS Seatbelt。不是直接把 crate 名写入 Cargo 就得到同等隔离。

| 本地层 | 可复用边界 | 必须保留 |
|---|---|---|
| `permission_gateway` | execpolicy 作为已解析命令规则 match/allow/prompt/deny 的子实现；sandboxing 约束子进程文件系统/网络 | 会话来源、cwd/已注册 root（`agent/tool_backend.rs:2759`）、权限 UI/事件（`commands/chat.rs:593`）、非 shell 工具、交付 ceiling；规则失败不降级为允许 |
| `permission_intent` | 规则结果/沙箱 profile 可作为意图输入 | `agent/permission_gateway.rs:598,654` 的 observation 与 action signature；`agent/permission_intent.rs:1017` 的动作收据，授权绑定、撤销和跨重启防重放均不是上游职责 |
| `trusted_git` | 只复用纯 argv 匹配和一般的 OS 写范围；将确定安全的只读动作交给规则引擎 | `agent/permission_gateway.rs:181–187,279–289` 的写操作/无法证明/自有 remote 审查，不能用命令前缀替代 repo、remote、分支归属与 GitHub 变更授权 |

决策：先在冻结结束后做离线对照，优先评估抽取纯规则层而非搬整套 sandboxing。搬用规则层维护代码少，但必须锁定版本并承担 workspace 依赖、规则语义变化、许可证/NOTICE 和升级回归；完整 sandbox 复用的成本更高，还要打包平台 helper、验证 Tauri 子进程与签名、运行在原生 Windows/macOS 用户环境。照写薄适配器迁移成本低、保留本地契约，但平台隔离与命令策略自行实现的长期测试成本高；不重写 OS 安全机制。试点必须用合成配置确认允许、拒绝、未知命令、工作区写限制、子进程继承、授权撤销与代理不可用时的 fail-closed，不用联网成功作为隔离证据。尚未做性能、许可传递依赖、平台签名实测，不能据此移除本地防线。

## R6｜验收与交接

Spec Harness：原规格逐字，R1–R6 可追溯；AI Collaboration：只读取仓库、冻结单、上游固定版本与本机表名/聚合计数；审查重点为入口是否真的调用、是否把外部状态缓存当权威、重启与回滚是否丢授权或副作用。Compatibility/Observation/Release 是各执行片门禁，不是文档 PR 已验收项；本 PR 不改变 UI、payload、二进制、数据库或注册表。不跑真实应用：编排方发布安装各片后按上述案例验收。文档验证检查所有库表恰好分类一次、目标物理表预算、注册场景 ID、原规格和仅文档变更；scenario gate 与 README contract 另跑。结论与预算需由合并后独立审计复核，不把未来的运行验收标记为通过。
