# M316：删除从未使用过的功能（知识库、记忆、基准测试等）

## 背景
2026-12-03 架构体检：生产库有 29 张表从未写入过一条数据，对应功能等于没人用过。用户拍板：删。目的是减少维护面和界面噪音，不是重构。

## 范围（删除）
- 知识库：knowledge.rs、knowledge_watch.rs、tools/knowledge.rs、commands/knowledge.rs 及前端入口；表 knowledge_libraries/knowledge_documents/knowledge_chunks/knowledge_fts*（含 FTS 影子表）/retrieval_events。
- 记忆：memories、memory_settings 表，dispatch 的 list_memories/delete_memory/set_memory_enabled 操作及前端入口。（不影响会话上下文续接：那是 messages，不在本次范围。）
- 基准测试：benchmark.rs、benchmark_consistency.rs、commands/benchmark.rs 及前端入口；表 benchmark_runs/benchmark_trials。
- 进化评测：evolution_eval_runs/evolution_eval_case_results/evolution_active_memory/evolution_activation_receipts 及只服务于它们的代码（evolution_jobs 有数据，保留其主体）。
- 其他空表：task_journal/task_dependencies/task_attempts、improvement_candidates、candidate_revisions、candidate_reviews、assembly_manifests、context_recovery_intents、auth_capability_receipts、usage_budget_receipts、update_install_receipts_retired、session_title_jobs、feature_flags——逐一核实：只有建表、没有有效读写或读到空也只走默认值的，连同代码删除；仍被真实路径使用的保留，并在 PR 里写明理由。

## 要求
- R1 先写失败测试/检查：一个检查断言上述模块与 dispatch 操作已不存在、前端无入口；迁移测试：在含真实规模数据的 fixture 库上跑新迁移，断言目标表被删除、其他表行数不变。
- R2 迁移安全：DROP 前先确认表为空；不为空就跳过该表并写日志，不得删除有数据的表。迁移可重复执行。
- R3 界面：删除对应菜单、设置项、页面和文案；不留死链接；lightMode 审计等现有前端门禁通过。
- R4 README / 文档：删除这些功能的介绍，README-Update 写明原因。
- R5 量化：PR 正文给出删除前后 Rust/TS 行数和表数。
- R6 不碰：会话、消息、交付、模型路由、技能（skills）、学习（learning）等有数据的功能。

## 交付
ceiling: merged。安装后由编排者真机验收：应用启动正常、上述入口消失、表已删除、其余功能主路径正常。

### 交付前置条件
当前可信主分支仍把 `KB-001` 注册为有效场景。移除旧知识库模块后，本地统一场景门禁会报告 11 个 `KB-001` 测试目标缺失。已批准将 `KB-001` 替换为知识库退役验收：验证后端命令不再注册、资源中心不再显示知识库入口、技能管理仍可用。

仅改登记的普通 PR 无法先全绿合并：独立可信检查逐字节锁定 `docs/testing/scenario-registry.json`，而新验收必须引用真实存在的自动化，且在知识库仍存在的主分支上应当失败。依照 [场景测试治理](scenario-test-governance.md) 的 CF-STG-R23/R31，登记变更需要独立 external governance bootstrap；不得把旧测试改名冒充退役验收，也不得在产品 PR 中自行绕过门禁。
