# M322：定时唤醒一次做对——只留一个入口，其余全部删除（取代 M314 / PR #1180）

Release-Urgency: immediate

## 用户原话（12-07）
「怎么还有那么多定时唤醒，毫无价值，毫无意义，要一次把事情做对。」

## 为什么 M314 没做对
M314 只删了 `thin-source-repair` 一种兜底。现场（12-07 最近 6 小时，只读取证）定时唤醒还有：
- `model-availability-*` 123 次（会话 c79d9049，「启动阶段中断…模型可用时间已到，重新检查…」每几分钟一次）；
- `thin-repair-*` 29 次——其中 28 次发给**已结束**的会话 a1b1f5be（「PR #1180 存在合并冲突…不向用户询问是否继续」，每 6 分钟一次）；
- `thin-source-*`、`thin-continue-*`、`permission-reconcile-*` 若干。
代码里写 `wakeup_schedules` 的生产路径有约 40 处（thin_derive.rs 25、background_tasks.rs 13、thin_state.rs 4、chat.rs 2、dispatch.rs、tools/delivery.rs 各 1，含部分测试）。每处各自发明一种「过一会再看看」。补一处漏十处，所以要从结构上收口。

## 要求
- R1 **唯一入口**：新增一个函数（如 `wake::schedule(db, session, WakeReason)`），`WakeReason` 只有四种：
  1. `BackgroundTaskFinished(task_id)` —— 后台任务结束时由任务本身触发（不是定时轮询）；
  2. `PrStateChanged(pr)` —— 由集中的 PR 观察者在 PR/CI 状态**真的变化**时触发一次；
  3. `ModelAvailableAt(ts)` —— 只在额度/时段的**确切恢复时间**触发一次，不是每几分钟重试；
  4. `UserReminder(ts, text)` —— 用户明确要求的提醒。
  其余所有写 `wakeup_schedules` 的代码全部删除（包括 thin-repair、thin-source-repair、thin-continue、permission-reconcile、恢复/自愈类续跑）。没有这四种原因之一，就不等待：当回合继续，或转「等用户」并写一句人话。
- R2 **已结束/已停止的会话永远不被唤醒**：入口里硬检查；PR 观察者对已结束会话的 PR 只更新记录，不唤醒。
- R3 **源码门禁**：加一个与 `no_window_regression` 同类的源码扫描测试——除唯一入口模块外，任何文件出现 `INSERT INTO wakeup_schedules` / `UPDATE wakeup_schedules SET ... status='pending'` 即失败。测试本身也要先红（在当前 main 上扫出约 40 处）。
- R4 **迁移**：升级时把现存 `pending` 的唤醒按上面四类归类；归不进的取消，对应未结束会话转「等用户」并写原因；已结束会话的全部取消。
- R5 **测试**（先写失败测试，真实 SQLite + connect_startup 两条入口）：已结束会话收到 PR 冲突事件不被唤醒；模型额度在 T 恢复时只在 T 唤醒一次；PR 红→绿只唤醒一次；后台任务结束唤醒一次；`schedule_wakeup` 工具参数两个都给时按一次性处理而不是报错（M314 R12）；重启后以上不重复、不丢失。
- R6 **净删代码**：PR 正文给出前后行数，thin_derive.rs / background_tasks.rs / thin_state.rs 合计必须净减少。
- R7 **验收**（编排者真机）：安装后 24 小时，`wakeup_schedules` 新增行只属于四类原因；已结束会话新增唤醒 = 0；任一会话 1 小时内唤醒 ≤ 3 次（除非对应真实状态变化）。

## 交付
从最新 origin/main 新开分支（不在 #1180 上改，避免冲突；#1180 里 M314 的测试思路可参考）。PR 正文写「取代 #1180」。不要调用 schedule_wakeup，不要轮询 CI。
