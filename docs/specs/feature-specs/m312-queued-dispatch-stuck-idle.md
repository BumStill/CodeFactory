# M312：给空闲会话「排队发送」的消息永远送不进去

## 现象（12-03 07:0x–07:25，会话 43449419 / PR #1155）
- 会话状态 `waiting_wake`（没有回合在跑），编排方用 `--dispatch` 的 `send` + `mode:"queue"` 发授权消息。
- 返回 `ok`，`delivery: {status:"queued", ahead:"current_run", queue_position:2}`，但当时并没有在跑的回合。
- 第一次发送（约 07:05）**在 `queued_dispatch_messages` 里查不到任何记录**，消息直接丢了。
- 第二次发送（07:19）写入了一行 `status=queued, attempts=0`，5 分钟以上一直没投递。
- 同时该会话的 pending 唤醒 `thin-source-repair-…-9f7481a7`（next_at 07:19:26）过点 6 分钟仍未触发。
- 改用 `mode:"steer"` 后立即 `delivered / new_turn`。
- 后果：用户或编排方给的授权、指令被静默吞掉，会话继续空转（正好叠加 M310 家族）。

## 需求
- R1 `queue` 模式判断「前面有回合」必须看真实在跑的回合；会话空闲（waiting_wake / waiting_user / 回合已结束）时应立即开新回合投递，或返回 `delivered`，不得返回 `ahead: current_run`。
- R2 排队消息必须有执行者推进：当前回合结束、或会话进入等待态时，立即投递队首消息；进程重启后恢复投递。不允许 `queued` 无限期停留。
- R3 查清第一次发送为什么没有落库却返回 ok；任何返回 ok 的发送都必须有持久记录（落库失败就返回错误）。
- R4 有排队的真实用户/编排消息时，系统自动唤醒（thin-source-repair、model-availability）不得抢先，先投递消息。
- R5 查清过点 pending 唤醒为什么没触发（是否被排队消息或 lease 卡住）。
- R6 测试用 `connect_startup` 真实库：会话处于 waiting_wake、有 pending 唤醒时 queue 发送 → 30 秒内投递成一条 user 消息；回合进行中 queue 发送 → 回合结束后投递；重启后队列中消息仍会投递。

## 验收
- 真机：对一个 waiting_wake 会话 queue 发送，1 分钟内消息出现在会话里，`queued_dispatch_messages` 状态为 delivered。

## 编排方修订：R8 验收
- `dispatch send` 带 `delivery_authorized:true` 后，`sessions.delivery_authorized` 写回 1，历史撤权记录清除，会话不再报告撤权。
- M257 的独立审批保持不变。直接执行 `gh pr edit --add-label 'merge-queue: armed'` 仍可走一次审批，不以免审批作为 R8 通过条件。

## 补充（12-03 11:25，同一会话 43449419 的第二个现象：授权被误撤销且无法恢复）
- `thin_delivery_revocations` 有一行 `(43449419, 1155, 08:31:21, armed_removed)`，`sessions.delivery_authorized` 变成 0。
- 但 GitHub 事件显示 `merge-queue: armed` 是 **会话自己** 在 03:57 加、03:59 摘的（actor 为用户的 GitHub 账号，即会话用的 gh 凭据）。对账程序 08:31 才观察到「标签不在」，就记成了用户撤权。
- 之后编排方多次用 `send` + `delivery_authorized:true`（queue 与 steer）重新授权，`delivery_authorized` 仍为 0，撤权记录也没清。会话因此两小时空转 340 条回复「交付工具保留撤权记录」。
- R7 撤权只能来自真实的人为动作（界面撤销、用户消息、用户在 GitHub 上手动摘标签且不是本会话工具调用造成的）。会话自己的工具调用、合并队列出队摘标签，都不得记为撤权。判定依据要可审计：对照该会话 tool_calls 里的 `gh pr edit --remove-label` 或合并队列运行记录。
- R8 `send` 带 `delivery_authorized:true` 必须真正恢复授权：写回 `sessions.delivery_authorized=1` 并清除该会话的撤权记录，且在下一回合门禁处生效。原直接打标验收口径由上面的编排方修订替代。
