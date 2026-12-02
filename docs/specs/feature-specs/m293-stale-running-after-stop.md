# M293：会话已结束，界面仍显示「正在做」——被打断的工具调用与活性记录未结算

## 现场（v1.131.0，2026-11-27 09:07–09:08，只读核实）
- 会话 7df15afe：第一轮前台 `bash sleep 120` 执行中，09:07:50 app 重启打断；重启后排队消息投递、模型回复；09:08:36 用户（编排方）停止会话。
- 现在：`thin_session_state.state=ended (cancelled：用户已停止会话)`、objective `cancelled`；但那条 bash `tool_calls.status=pending`（09:07:34 创建，从未结算），首条 assistant 消息 `completion_state` 为空；`session_liveness_leases` 仍有该会话一行（owner_kind=wake）。
- 用户反馈：界面在该会话底下仍显示「正在做」。

## 规格
- R1：app 启动时，凡上次进程遗留的 `pending/running/waiting` 工具调用（进程已不存在）一律结算为明确终态（如 interrupted_by_restart），并写入可见说明；不得永远 pending。
- R2：会话停止/结束（用户停止、完成、失败、orphan）时，同一事务内结算该会话所有未终态的工具调用、回合（completion_state）与 `session_liveness_leases`（删除或标记终态）。
- R3：界面「正在做/等待中」只能由真实活跃状态驱动：会话 ended 或没有未终态回合时不得显示；查清当前是哪个字段（pending tool call、turnActivity、未结算回合）驱动了这次误显示并修正。
- R4：测试（先红后绿）：真实入口复现「运行中工具 → 重启 → 停止」，断言 tool_call 终态、lease 清除、界面状态投影为已结束；反例：真正运行中的工具仍显示进行中。前端用 headless 真浏览器验收页（不得只用 jsdom）。

## 约束
改文件只用 edit_file / write_file。不改信任根；场景缺口只追加 `docs/testing/scenario-mappings.json`。不碰凭据、settings.json、其他会话 PR，不动任何 merge-queue: hold 标签。规格文件在工作区外，用 bash cat 只读查看。

## 交付
PR 正文 `R | 是否完成 | 证据` 列 R1–R4；`Release-Urgency: immediate`（用户可见的假「正在做」）。
