# CodeFactory agent 任务模板（仓库内权威副本）

## 回合内等待

- 长命令使用 `background_task_start`，在当前回合内等待带超时的结果和输出；运行期间可用 `background_task_stop` 停止命令。工具来源填写 `agent_decided` 或 `user_requested`。
- 使用 `deliver_changes` 交付；如需自行检查，用 `gh pr checks`，查询间隔至少 **180 秒**。检查失败就在本回合诊断、修复和重新提交；有合并授权且检查通过时，由 `merge-queue: armed` 标记进入合并队列。
- 超过等待上限时，应报告最后确认的状态和下一步由谁负责。不要承诺日后另起回合，也不要把可在本轮完成的检查交给用户。
- 仅应用重启可以自动续接未结算、且原运行进程已退出的回合。

## 证据

`Scenario-Test:` 写入场景治理工具列出的受影响 ID；`README-Update:` 写 `required` 或 `reviewed` 并说明理由。合并后按授权核对合并提交和工作树清理，不把合并视为已经发版。
