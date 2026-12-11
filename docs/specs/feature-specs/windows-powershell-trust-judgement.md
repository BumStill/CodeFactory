# WPT：Windows 下信任模式按 PowerShell 读命令

## 问题

用户反馈：Windows 上即使开了信任模式，`bash` 工具还是反复弹出“工具 `bash` 想要以项目访问权限运行”。

原因有两层：

1. Windows 上 `bash` 工具实际跑的是 PowerShell（`util/command_env.rs::windows_shell_invocation`，优先 `pwsh.exe`，否则 Windows PowerShell 5.1），但信任模式的判断器（`trusted_git::sensitive`、`prove`、`trusted_workspace::local_delete`）只认 POSIX shell。代理每天写的 `$env:X = "..."; cargo test`、`cargo build; if ($?) { cargo test }`、`$sha = git rev-parse HEAD; ...`、`& "C:\...\npm.cmd" test` 都解析失败，按“无法证明”处理，进入 `trusted.shell.unproved` 审批。5.1 的命令提示本身就在推荐 `; if ($?) { ... }` 写法，于是越听提示越弹窗。
2. macOS 上 M224 的 Seatbelt 沙箱能把大部分本地命令直接放行；Windows 一侧 M224 第 2 阶段没有做，`SandboxGate` 在 Windows 永远是 `FallbackApproval`，所以所有命令都落到上面的文字证明，没有第二条路。

第 2 点是这次不做的第 3 步，见文末。

## 需求

- **WPT-R1 PowerShell 精确翻译**：在 Windows 主机上，判断器先尝试把命令按 PowerShell 读成等价的 POSIX 命令，再交给现有判断器。只翻译能静态读懂的结构：语句分隔（`;`、换行）、管道、`&&`/`||`、`if ($?) { … }` / `if (-not $?) { … }`（翻成 `&&` / `||`）、字面量赋值、`$env:NAME = 字面量`（翻成 `NAME=值`）、`$x = 管道`（保留管道本身）、行首调用运算符 `& "程序" 参数`、重定向（`$null` 翻成 `/dev/null`）、PowerShell 的单双引号与反引号转义。
- **WPT-R2 读不懂就照旧**：以下一律返回“无法翻译”，命令保持今天的判断：脚本块、子表达式 `$(…)`、`@(…)`、`foreach`/`ForEach-Object`/`%`、`else`、注释、续行反引号、后台 `&`、`--%`、动态命令名（`& $python`）、任何变量参数（`git -C $dir …`、`"$HOME/x"`），以及会改变 Git 仓库或程序查找的环境变量（`GIT_*`、`PATH`、`PATHEXT`、`COMSPEC`、`PSModulePath`、`HOME`、`USERPROFILE`、名字含 `HOOK` 的变量）。Windows PowerShell 5.1 给原生程序拼命令行时，内嵌双引号、空字符串和结尾反斜杠会改变参数切分，这三种也不翻译。
- **WPT-R3 只放宽、不收紧，且可统计**：`sensitive` 只有在原来的 POSIX 读法认为敏感、且精确翻译后的读法认为不敏感时才改判；`prove` 先按原文证明，失败才用翻译再证明一次；`git_entry` 只在原读法是“无法展开”时才用翻译给出更准确的原因。审批记录 `gate_events/permission_gate_basis` 每行增加 `platform`，弹窗时增加一行 `basis=prompt, decision=ask` 并带上用户看到的 `rule` 代码，以后能按平台和规则数清楚“Windows 到底为什么弹”。仍然只存命令的 SHA-256，不存原文。
- **WPT-R4 Remove-Item 参数归一**：信任模式下，PowerShell 主机上一条单独的 `Remove-Item`（含 `rm`/`ri`/`del`/`erase`/`rd`/`rmdir` 别名）如果只多了不改变删除对象的参数（`-ErrorAction SilentlyContinue` 等、`-Confirm:$false`、`-Path`/`-LiteralPath`、`-r`/`-fo` 缩写、`.\` 前缀和反斜杠），先归一成 `Remove-Item [-Recurse] [-Force] 相对路径`，再交给现有的工作区内删除证明（CF-TPP-R1，`trusted_workspace::local_delete`）。证明本身不改：绝对路径、`..`、`~`、通配符、逗号、变量、带空格的路径、`-Exclude` 之类会改变删除对象的参数、管道输入，一律不归一，照旧审批。

## 实现位置

- `src-tauri/src/agent/trusted_git.rs`：`ShellDialect`、`powershell_to_posix`、`powershell_remove_item_plain`（内联模块 `trusted_powershell`），`sensitive`/`prove`/`git_entry` 接入。
- `src-tauri/src/agent/permission_gateway.rs`：最终 Ask 分支前的 Remove-Item 归一证明；`record_gate_basis_with_rule` 记录平台和规则码。
- 测试：`src-tauri/tests/powershell_trusted_judgement.rs`（独立 harness，Linux 上同时跑 PowerShell 和 POSIX 两种读法）；网关测试 `m198` 断言弹窗记录带 `rule` 和 `platform`。

## 反例清单（必须保持审批）

见 `powershell_trusted_judgement.rs` 的 `UNTRANSLATABLE`、`STILL_SENSITIVE` 和 Remove-Item 拒绝用例，包括：`git add -A; if ($?) { git commit … }` 仍走 Git 写证明；`$env:GIT_DIR = …; git status`；`$env:Path = "C:\evil;" + $env:Path`；`Write-Output "$(git reset --hard)"`；`Get-ChildItem | ForEach-Object { git reset --hard }`；`git checkout 'main" --force "x'`；`Remove-Item -Recurse -Force C:\Users\…`、`..\other`、`target\*`、`$dir`。

另有单调性测试：凡 POSIX 读法敏感的反例，PowerShell 读法也敏感。

## 5.1 命令提示

`command_env.rs` 给 Windows PowerShell 5.1 的提示继续推荐 `; if ($?) { … }` 和 `$env:NAME = …`。这两种写法现在能被精确翻译，提示不用改；改提示反而会让代理换成更难读懂的写法。`RTE-005` 场景不受影响。

## 验证

- Linux 上跑 `powershell_trusted_judgement`（60 个用例）和 `m180_readonly_still_prompts` 通过；把主机方言强制成 PowerShell 后，`trusted_git.rs` 自带的 53 个单测、m180 和本测试也全部通过。
- 完整 Tauri crate 在本环境缺 GTK 开发库，网关改动依赖 CI（含 Windows runner 的 `cargo test`）。
- agent live verification not feasible：没有 Windows 桌面环境，无法在真实 Windows 应用里复现弹窗次数下降；合并后建议用新加的 `platform`/`rule` 记录对比一周前后的 `trusted.shell.unproved` 次数。

## 不在本次范围：第 3 步 Windows 沙箱

M224 第 2 阶段（Windows 受限令牌/AppContainer + Job Object + 写入 ACL 白名单），让 Windows 也有和 Seatbelt 等价的“先隔离、再放行”路径。单独写成任务说明，由 Mac 会话以后派发。
