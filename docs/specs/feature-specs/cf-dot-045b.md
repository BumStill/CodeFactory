# CF-DOT-045B：只开 PR 成功后的工具回执

## 规格与审查边界

- R1：thin 会话调用原生 `deliver_changes`，工具已返回 `Done` 且无错误，`metadata.delivery_mode=thin`，本次 `metadata.delivery` 为 `delivered`、`effective_ceiling=pr_only`。校验非空分支、完整非零 SHA、正数 PR 号及对应的 HTTPS PR 路径；同一会话的 refs、heads 必须同时匹配分支、PR、头和 PrOnly 上限。正文即使是相同 JSON 也不能作为依据。
- R2：工具把 refs、heads 写在结果判定之前。没有外部观察时，`unfinished_delivery` 仍可能判为未完成。只在原逻辑准备追加提示且符合 R1、没有同会话外部观察时跳过本次写入和拼接，不消耗回合提示，不删除其他等待，不修改交付事实。不能靠调整通用回执结算顺序修复：thin 预检不生成通用回执。
- R3：已有观察、关闭或观察出错、异头、异会话、缺证、其他上限和未决结果保留原路径。未改变共享状态推导、后台唤醒、查询频率、授权与审批。仅修复工具返回点，不把 PR 打开解释为 CI 通过或已合并。

## 本地验收记录

Spec / Compatibility / Observation / AI Collaboration：在独立工作区串行验证同一返回路径，以合成 ToolOutput 经生产转换和等待处理、内存 SQLite 表为证据。未访问真实会话库或调用交付服务。

1. 先提取未改变语义的等待处理并执行 `delivery_wait_tests`：退出 101，两个断言失败。`pr_only_preserves_result` 实际多出当前回合等待及 180 秒提示；`pr_only_does_not_consume_wait_hint` 实际 1 行，预期 0 行。
2. 修复后执行以下离线回归，9 通过、0 失败。两条原断言转绿；反例校验提示仍追加、根回合与 hinted 落表且同回合不重复。另覆盖后台运行任务、上限、已完成回合、真实等待分支及注入观察器的失败、成功、五次未决后停止与 180 秒常量。

```sh
node scripts/cargo-shared.mjs test --offline --manifest-path src-tauri/Cargo.toml --lib -- delivery_wait_tests m326_same_turn_ci pending_pr_result_requires_same_turn_observation thin_explicit_lower_ceiling unfinished_delivery_does_not_reopen
```

仅本地候选，未发布，未做线上验证。
