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

## PM-1b：运行时接线与真实入口修复

### 背景
PR #1122 合并后的独立审计发现：PM 台账与工具骨架已经存在，但工作会话终态没有从产品运行时接入 `worker_transition`，PM 工具对所有会话可见，停止工具只改台账而不停止会话，状态快照缺少运行监督字段，重启恢复也没有结算已结束工作会话。因此 PM 入口必须继续按 M300 隐藏，直到以下要求全部具备可执行证据。

### Requirements Traceability
| Req ID | 要求 | 最低证据 |
| --- | --- | --- |
| PM1B-R1 | 工作会话终态或阻塞（`thin_session_state` ended/failed、Objective 结算、等待审批超过阈值、PR 合并）由产品代码自动调用 `worker_transition`；PM 会话作为 M287 推进者收到结构化系统消息，并自动 `schedule_next`。 | synthetic 真实入口走完工作会话结束、PM 唤醒和第 3 项启动；字段级断言台账与队列。 |
| PM1B-R2 | 六个 PM 工具只在 `kind='project_pm'` 的会话中注册到模型可见工具列表；其他会话看不到。 | 通过真实工具定义选择入口分别断言 PM 与普通会话。 |
| PM1B-R3 | `pm_stop_worker` 复用现有停止路径真正停止工作会话，同时把台账标为 blocked 并写待决事项。 | 运行中的 synthetic 工作会话收到 durable stop，Objective/会话状态终止，台账与待决事项一致。 |
| PM1B-R4 | `pm_worker_status` 返回工作会话状态、最近一条助手消息摘要、待审批数、关联 PR 与 CI 摘要；复用现有 PR 状态，不新增轮询。 | 工具真实执行结果的字段级断言，覆盖无 PR 与有缓存 PR 状态。 |
| PM1B-R5 | 重启恢复时，PM 与运行中工作会话进入 M287/M291 恢复；台账 running 但工作会话已 ended 的工作项会结算并唤醒 PM，不重复创建会话。 | 同一 synthetic DB 重建 runtime 后的幂等断言。 |
| PM1B-R6 | 真实入口测试从 dispatch `pm_send` 开始，经 PM 回合、PM 工具调用、真实工作会话回合开始、工作会话结束、PM 被唤醒并启动第 3 项；`pm_status` 做字段级断言。 | synthetic 项目与 synthetic/mock 模型传输的集成测试，不以手动调用 `worker_transition` 代替入口。 |
| PM1B-R7 | PM 入口继续遵循 M300 隐藏规则，运行时可用判断读取 R1–R6 接线后的真实能力，不使用常量。 | 前端 headless 真浏览器验收：能力未就绪时隐藏，完整能力就绪时显示。 |

### Primary User Path
编排方通过 `pm_send` 给项目 PM 交付工作 → PM 用仅自己可见的工具创建并调度工作会话 → 工作会话真实开始执行 → 工作会话结束或阻塞后系统自动结算并唤醒 PM → PM 自动补位下一项 → `pm_status` 返回台账、会话、审批、PR 与 CI 的一致快照 → 重启后继续推进且不重复创建。

### Applicable Harnesses
- Spec Harness：本节 PM1B-R1..R7 与测试逐条映射。
- Compatibility Harness：覆盖既有 PM DB、M287/M291 恢复、M293 终态一致性。
- Observation Harness：结构化 PM 唤醒事件、工作会话状态、待审批与 PR/CI 摘要。
- AI Collaboration Harness：synthetic 模型运输证明真实 agent/tool route，不把手工函数调用当入口。

### 测试矩阵
- 正常路径：3 项、并发 2；先开 2 项，一项结束后 PM 被唤醒并开第 3 项。
- 失败路径：工作会话 failed/blocked、审批超时或紧急停止；台账结算并产生待决事项。
- 权限路径：普通会话不可见 PM 工具；PM 会话可见且工作会话权限不越权。
- 状态路径：`pm_worker_status` 返回会话状态、最近助手消息、待审批、PR 与 CI 摘要。
- 恢复路径：重启结算 running/ended 漂移，恢复队列且不重复建 PM 或工作会话。
- UI 路径：真实能力未完整接线时入口隐藏；完整接线后显示，且不暴露内部机制词汇。

### 后续边界
本修复不扩展 PM-2 审批代理、PM-3 交付把关或 PM-4 风险决策/非软件项目能力。发版安装后的真实应用验收由编排方按任务流程 §8 分工完成。

## PM-1c：工作会话终态按真实结果结算（PR #1126 审计遗留）

