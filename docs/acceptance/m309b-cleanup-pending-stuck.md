# M309b 验收账本

| Req ID | 状态 | 实现与验证证据 |
| --- | --- | --- |
| R1 | done | 无登记 PR 时核对基线、远端跟踪引用及已合并 PR 的 head，保留远端分支，只回收本地托管 worktree 与分支。`src-tauri/src/agent/execution_workspace.rs::m309b_startup_db_reclaims_clean_and_rescues_unique_and_dirty_worktrees` |
| R2 | done | 不以 main 祖先关系否决 squash 合并；真实 Git squash 历史与注入的 forge 合并观测覆盖该路径。`src-tauri/src/agent/execution_workspace.rs::m309b_startup_db_reclaims_clean_and_rescues_unique_and_dirty_worktrees` |
| R3 | done | 无登记 PR 的独有提交和脏文件在删除前由永久 rescue ref 保全，关闭回执保留该引用。`src-tauri/src/agent/execution_workspace.rs::m309b_startup_db_reclaims_clean_and_rescues_unique_and_dirty_worktrees` |
| R4 | done | 复现旧 SQL 因 objective 状态过滤跳过待清理行（scanned=0）；新筛选也接管缺少到期时间的历史租约，缺少 Git 身份的条目记录 incident。`src-tauri/src/agent/execution_workspace.rs::m309b_startup_db_reclaims_clean_and_rescues_unique_and_dirty_worktrees` |
| R5 | done | 启动和每小时清理，分批推进；删除、快照及检查错误沿用有界重试和 incident 回执。`src-tauri/src/agent/execution_workspace.rs::m309_repeated_remove_failures_become_incident` |
| R6 | done | 通过生产 `connect_startup` 创建隔离 SQLite，使用真实 Git worktree，覆盖本地回收、脏文件、独有提交、squash 和中断续跑。`src-tauri/src/agent/execution_workspace.rs::m309b_startup_db_reclaims_clean_and_rescues_unique_and_dirty_worktrees` |

## 真机验收

编排方提供的 v1.153.0 基线：338 个目录，105G，249 条 `cleanup_pending`。新版发布安装后一小时，由编排方复测相同口径的目录数、占用、各状态计数及回收审计；本地集成测试不替代该测量。
