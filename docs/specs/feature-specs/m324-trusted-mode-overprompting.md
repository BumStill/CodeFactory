# M324：信任模式本地审批收敛

## 需求与边界

按用户任务文件 R1–R5 执行。Spec、Compatibility、Payload、Observation、AI Collaboration Harness 适用。远端写仍遵循现有交付授权，用户 deny 和门禁绕过 deny 优先；不得因检测到嵌套 Seatbelt 失败便猜测外层策略安全。

## 匿名现场证据

只读查询应用 SQLite 的 `permission_intents`、`gate_events`、`sessions`、`execution_workspaces`；不记录真实 session/objective ID、用户消息、生产路径或原始参数。任务快照写 18 次，当前数据库同日实际 20 次（A 10、B 10），均为 trusted，会话内还存在 sandbox/allow 38、denylist/deny 4、text-proof/ask 20。

| 编号 | 匿名命令形状 | 实际 rule |
| --- | --- | --- |
| A01 | HOME 路径、add && commit | trusted.git.unproved |
| A02 | git add | trusted.git.unproved |
| A03 | git commit | trusted.git.unproved |
| A04 | add && commit | trusted.git.unproved |
| A05 | merge && add | trusted.git.unproved |
| A06 | git commit | trusted.git.unproved |
| A07 | add 与复合 && | trusted.git.unproved |
| A08 | commit 与复合 && | trusted.git.unproved |
| A09 | add 与复合 && | trusted.git.unproved |
| A10 | commit 与复合 && | trusted.git.unproved |
| B01 | HOME、分号、管道、apply | trusted.git.unproved |
| B02 | cache、分号、&&、管道、apply | trusted.git.unproved |
| B03 | HOME、分号、管道、apply | trusted.git.unproved |
| B04 | HOME、&&、apply | trusted.git.unproved |
| B05 | HOME、后台日志、分号、管道、merge | trusted.git.unproved |
| B06 | cache 内 worktree add | trusted.git.unproved |
| B07 | cache、switch && merge | trusted.git.unproved |
| B08 | 只读查看、HOME、日志、cache、分号、管道 | trusted.shell.unproved |
| B09（快照外） | HOME、cache、&&、测试可执行文件 | trusted.shell.unproved |
| B10（快照外） | cache、分号、worktree | trusted.git.unproved |

上述 rule 和 text-proof/ask 可确定均进入 `authorize()` 的 sensitive 回退分支，未获得 sandbox 豁免，再由 `git_entry` 区分 GitWrite/Unprovable。历史记录没有保存每次 `resolve()` 失败原因，不能从当前机器探测倒推出每一次当时的失败原因，更不能把分号/HOME/日志路径当作沙箱失败的证据。按 `permission_intents.objective_id` 与登记表逐条连接，B01–B06 没有匹配的工作区登记，其余 14 项均有登记且创建时间早于审批；这六项无法满足身份验证前提，必须修复登记链路，不能借用同 session 的其他工作区放行。

## 已发现的问题

- `managed_workspace_root()` 用 session 最新记录，再比较 objective；另一个 objective 的关闭/清理记录可能盖住当前工作区。应按当前 scope objective 定位，再做原有身份验证，不能拿任意会话根替代。
- `is_enforced()` 仅检查策略可构造，不做运行探测；存在运行时不代表策略可应用。新增真实启动探测，必须执行预期退出码 37，拒绝 `/usr/bin/false` 和忽略策略的 `/usr/bin/true`。
- 执行层将 sandbox_apply 拒绝归为 Inherited，权限层不信任该状态；不能以“嵌套失败”为安全凭据。当前会话真实探测被系统拒绝，不能声称完成宿主 Seatbelt 验收。
- user deny / gate_bypass 必须始终优先。外层未知沙箱、不可用、关闭均保持失败关闭，不新增裸跑豁免。

## 验证记录

- 新增独立测试编译失败（缺 `new_with_runtime`）；实现后两个真实子进程反例通过。
- 工作区遮蔽回归：修正合成外键夹具后，真实出现 `None != Some(current_workspace)`；按 objective/session 查询后定向用例通过。
- SSH 读取规则：新增断言先失败（缺 `deny file-read*`），实现后通过；目前只证明 profile 生成，未声称当前嵌套环境实际执行新 Seatbelt。
- 前端构建、169 个测试文件共 1175 项通过；统一场景入口与治理基线通过。
- 一次性降级说明复用 `persist_gate_message_once`，写 `system/turn_notice` 并发既有可见通知；回退仍不放宽审批。沙箱准入使用内存 Settings，删除敏感命令分支重复的磁盘设置沙箱豁免。
- 前端依赖 `pnpm install --frozen-lockfile` 已恢复。
- 已新增只读权限的 `.github/workflows/trusted-sandbox-acceptance.yml`：macOS 宿主必须先成功应用 Seatbelt，再以 `rustc --test` 执行真实进程场景；不修改现有必需检查与信任根。集成场景包含提交、switch、worktree、缓存内二进制、越界写、合成 HOME 删除、SSH 凭据读取。
- 权限网关 45 项、沙箱模块 17 项、新独立集成入口 11 项通过；其中当前嵌套环境真实 Seatbelt 子场景明确 NOT COVERED，不能计作内核验收通过。
- `agent live verification not feasible`：两次真实 Chrome 启动（默认 HOME 与隔离 HOME）都被当前命令沙箱的 Mach bootstrap / Crashpad 权限拒绝。浏览器页面断言未执行；需宿主 runner 补证。
- 后续 PR/CI 与 R5 真机会话验收：待执行；本地阶段 `not live`。

## 未关闭的验收项

- R1 的历史 14 项只有 text-proof/ask 和工作区登记证据，没有当时 resolve 失败原因；不能逐条伪造原因。
- R2 的未知外层沙箱仍不能盲信；任务所属 objective 缺失登记时也不应借用其他工作区。后台日志读取目前沿用既有全盘可读（SSH 除外）边界，日志写入仍未新增精确 session 白名单，不能宣称实现了任意本会话日志写入。
- R5 需编排方在实际运行本修订的桌面会话派发普通任务并统计 0 次本地审批；单测/合并不能替代。

## 协作记录

context scope：权限网关、进程沙箱、后台任务与本机匿名审批记录。assumptions：历史无沙箱失败原因，不能补造。review point：身份/cwd 对齐、远端权限、凭据读取边界。独立 sub-agent 工具当前不支持本持久会话，未把任务面板的排队记录当成已执行审查。validation result：仅上述独立探测测试已通过，整体未验收。