### 背景
PR #1126 在 `thin_state::save` 里对所有 `state==Ended` 一律调用 `worker_transition(.., "done", reason)`。
但 Ended 的原因包含失败与取消：`ThinState` 中「同一个技术失败连续 N 次」、`cancelled*`（用户/PM 停止）、恢复耗尽等。
结果：失败的工作项被记成 done，不产生待决事项，PM 直接补位下一项——PM 以为做完了，用户看不到失败。
规格 PM-1b R1 要求「结束 / 失败 / 阻塞」三种都结算，本次只实现了结束。

### 需求
- R1：Ended 写入时按结果映射：正常完成 → done；`cancelled*` → blocked（保留 pm_stop_worker 已写的 blocked，不覆盖）；技术失败/恢复耗尽/其它非成功终态 → failed。判定依据用 ThinState 已有的结构化字段（failure_signature、consecutive_failures、outcome_location 等）优先，不得靠中文原因文案的关键词匹配；若现有字段不足以区分，新增结构化 outcome 字段并在各 Ended 构造处写入。
- R2：failed/blocked 必须产生 pending decision 并唤醒 PM（现有 worker_transition 逻辑已有，确保走到）。
- R3：启动 reconcile_runtime 使用同一映射，不再硬编码 "done"。
- R4：测试：三种终态各一条，用真实 `thin_state::save` 入口写入，断言台账状态、decision、PM 唤醒消息内容中的 status。先红后绿。
- R5：非 PM 工作会话（无 pm_work_items 行）行为不变。

### 不做
- 不改 PM 入口 UI；不改调度策略。

## PM-1d：后端创建的会话收不到排队消息（PM-1b 真机验收失败）

### 说明
本单原写在 PM-1c 规格里，但 PM-1c 会话开工时规格尚未补入，PR #1128 只完成了终态映射。本单单独修送达。

### 问题
真机证据（12-01 16:22，合成项目 `~/.codefactory/agent-tools/pm-accept-proj`）：
- `pm_send` 成功返回队列 id 79c68591，PM 会话 8e41853a（`sessions.kind='project_pm'`）已建。
- 但该队列消息 `status=failed`，`failure_reason=「session is unavailable; queued message was not delivered」`，`attempts=0`；PM 会话没有 `thin_session_state`、没有任何 messages；未产生任何工作项。
- 写入方：`src/stores/chat.ts` `superviseQueuedDeliveryCycle` —— 队列由前端排空，`findSession` 在前端 store 找不到会话就直接 `failPending`。后端新建的 PM 会话（以及 `start_worker` 建的工作会话、`worker_transition` 发给 PM 的唤醒消息）都走这条路，因此 PM-1b 整条运行时在真实应用里不工作。PR #1126 的测试全是 `sqlite::memory:` 只断言「队列里有一行」，没断言送达。

### 要求
- R0a：后端建的会话（project_pm、PM 工作会话）发给它的排队消息必须真正送达并启动回合，不依赖该会话是否已在前端列表里；找不到会话时先刷新/加载，确实不存在才 fail。不得靠删掉 failPending 了事。
- R0b：同族排查：所有「后端建会话 + 入队」的入口（pm_send、start_worker、message_worker、worker_transition 唤醒、headless create_and_send 若相关）列表，逐个说明送达路径。
- R0c：验收必须在真实应用（tauri dev 或安装包）里走：pm_send 两项 → 两个工作会话真的开回合 → 一项结束后 PM 收到唤醒消息（messages 表可见）→ 台账结算。PR 写明实地走过的步骤与 DB 证据。jsdom/内存库不算。

### 不做
- 不改 PM-1c 已合并的终态映射；不改 PM 入口 UI。

## PM-1e：PM 工具观察契约（v1.146.0 真机验收失败）

### 真机证据
- PM-1d 修复生效：`pm_send` 消息已 delivered，PM 会话成功开回合。
- PM 调用 `pm_create_work_item` 两次，均被 `tool_backend.rs` 的 `local_mutation_without_observation` 分支拒绝，PM 随后绕开台账使用 `delegate_tasks`，导致 `pm_work_items` 仍为 0 行。
- PM 写入 `docs/specs/parallel-text-work-items.md` 时被 `TEST_FILE_MODIFIED` 误报为测试文件改动。
- PM-1b/1c/1d 测试直接调用 `tools::pm_runtime::execute`，绕过真实 permission gateway 与 tool_backend 观察契约。

