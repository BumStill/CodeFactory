# M310b：M310 的空转防护拦不住真实那次事故（#1152 审计遗留）

Release-Urgency: immediate

## 审计结论（编排方 12-03 读 `src-tauri/src/agent/background_tasks.rs` `suppress_automatic_wake`，并对照 12-02 22:40 CM-1 会话 64d8ce92 的真实数据）
1. **R1 只看 `SessionState::WaitingUser`。** 真实事故里会话状态是 `waiting_wake`：模型在文字里说「等待用户明确回复」，状态机却并没有进入 WaitingUser。这个分支对真实事故不生效。
2. **R2 的「无进展」窗口算错了：**
   - `claims` 是该会话**有史以来**所有 thin-source-repair / model-availability 唤醒的 fire_count 之和，不是「上一次真实进展之后的连续次数」。
   - `tool_progress` 从 `MIN(last_fired_at)` 算起，也就是该会话**第一次**被唤醒以来的全部工具调用。CM-1 这种长会话早期有大量工具调用，所以 `tool_progress > 0` 恒成立，防护永远不触发。
   - 「最近 3 条 assistant 内容完全相同」太脆：措辞稍有变化就绕过去。
   - 测试用的是从空库开始、手工建 `messages` 表的夹具，没有覆盖「长会话、早期有工具调用、后期空转」这种真实形态（同族问题：夹具与生产形态不一致）。
3. **R3 根因没修：** PR 只加了「授权跨重启保留」的测试，没有改任何非测试代码。实测：`sessions.delivery_authorized` 对 64d8ce92 是 1，但 12-02 22:46 和 22:48 这个会话的 `gh pr ready` 和 `deliver_changes` 仍被 `delivery.authorization` 规则拦下，要求审批（approval b657c997、8d4f623d，原因「需要本会话的交付授权」）。也就是说持久化的授权标志有，门禁却没认。

## 需求
- R1 判断「在等用户」不能只看状态机，还要覆盖「回合结束时最后一条回复是在向用户要授权、要确认」这一情形，或者直接让这种回合把状态切到 WaitingUser。二选一，在规格里写清楚。
- R2 无进展计数以「最近一次真实进展」为起点。真实进展指：有工具调用、有文件改动、有 PR 或 CI 状态变化、或有新的用户消息。起点之后连续 3 次自动唤醒都没有进展，就停止自动唤醒。不依赖回复文字完全相同。
- R3 找到 `delivery.authorization` 门禁读的是哪个授权来源，让 dispatch 创建时设置的 `sessions.delivery_authorized=1` 在门禁处生效，包括重启、恢复、自动唤醒之后的回合。用真实门禁入口（`DesktopToolBackend::execute`）加 `connect_startup` 库做测试：带授权的会话在被唤醒的回合里执行 `gh pr ready` 不产生审批请求。
- R4 测试夹具用长会话形态：前期 50 条带工具调用的消息，后期 5 次自动唤醒、每次都没有工具调用、措辞各不相同。断言第 4 次唤醒被拦。

## 验收
- 回放 64d8ce92 的形态：3 次空转唤醒后停止，界面显示需要用户回复。带授权会话的远端操作不再弹审批。

## Implementation Notes
- R1 选择在自动唤醒准入时检查最后一条已结束的回复是否明确请用户授权或确认；命中时使用现有 WaitingUser 投影。
