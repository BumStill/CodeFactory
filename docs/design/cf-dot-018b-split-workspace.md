# CF-DOT-018B 续作｜会话分拆与在途控制

范围：1.199.1 报告的 `workspace_supervisor/split_workspace_folded`。#1270 已在主线，不改 thin 接管、审批、UI 或发布规则。仅合成 SQLite 与临时 Git。原卡的身份原则见 [首版设计](cf-dot-018b-active-retirement-design-20261214-v1.md)。

- 清理循环直接进 `repair_session_split_under_repo_lock`；chat 准入在准入事务前经 `repair_session_split`（先计数、再 ALLOCATION_LOCK）进入同一路径。均取 repo allocation lock 后重读；该锁不能排斥 `chat.rs` 的控制注册、停止与准入写入。扫描、租约年龄、旧进程号和 keeper 选择均不是退出证明。
- 以会话为边界，先查 active/cancel_requested（含尚未绑定目标的替换者）。有控制即延后整组，不重建缺失树、不生成救援引用、不动索引、目标、绑定或审批。读错不推断退出。交叉核对：合成双登记按创建时间选旧树，未修复时实际得到 `legacy_orphan/2` 而非 `active/1`。
- 竞争边界：仓库锁在外，SQLite `BEGIN IMMEDIATE` 内复核，控制先提交则跳过；恢复先取得写权则新控制只能在受保护写完成后提交。缺树重建单独保护；身份、选树和 donor 脏区/交付探测在事务外，最终写锁从救援引用开始覆盖 merge-tree、checkout、退役、关区、回合改绑。代价：实际执行分拆时，慢 Git 可能延迟其他 SQLite 写入。事务内只用同一连接，不嵌套取池。原脏区与交付保护不可降级；合法退出后按原选择、保全及归档规则继续，不迁移旧审批。Git 与 SQLite 不构成原子事务，错误沿用原救援与恢复预算。
