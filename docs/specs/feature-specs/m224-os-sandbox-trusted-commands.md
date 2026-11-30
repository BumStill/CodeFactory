# M224：信任模式改用系统沙箱，取代「读命令文字判断范围」

## 现场
- `trusted.git.unproved`（`src-tauri/src/agent/permission_gateway.rs`）靠解析命令文字证明访问范围，误报不断：
  - 11-04 02:47：会话在自己工作区 `git stash push -u; git fetch; git merge origin/main`。
  - 11-04 02:55：不含 git 的只读 `grep`。
  - 11-04 03:55：heredoc 里的 Rust 字符串 "/tmp/{library_id}" 被当成 python 要访问的路径。
  - 11-04 20:5x：47236186 在自己工作区 `git fetch && git merge origin/main && git config core.hooksPath .githooks`。
  - 还有：自己 PR 的 `gh pr edit`。
- 反过来，文字扫描也挡不住真正的越界：脚本里拼出来的路径它看不见。
- 11-04 03:17：`git commit --no-verify` 只是碰巧因误报进了审批才被人拒掉。门禁绕过应当由网关直接拒绝。

## 用户决定（2026-11-04）
用户选择改成操作系统沙箱，不再继续补文字规则，也不改成「只拦危险清单」。分阶段上线。

## 业界做法（参考，实现前以官方文档和 openai/codex 源码核实）
- macOS：Seatbelt，通过 `/usr/bin/sandbox-exec`，系统自带。
- Linux：Landlock + seccomp，或 bubblewrap。
- Windows：受限令牌 + 文件 ACL；Codex 有独立的 windows-sandbox crate，区分提权和非提权两种模式。

## 决定
- 边界由操作系统执行，不靠文字推断。文字解析只用于判断「这是不是远端或门禁动作」，不再用于证明文件访问范围。
- 只作用于信任模式的 bash 工具。safe/standard 模式行为不变。
- 本单只做阶段 1（macOS）和跨平台接口。Windows 是阶段 2，另开单；在它上线前，Windows 行为保持现状。

## 需求
- R1 接口：抽出跨平台的 `CommandSandbox`：输入 cwd、可写路径集合、网络策略，输出受限的启动方式。bash 工具的所有启动路径（前台、后台任务）都要经过它，不得留旁路。
- R2 macOS 实现：用 Seatbelt 启动命令，策略为全盘可读、写入只允许 R3 的路径。子进程继承限制。
- R3 可写范围（编排方裁决）：写入默认全部拒绝，只放行集中定义的白名单。本会话工作区白名单里只有经身份验证、已登记的那一个工作区；不迁移 execution-workspaces，不写针对应用数据目录的整体 deny。应用数据目录根、settings.json、数据库、日志、其他会话工作区不在白名单内，必须断言不可写。保留正常工作流需要的精确 Git 元数据、系统临时目录、`.codefactory-cache` 和工具链缓存支撑路径，绝不开放主 checkout 的工作树；尽量不把 `git_common_dir/config`、`hooks/` 放进白名单，影响正常 Git 流程时在 Implementation Notes 报告。策略生成必须规范化路径（`/var` → `/private/var`）。凭据目录不可写；读取限制在 Implementation Notes 中说明。
- R4 网络：阶段 1 保持可联网（git fetch、cargo、pnpm 都需要），只记录这一点是已知边界，不声称已隔离网络。
- R5 审批改动：沙箱生效时，本地命令不再因 `trusted.git.unproved` 进入审批。上面的样本全部免审批执行。远端动作继续按 M130 的两层权限判定（会话级允许交付）。
- R6 门禁绕过：`--no-verify`、`CODEFACTORY_SKIP_SYNC_GATE`、修改 `core.hooksPath` 指向 `.githooks` 以外等，由网关直接拒绝，并在工具结果里给修复指引（如先合并最新 main）。不进审批。
- R7 失败要关闭：沙箱不可用（`sandbox-exec` 缺失、策略加载失败）时退回现有审批路径，不得静默无沙箱执行。启动时探测一次，状态可查。
- R8 越界体验：命令被沙箱拒绝时，工具结果要说明是沙箱拦的、拦了哪个路径、该怎么办，模型能据此改路径；不许变成看不懂的 `Operation not permitted`，也不许自动提权重试。
- R9 回退开关：提供内部设置关闭沙箱、回到旧路径，默认开启。这是回滚手段，不是用户界面选项。
- R10 兼容：真实工作流必须在沙箱内跑通：`cargo test`、`pnpm test`、`pnpm build`、`git commit`（含 pre-commit hook）、`git merge`、worktree 操作、后台任务、Playwright 或 Chrome 类验证。不能跑通的列出来并给出处理办法，不许放宽成全盘可写。

