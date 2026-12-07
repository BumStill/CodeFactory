# M313：升级重启后，正在做的会话被判为「没有未完成任务」直接结束

Release-Urgency: immediate

## 现象（12-03 13:43，会话 807b6a99 / M312）
- 13:43:04 自动安装 v1.156.0，应用重启。
- 会话当时在等后台 cargo 测试（bg-c045c…），刚说完「已复现 FIFO 失败，我现在修正排序并重跑」，本地已有 4 个未推送提交（头 501128b82），尚未开 PR。
- 重启后补发的迟到唤醒 `thin-continue-807b6a99-…`（正文是 M312 未交付、继续原任务）被拒，`thin_session_state` 写成 `ended`，reason「会话没有未结算的 objective；迟到系统唤醒已取消，未启动新回合」。
- 同时它的执行工作区被标成 `cleanup_pending`，M309b 的回收随时可能删目录（会先 rescue，但任务实际上还在做）。
- 编排方手动 steer 后会话恢复，并手工建了救援引用。没有编排方时，这一单会静默丢失。

## 需求
- R1 查清重启后该会话的 objective 为什么被判为已结算：是重启时被结算、被 orphan 处理，还是查询条件只认某些状态。必须用数据时间线（objective_events、thin_session_state、wakeup_schedules）证明，不能从代码推。
- R2 「有未推送的本地提交或未开 PR 的独有提交」「最近一条 assistant 声明还要继续」「有补发的 thin-continue 唤醒」任一成立时，不得把会话判为无事可做；应开新回合继续（这正是 E2E-001「重启后自动完成或进入真实不可恢复终态」的要求）。
- R3 会话未结束、或 objective 未真正完成时，其执行工作区不得进入 cleanup_pending。
- R4 测试用 `connect_startup` 真实库加真实 git worktree：会话在等后台任务、工作区有未推送提交 → 模拟升级重启 → 补发唤醒 → 断言开了新回合、状态不是 ended、工作区不是 cleanup_pending。

## 验收
- 真机：派一个会跑超过 10 分钟测试的任务，中途装新版重启，任务在重启后自动继续直到 PR，无需人工发消息。
