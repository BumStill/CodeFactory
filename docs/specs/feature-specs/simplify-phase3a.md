# 减法阶段 3a：删除旧层的盘点与切片计划（只出文档，不改产品代码）

## 背景
- 2026-12-03 架构体检（https://claude.ai/artifact/4UFLoFQXUfYZQ3gxMG4AM6），用户拍板：删掉旧层为下一主线，期间除紧急问题外不加新功能。目标 Rust < 15 万行（现 25.4 万）、表 < 40 张（现 115）。
- 十月计划（~/.codefactory/agent-tools/task-simplify-phase2.md 及阶段 1 系列规格）做完了薄层（thin_*）和四态，但从未删除旧层，两套并存。
- 体检对照的业界做法：每会话一条只追加事件记录为唯一真相、外部状态（PR/CI）直接问 GitHub、等待只等具体事件、恢复=重读记录接着干。

## 要求
- R1 盘点：在 `docs/specs/architecture/simplify-phase3-plan.md`（中文）列出旧层每个模块/文件（至少：agent/objective.rs、objective_supervisor.rs、objective_diagnostics.rs、commands/objective_health*.rs、agent/delivery.rs、delivery_run.rs、tools/delivery.rs、delivery_scenario_*、provider_recovery.rs、tool_recovery.rs、browser_recovery.rs、context_recovery.rs、auth_recovery.rs、update_recovery.rs、liveness*、tools/wakeup.rs 的 agent_decided 路径），每项写：行数、薄层/其他模块对它的真实调用点（文件:行）、删除后由什么替代（或无需替代）、风险。
- R2 表分类：115 张表逐一标 保留 / 删除 / 合并，删除的写清当前行数、谁在读写；目标 ≤ 40 张。行数用本机只读查询，命令写进文档。
- R3 切片：把删除拆成 4–6 个可独立发布的 PR，每片都能单独上线、单独回滚，按依赖排序；每片写验收（行数/表数下降、哪几个真实场景必须仍然通过，引用 scenario-registry 的 ID）。第一片必须包含 M314 的核心：去掉 `agent_decided` 定时唤醒，等待只剩「后台任务结束 / PR 或 CI 状态变化 / 等用户」三类（M314 规格见 ~/.codefactory/agent-tools/task-m314-wait-needs-actor.md，R9–R12 一并归入相应切片）。
- R4 待放回的旧单逐一判定（~/.codefactory/agent-tools/queue-held-20261203.txt）：M313、M307、M292、M297、M294、CM-1b、CM-2——各自是「删旧层后自然消失 / 仍需做（放在哪一片之后）/ 新功能冻结期不做」。
- R5 外部复用评估（只评估）：权限沙箱参照 openai/codex 的 execpolicy 与 sandboxing（Apache-2.0）能替掉 permission_gateway/permission_intent/trusted_git 的哪些部分，搬用 vs 照写的成本与风险。
- R6 只改文档：本 PR 不改任何产品代码、不改 scenario-registry.json；所有结论带证据（文件:行、查询命令）。

## 交付
文档 PR（ceiling: merged）。合并后由编排者按切片逐个派单。
- 备注：M314 已在会话 a1b1f5be 的工作区留下 2 个本地提交（8038bdcb9 规格、4e7534297 R12 回归测试，未推送）。第一片可复用该测试。
