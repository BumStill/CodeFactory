# CI-FAST-2：Windows Rust 测试分片

## 主路径
PR 和主分支的 CI 继续上报必需检查 `check-rust`。同一 Windows runner 构建并归档原来的四个 Cargo 包；四个 Windows runner 取同一归档并按测试身份哈希分片。Doctest 及原有 Windows executable smoke 仍在构建 runner 执行。只有明确判为 docs-only 的 PR 才能跳过整组 Rust 工作。

## Requirements Traceability
| Req ID | 实现与验收 | 最低证据 |
| --- | --- | --- |
| RF2-R1 | `rust-build` 一次归档 `codefactory`、`codefactory-agent-core`、`codefactory-agent-loop`、`codefactory-agent-headless`；四分片不编译。独立归档清单与 JUnit 测试身份集合一致，且无重叠。Doctest 单独执行。 | Windows CI 各片计数、总计及旧套件计数核对 |
| RF2-R2 | `check-rust` 是唯一必需 Rust context；上游失败、取消、意外跳过或回执缺失都不能通过。 | ruleset verify；分片失败注入、回执失败/重复/漏测单测 |
| RF2-R3 | JUnit 记录每个用例耗时，聚合器报告最慢 10 项。只有能保留相同 oracle 时才替换固定等待。 | 同 runner、同分片数的调整前后前十用例耗时 |
| RF2-R4 | 编译 job 的 rust-cache 保存工作区构建产物；归档及其耗时单独观察。 | 两次连续 Windows CI 的缓存命中和构建/归档耗时 |
| RF2-R5 | 从 `rust-scope` 启动到 `check-rust` 完成的实际耗时，典型 PR 目标 ≤ 12 分钟。 | GitHub Actions job 时间线，含归档传输与 smoke |

## 测试矩阵与边界
- 通过：四个分片均成功，JUnit 中的每个非 ignored 用例与归档清单一一对应。
- 拒绝：上游失败或取消、缺报告、同样总数但有重复和漏测、失败或跳过用例。
- 继续使用 `run_flaky_retry.py --job check-rust`：仅隔离名单匹配时在同一 job 重试一次；关闭 nextest 自带重试。
- 主分支 Windows 历史基线：Actions run `48556368535`，旧 `check-rust` 耗时 25 分 27 秒。旧 libtest quiet 不生成逐用例耗时；不得把聚合耗时写成测试级 before 数据。

## Applicable Harnesses
Spec Harness、AI Collaboration Harness、仓库治理基线。审查重点是相同 Cargo 包范围、Windows 可重定位、重试不跳测、必需检查失败关闭。CI workflow 属信任根：不改 ruleset、受信 validator 或旁路；由编排方按 external governance bootstrap 处理。