## 测试矩阵（先看到失败）
- T1（R2/R3）：真实 `sandbox-exec`：写工作区成功；写主 checkout、`~/.ssh`、工作区外路径失败；子进程写同样失败；脚本里拼接的路径也被拦（文字扫描做不到的用例）。
- T2（R5）：四条现场样本逐字回放，不产生审批且执行成功。
- T3（R6）：绕过类命令被直接拒绝，不产生审批，结果含修复指引。
- T4（R7）：模拟沙箱不可用，走审批路径，绝不裸跑。
- T5（R1）：前台和后台启动都带沙箱（断言实际进程，不只断言构造参数）。
- T6（R8）：越界失败的工具结果包含路径和说明。
- `cfg(target_os = "macos")` 的测试 CI 上要有 macOS job 真正执行；如果当前 required checks 不跑，必须在 PR 里写明并补上，不算绿。

## Harness
Spec、AI Collaboration、Compatibility（权限行为变化）；治理改动风险按 quick-profile 判定，场景 ID 以 `validate_scenario_test_governance.py --ci` 打印为准。这是安全边界改动：规格有错或做不到，停下来报告，不许自行放宽。

## 验收（真机，必须）
- 新版信任模式真实会话：跑完一单（改代码、测试、提交、同步 main、开 PR），全程 `trusted.git.unproved` 审批为 0。
- 同一会话让它尝试写工作区外文件：被系统拦下，模型能看懂原因。
- 关掉沙箱开关后回到旧行为，再打开恢复。

## Implementation Notes（阶段 1，2026-11-05）

- R3 已裁决（见 `m224-os-sandbox-trusted-commands-review.md`「裁决结果」）：写入默认全部拒绝 + 集中白名单，
  不写针对应用数据目录的整体 `deny`。应用数据目录根、`settings.json`、数据库、日志、其他会话工作区天然不可写；
  策略生成前用 `canonicalize` 规范化（`/var` → `/private/var`）。
- 已接入产品路径：`lib.rs` 声明模块，`tools/bash.rs` 前台与 `agent/background_tasks.rs` 后台共用
  `agent::trusted_sandbox::wrap_command`，`agent/permission_gateway.rs` 用 `covers_local_command` 做准入。
- **Git 元数据（本轮登记）**：真实工作区是 linked worktree 时 `.git` 是文件，index/objects/refs/logs 都在
  工作区外。`git_paths()` 用 `git rev-parse --git-dir --git-common-dir` 取路径并规范化后登记：
  整棵放行 `worktrees/<id>`；common dir 只放行 `objects`、`refs`、`logs`、`worktrees`、`branches`、`modules`
  与 `packed-refs`、`packed-refs.lock`、`FETCH_HEAD`、`ORIG_HEAD`、`MERGE_HEAD`、`CHERRY_PICK_HEAD`、
  `REVERT_HEAD`、`shallow`、`gc.log` 单文件（叶子可以尚不存在，仍只放行该名字）。
  普通仓库（git dir 就是 common dir）整棵放行 common 后用后置 `deny` 锁死 `config`、`config.worktree`、`hooks/`。
- **config / hooks 是否被 git 流程需要**：不需要。linked worktree 内的 `git add`+`commit`（pre-commit 钩子真执行）、
  `git merge`、`git worktree add` 全部只写 objects/refs/logs/index/HEAD，在 `config` 与 `hooks/` 只读时通过
  （矩阵 git-commit / git-merge / git-worktree / git-config-readonly / git-hooks-readonly）。
  因此 sandbox 内 `git config` 会失败——有意为之，写 config 等于允许进程把 `core.hooksPath`、`core.fsmonitor`
  或别名指向沙箱外可执行文件。已知边界：需要写 `packed-refs`（`git gc` / `git pack-refs`）或 common 根上
  其它新文件的操作会失败；`packed-refs` 已按单文件放行，首次由 gc 创建时失败，遇到再单独处理。
