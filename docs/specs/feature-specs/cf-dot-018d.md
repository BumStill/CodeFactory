# CF-DOT-018D 归档工作区与新请求

## 主路径与设计
R1：同项目同会话追加独立请求。聊天准入写事务中核对唯一旧目标、紧邻回合、控制与修订、项目路径、租约及副作用。仅切换已收尾的 thin 旧执行；沿用受审计的状态迁移，保留 closed 与历史，清除旧交付授权和上限，按新输入确定权限。提交后走原 Git 分配及模型路径，不重放旧执行。

R2：已绑定、歧义、未收尾、待审批、待处理工具或未对账副作用不允许切换。无可验证 Git 项目不返回主目录。启动失败已 ended 时清理当前执行并发出 failed_setup，而非模型等待。无 UI、调度、签名或门禁变更。

## 验证与边界
`pnpm test:rust:fast --lib archived_workspace_new_request`：临时文件 SQLite 重开，临时项目 git init/commit 和真实 worktree。修复前失败 `managed workspace is not attachable in state closed`。修复后覆盖旧 read_file 完成日志、待处理工具、未完成回合、副作用标记、相同根并发唯一准入、重复拒绝、旧授权失效、独立路径、闭合记录不变、本地模型夹具 verified-local-answer。非测试 cargo check 通过。未访问用户库，未启动额外桌面实例。

## 历史兼容验收
追加混合历史后先红（两次准入都被拒），修改后 1/1 通过。无目标的 bash error/denied、deliver_changes blocked，已退出、失败、超时且无 wake 的后台记录，与已收尾重启、被取代、启动失败记录均保留。当前租约须精确匹配进程、控制、根和会话，且未绑定旧目标；旁路请求无此豁免。

Spec / Compatibility / Observation / AI Collaboration：评审重点为已完成控制不单独构成安全证明，SQLite 写事务不包含 Git 或网络操作。改动与测试在同一准入文件串行进行。Release：按常规批次，签名安装包上线后需以隔离会话复核终态及新消息回执；回滚用代码回退，不重挂归档目录、不恢复已清除授权。
