# PM-1：项目经理智能体运行时核心——常驻 PM 会话自己创建、调度、监督多个工作会话

## 背景与用户决定
- 用户 2026-11-27：「项目管理智能体也需要尽快接入……后续你（编排方）去跟这个智能体对接，智能体在背后开几个会话由他自己调度。」
- 研究记录：`~/.codefactory/agent-tools/research/pm-agent/`（联合方案 v2：`2026-10-08-r2-codex-reply-joint-plan-v2.md`；判断报告：`2026-10-09-future-judgment-report.md`）。v2 的十领域、三种基线存储、非软件项目等作为后续阶段（PM-4+）；本单按用户最新要求先交付「能自己调度工作会话的 PM 运行时」。在规格中写明这一取舍与后续路线。
- 现状：`src/pages/Workspace/ProjectPmEntry.tsx`（#1077）只有空壳入口，自述「运行时尚未接入」；M300 将其隐藏到运行时可用为止（以真实能力判断）。会话 Agent 已有 `delegate_tasks`；编排方外部接口为 dispatch（`src-tauri/src/headless_dispatch.rs`、`src/lib/desktopDispatch.ts`）。
- 规格冲突：`docs/specs/feature-specs/repository-owned-specifications.md`（CF-REPO-SPECS-R1 禁止独立规划面板；「执行期任务状态只在当前对话中表达」）。本单必须显式修订该规格（写明修订原因、新边界），不得绕过。

## 规格（放到 `docs/specs/feature-specs/pm-runtime-core.md`，Req ID 用 PM1-Rn）
- PM1-R1 项目 PM 身份：每个项目（以项目身份而非 cwd 字符串判定，Windows 路径大小写/分隔符归一）有且只有一个常驻 PM 会话，持久化在 DB；app 重启后恢复，不重复创建。
- PM1-R2 工作项台账：DB 中维护工作项（标题、规格正文或规格文件引用、优先级、状态 queued/running/blocked/review/done/failed、关联工作会话、PR、验收证据、时间线）。台账是工作安排的唯一状态，不与 Objective/会话状态重复拥有：执行细节引用 Objective/会话。
- PM1-R3 PM 工具（仅 PM 会话可用）：`pm_create_work_item`、`pm_update_work_item`、`pm_start_worker`（为工作项创建工作会话：项目、模型、权限模式、首条消息由 PM 组装，带上规格全文）、`pm_message_worker`（排队消息，走 M291 持久化队列）、`pm_worker_status`（状态、最近消息摘要、待审批、PR 与 CI 摘要）、`pm_stop_worker`。所有工具幂等（重复调用不重复建会话/不重复发消息）。
- PM1-R4 调度：PM 按可配置并发上限（默认 2）从台账自动取下一项开工；工作会话结束/失败/阻塞时 PM 被唤醒（作为 M287 活性体系里的推进者事件），自行决定续接、重派或上报；不得空等无人改变的状态。
- PM1-R5 外部对接（编排方）：dispatch 新增 `pm_send`（给某项目 PM 发消息，持久化排队）、`pm_status`（台账、工作会话、待决事项的结构化快照）、`pm_list_decisions`（需要人决定的事项）。编排方与用户都通过这些接口/页面与 PM 交互，不直接操作工作会话（除紧急停止）。
- PM1-R6 用户界面：PM 运行时可用时，项目侧栏显示 PM 入口；页面含与 PM 的对话、工作项台账（状态/关联会话/PR）、待决事项。不出现内部机制词汇（merge-queue、trailer、lease、objective 等），用业务说法。M300 的「运行时可用才显示」判断改为读取本运行时的真实可用状态。
- PM1-R7 权限边界：PM 只能在其项目内建会话；工作会话权限模式不得高于 PM 获授的上限；外部写入（发消息、合并、发版）本单不放开，留到 PM-2/PM-3，相关请求进入待决事项。
- PM1-R8 可观测与恢复：PM 与工作会话的关联、每次调度决策写结构化事件；app 重启后 PM 与运行中的工作会话正确恢复（复用 M287/M291 机制），不出现「已结束仍显示正在做」（与 M293 一致）。

## 测试（先红后绿，真实入口）
- synthetic fixture：一个项目 PM，台账 3 个工作项、并发上限 2 → 自动开 2 个工作会话；其一结束 → PM 被唤醒并开第 3 个；工作会话失败 → PM 收到事件并按策略续接或上报；重启 app → 不重复建 PM/工作会话，台账一致。
- dispatch `pm_send`/`pm_status` 字段级断言；幂等（同一请求重复提交）。
- 前端 headless 真浏览器：入口仅在运行时可用时出现；台账与对话渲染；无内部词汇。
- 规格修订：CF-REPO-SPECS 修订段落与测试映射。

## 约束
- 改文件只用 edit_file / write_file。不改信任根；场景缺口只追加 `docs/testing/scenario-mappings.json`。不碰凭据、settings.json、其他会话 PR，不动任何 merge-queue: hold 标签。规格与研究文件在工作区外，用 bash cat 只读查看。
- 不实现 PM-2（审批代理）/PM-3（交付把关）/PM-4（风险问题决策与非软件项目）；在规格中列为后续阶段与接口预留。
- 工作量大：允许拆成多个 PR（例如 ①DB+工具+调度 ②dispatch+恢复 ③前端），每个 PR 自身完整可用、各自 R 表；最后一个 PR 合并时 PM1 全部 R 完成。未完成的 PR 保持草稿。

## 交付
各 PR 正文 `R | 是否完成 | 证据`；默认紧急度（不写 Release-Urgency 行），最后一个使运行时可用的 PR 写 `Release-Urgency: immediate`（完整能力落地）。

## 验收（发版后编排方真机）
在 CodeFactory 项目上：编排方用 `pm_send` 给 PM 两个工作项 → PM 自己开 2 个工作会话并推进；编排方用 `pm_status` 看到台账与会话状态；重启 app 后恢复；侧栏出现可用的 PM 入口与页面。