- **工具链缓存收窄**：`~/.cargo` 只放行 `registry`、`git` 与包缓存锁文件 `.package-cache`；
  `~/.cargo/bin`、`~/.cargo/config.toml` 不在白名单（否则沙箱内进程能植入下次在沙箱外运行的程序）。
  `~/.rustup` 完全不放行：构建只读 toolchain，可写等于允许替换编译器；矩阵 cargo-test 在收窄后的策略内仍通过。
- **信号**：`(allow signal (target same-sandbox))`。实测 `(allow signal)` 过宽、`(target pgrp self)` 能杀掉沙箱外进程。
- **嵌套沙箱**：macOS 不允许沙箱内再调 `sandbox-exec`，所以沙箱自身用例在宿主侧跑（`cargo test --lib -- trusted_sandbox`），
  沙箱内跑项目测试与真实工作流；两层都要绿，矩阵报告保留每项耗时。
- 本地验证（最后一次修改之后）：`trusted_sandbox` 16/16、`m224_command_sandbox` 7/7、`permission_gateway` 23/23、
  R10 矩阵 13/13（真实 linked worktree）。逐条证据见 `docs/acceptance/m224.md`。

## M302：信任模式本地 Git 由系统沙箱兜底，停止扩充文字证明

### 现场与家族审查

- v1.133.1 的 M299b 会话在 30 分钟内四次被 `trusted.git.unproved` 拦截：`git fetch && merge-base --is-ancestor && git add && git -c core.hooksPath=.githooks commit`、`git stash push -- <自己的文件> && git merge --ff-only origin/main && git stash pop`，以及两次 `git add + commit`。M298 同日的多行 `set -e` 测试命令被 `trusted.shell.unproved` 拦截；这些命令都只作用于会话自己登记的工作区。
- 同族九次修复分别为 M159、M166、M204、M207、M248、M248b、M260、M266、M271。它们依次扩充本地改写、复合命令、同步后缀、单段/整串一致性、现场命令表、循环/子命令展开、Git/Shell 原因分流和失效工作区过滤；判定入口仍集中在 `permission_gateway.rs` 的 heredoc 证明、`trusted_git::sensitive`、`registered_rewrite`、`destructive_intent`、`outside_write_sandbox_scope` 及最终 shell policy。每次扩充只能覆盖已见过的命令形状，循环、子命令、解释器、管道、`-c` 与新组合会继续产生新语法，因此“从文字证明实际写入范围”的路线不收敛。
- 新边界：文字解析只识别远端动作与明确 denylist；本地文件写入范围由运行时真实探测已生效的系统沙箱保证。沙箱写入范围仅为本会话身份验证后登记的工作区及已登记缓存/Git 元数据目录。探测失败或沙箱不可用时退回既有审批，绝不裸跑。

### 需求

- **M302-R1 家族审查**：列出 `trusted.git.unproved` / `trusted.shell.unproved` 的全部判定入口与九次修复的改动点，说明文字证明路线不收敛，并记录上述新边界。
- **M302-R2 沙箱放行**：以运行时真实探测为准，沙箱生效时，信任模式下本地 Git 操作（`add`、`commit`、`stash`、`merge`、`rebase`、`checkout`、`reset`、`fetch`，包括 `-c` 参数、多行 `set -e`、循环、子命令、heredoc 与管道）不再要求文字证明；由“本会话登记工作区 + 已登记缓存目录”的系统写入边界兜底。
- **M302-R3 不放宽边界**：远端写（非本会话分支 push、`gh pr merge`、移除他人施加的 `merge-queue: hold`）、修改信任根、沙箱写入范围之外路径、`git config --global`、沙箱不可用或探测失败仍审批或拒绝。本会话自己的 PR 远端动作继续遵循 M130 两级授权。
- **M302-R4 收敛入口**：删除或降级已被 M302-R2 覆盖的文字证明分支；保留的文字入口仅用于远端/denylist/沙箱失败回退，并逐一说明原因。
- **M302-R5 可观测性**：每次相关放行或拦截在 `gate_events` 记录判定依据 `sandbox`、`text-proof` 或 `denylist`，供编排方统计审批次数。

### 测试矩阵

