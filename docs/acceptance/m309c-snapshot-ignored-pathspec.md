# M309c 验收账本

| Req ID | 状态 | 证据 |
| --- | --- | --- |
| R1 | done | 临时 index 使用 Git 默认忽略规则；`src-tauri/src/agent/execution_workspace.rs::m309c_snapshot_respects_real_gitignore_and_preserves_index` 检查快照内容和原 index。 |
| R2 | done | `src-tauri/src/agent/execution_workspace.rs::m309c_requeues_only_legacy_snapshot_incidents` 验证历史快照失败可重新入队，其他 incident 与新耗尽记录不变。 |
| R3 | done | `src-tauri/src/agent/execution_workspace.rs::m309c_merged_pr_without_local_receipt_reclaims_or_rescues` 使用真实 Git 历史，覆盖祖先和分叉回收。 |
| R4 | done | `src-tauri/src/agent/execution_workspace.rs::m309c_archives_orphan_before_closing` 验证归档内容可读且原目录关闭。 |
| R5 | done | `src-tauri/src/agent/execution_workspace.rs::m309c_snapshot_respects_real_gitignore_and_preserves_index` 使用真实 .gitignore 和四个构建目录；旧 Git 命令先复现忽略路径错误。 |
| R6 | deferred | 原因：新版安装后一小时的同口径数据须在发布后测量；后续：编排方真机验收并回填 PR。 |

v1.156.0 真机基线（安装前 → +1h）：目录 338 → 332、占用 107G → 129G、cleanup_pending 249 → 170、incident 5 → 66；其余状态未提供。此数据不是本修复的实测结果。