### 需求
- R1：给 `pm_*` 工具建立观察契约：效果由 PM 台账、事件、队列和取消意图的持久回执核对；`pm_worker_status` 为只读。不得使用免检白名单，写入后必须回读验证。
- R2：`pm_create_work_item`、`pm_update_work_item`、`pm_message_worker` 在 PM 会话内按本地台账写入处理且不需审批；`pm_start_worker` 保持权限不高于 PM；`pm_stop_worker` 允许。
- R3：排查所有非文件、非 bash 的写系统状态内置工具，逐项说明其观察路径，并修复同类误判。
- R4：修正 `TEST_FILE_MODIFIED` 对 `docs/specs/*.md` 的误报，只匹配真正测试路径。
- R5：测试必须走真实 agent loop 工具执行入口（包含 permission gateway 和 tool_backend），断言 PM 会话调用 `pm_create_work_item` 成功落台账并由 `schedule_next` 启动 worker；普通会话调用 `pm_*` 被拒。先红后绿。
- R6：真实应用验收由编排方发版后执行：`pm_send` 两项 → 两个 worker 开工 → 一项结束后 PM 被唤醒 → 台账结算。

### 不做
- 不放宽 bash 或 MCP 不可核对改动的拒绝。

## PM-1g：PM 工作会话模式与终态结算（v1.149.0 真机验收）

### 真机证据
- PM 工具已成功创建工作项并自动启动 worker，但已完成 worker 的台账仍保持 `running`。
- 生产 worker 的 `sessions.delivery_mode='legacy'`，没有 `thin_session_state` 行；现有 `worker_transition` 只挂在 `thin_state::save(Ended)`，因此不结算、不补位、不唤醒 PM。
- `pm_runtime::ensure_schema` 测试自建 sessions 表默认 `thin`，与生产默认 `legacy` 相反。

### 需求
- R1：PM 会话与 PM worker 按产品当前主路径显式写入 `delivery_mode`，不依赖列默认值，并说明模式依据。
- R2：worker objective 进入 completed/failed/cancelled 时，无论 thin 或 legacy 都触发同一 `worker_transition`，结果映射沿用 PM-1c。
- R3：启动 `reconcile_runtime` 结算“台账 running、worker objective 已终态、无 thin 行”的历史项，并唤醒 PM。
- R4：移除 `pm_runtime::ensure_schema` 对 sessions 等非 PM 自有表的自建逻辑；测试使用应用真实启动建库。守卫测试禁止 PM runtime 源码出现 `CREATE TABLE IF NOT EXISTS sessions`。
- R5：真实建库 → 经 DesktopToolBackend `pm_create_work_item` → schedule_next 起 worker → 生产路径把 objective 跑到 completed → 断言台账 done、PM 队列含 `pm_worker_transition`、下一项补位。先红后绿。
- R6：真实应用验收由编排方发版后执行。

### 不做
- 不改 PM 权限策略。

### 非文件系统状态工具观察契约表（R3）

| 工具家族 | 写入状态 | 观察契约 | 失败边界 |
| --- | --- | --- | --- |
| `pm_create_work_item` / `pm_update_work_item` / `pm_start_worker` / `pm_message_worker` / `pm_stop_worker` | PM 台账、事件、decision、queue、cancel intent | `session_tasks` 统一会话摘要包含 PM runtime 表 | 非 PM 会话拒绝且不落台账；未知状态 fail-closed |
| `pm_worker_status` | 无 | 显式 `ReadOnly` | 不创建 mutation receipt |
| `update_plan` | `chat_plan_events` | `session_plan` | 缺 session/root turn 时 fail-closed |
| `delegate_tasks` / `dispatch_parallel_tasks` | `task_runs` | `session_tasks` | 缺 session 时 fail-closed |
| `schedule_wakeup` / `wakeup_cancel` | `wakeup_schedules` | `session_tasks` 统一会话摘要 | 表不可读时 fail-closed |
| `background_task_start` / `background_task_stop` | `background_tasks` | `session_tasks` 统一会话摘要 | 生命周期仍由持久任务记录负责 |
| `memory_save` | `memories` | `session_tasks` 统一会话摘要 | 缺用户明确来源时拒绝 |
| skill 管理 | 用户 skills 配置树 | `user_skills` 文件树摘要 | 不可读取时 fail-closed |
| 未知 native / MCP mutation | 未声明或外部状态 | 无 | 执行前拒绝，不放宽 |

## PDH-1 修订

依据用户 2026-12-08 的决定，PM1-R1 不再是「每个项目一个 PM」，而是「每台电脑的每个应用数据目录一个项目数字人」。同一台电脑上的多个仓库共享该会话和台账；Mac 和 Windows 不同步。仓库标识移到工作项，工作会话在该仓库内运行，权限不得高于设定上限。迁移保留旧会话和消息，仅合并未结束工作项。界面仍按 M300 的可用性门槛隐藏，直到 PDH-2 接入新入口。详见 [PDH-1](project-digital-human.md)。