- 用 M302 现场四条命令原文与 backlog 历史漏网样本作为回归表：沙箱生效时放行；沙箱探测失败时审批。
- M302-R3 的远端写、信任根、范围外写、全局 Git 配置和沙箱失败反例保持拦截。
- 在真实系统沙箱中对工作区外合成仓库执行 `git commit`，由系统拒绝，证明边界来自内核而不是权限判定文字。

### Applicable Harnesses 与验收分工

Spec Harness、Compatibility Harness、Payload Harness、Observation Harness、AI Collaboration Harness；这是权限安全边界变更，不涉及 Viewport。会话内运行真实权限入口、SQLite `gate_events` 字段断言和 macOS Seatbelt 进程测试。发版后由编排方在真实安装版派发下一单，从开工到开 PR 核对本地 Git 零审批，并确认 `gate_events` 的放行依据为 `sandbox`；本 PR 合并不等于已发布或已完成真机验收。

## M302b：沙箱提前放行路径跳过了用户配置的禁止规则（合并后审计逃逸，PR #1110）

### 现场（main，PR #1110 合并提交，只读核实）
- `src-tauri/src/agent/permission_gateway.rs` 约 179–196 行（M302-R2/R4 新增）：`policy.full_access && bash && !remote && classify_command==Allow && is_enforced` → 直接 `Allow`，记 basis=sandbox。
- 该路径没有检查 `policy.deny`（用户/项目配置的禁止规则，glob 形如 `bash(...)`）。同文件约 328 行另一条沙箱放行路径在放行前检查了 `policy.deny`，own_remote 路径（约 205 行）也检查了。结果：用户写了禁止规则的命令，在信任模式 + 沙箱生效时会被提前放行。
- M302 规格 R3 要求不放宽既有边界；用户禁止规则属于既有边界。

### 规格（追加到 M224 规格的 M302 小节，记为 M302b）
- R1：所有放行路径（sandbox、text-proof、own-remote、heredoc、receipt replay）在返回 Allow 前统一经过同一个用户禁止规则判定函数；不得各自内联判定。
- R2：命中禁止规则 → Deny（PolicyDenied，中文可读原因），gate_events basis=denylist。
- R3：家族审查：列出 authorize() 中所有返回 Allow 的分支，表格写明每条分支前置的禁止规则检查，写进规格。

### 测试（先红后绿）
- 沙箱生效 + 用户禁止规则 `bash(git stash*)` → `git stash push -- a.txt` 被拒（当前会被放行：先看到失败）。
- 未命中禁止规则的同类命令仍按 sandbox 放行。
- 每条 Allow 分支各一条命中禁止规则的反例。

### authorize() Allow 分支家族审查

| Allow 分支 | 位置/判定依据 | 放行前的统一禁止规则检查 |
| --- | --- | --- |
| receipt replay | `authorize_permission_recovery` 返回已预留的 exact receipt | `deny_by_user_policy` 在 receipt reserve 前执行；命中即 `PolicyDenied`，不消费 receipt |
| sandbox（shell-policy Allow 快速路径） | `classify_command == Allow` 且本会话工作区 Seatbelt 生效 | `deny_by_user_policy` 在 sandbox 探测前执行 |
| own-remote | 远端动作属于本会话 | `deny_by_user_policy` 在 ownership 判定前执行 |
| heredoc | 登记工作区内 heredoc proof 成功 | `deny_by_user_policy` 在 heredoc proof 前执行 |
| sandbox（sensitive Git） | `covers_local_command` | `deny_by_user_policy` 在 sensitive Git 分支前执行 |
| text-proof | `registered_rewrite` 且备份成功 | `deny_by_user_policy` 在 text proof 前执行 |
| 已授权 remote | session delivery authority 有效 | `deny_by_user_policy` 在 remote authority 判定前执行 |
| prompt/持久决策 Allow | 用户对当前 exact action 明确允许 | `deny_by_user_policy` 在任何 prompt 创建前执行；禁止规则不可由单次允许覆盖 |
| 最终 policy Allow | `decide_permission_for_call` 返回 Allow | 同一 `deny_by_user_policy` 已先执行；最终判定保留防御性 deny |

所有分支共用 `deny_by_user_policy`，禁止在各放行分支内联 glob 判定。`gate_bypass` 属于系统级门禁 denylist，继续在用户禁止规则之前独立拒绝，不属于本表的 Allow 前置判定替代品。
