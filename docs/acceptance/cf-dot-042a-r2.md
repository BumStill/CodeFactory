# CF-DOT-042A R2 验收账本

规格：docs/specs/feature-specs/cf-dot-042a-r2.md

Scenario-Test: CXD-002

| 需求 | 状态 | 可执行证据 |
| --- | --- | --- |
| R2 | done | `tools::delivery_thin::legacy::tests::m326_same_turn_ci_stops_on_failure_and_times_out_without_claiming_success`；以下逐项列出本地检查。 |

## 分项验收

测试位于 `src-tauri/src/tools/delivery_thin.rs`，以下名称均在 `tools::delivery_thin::legacy::tests` 下。

- R2-1：`m326_same_turn_ci_stops_on_failure_and_times_out_without_claiming_success` 核对原 PR、检查状态、ci_failed 与 observation_budget_exhausted；`r2_last_valid_snapshot_survives_observation_errors` 验证断网、非法 JSON、null 返回 observation_error 且保留原检查。未逐项实测线上关闭、冲突或队列阻塞。
- R2-2：`m326_same_turn_ci_stops_on_failure_and_times_out_without_claiming_success` 断言失败及成功各查询一次，持续待定五次，生产间隔常量 180 秒；系统负责、不返回 system_watch，不要求用户代查。`pending_pr_result_requires_same_turn_observation` 核对当前回合边界。合成观察器不验证实际计时或模型最终措辞。
- R2-3：`r2_merge_or_skips_alone_do_not_prove_green`、`r2_same_head_receipt_does_not_infer_ci_or_poll` 证明仅合并不足、同提交短路不追加查询；`r2_proven_merge_replay_preserves_receipt` 核对完整成功回执重放；`r2_mixed_rollup_does_not_claim_all_green` 核对混合检查保留门禁及原结论，不称全绿。
- R2-4：`r2_incomplete_snapshot_cannot_erase_prior_checks` 验证缺失、null、残缺、空列表时保留先前 ci 并单列观察错误和 PR 状态；`r2_changed_head_or_pending_check_never_inherits_success` 验证换头阻断、新待定检查覆盖旧成功。

## #1304 M285 双平台夹具复验

- 对照 Windows check-rust 157304624203、157305141145：在本机 Unix 合成仓库复现 `tools::delivery_m285_tests::integration::authorized_not_revoked_arms_normally` 原第 364 行失败，期望 Done，实得 Blocked（observation_error：missing PR head）。
- Unix 与 Windows 的模拟 `gh pr view` 成功响应在查询时通过 `git rev-parse --verify HEAD` 读取临时仓库实际提交，不引用初始化 SHA。保留 Done 和加标签断言，并核对 commit_sha、ci.headRefOid 均等于临时 HEAD。未修改产品实现或授权保护。
- 本机离线 `--lib delivery_m285_tests::` 11/11 通过，`--lib delivery_thin::` 34/34 通过，含草稿、撤权、标签、换头和不完整证据回归。Windows 夹具仅本机静态覆盖，未在 Windows 执行，远端 CI 待证。

## #1316 主线交叉验收（19f3f015c）

`tools::delivery_thin::legacy::tests::r2_eof_and_normal_creation_observe_same_head` 从真实创建函数接入观察器。沿用 042a-pair 的单侧损失反例：临时组合缺少恢复身份复核时，异仓库同号同头 MERGED + SUCCESS 错报 delivered，红测退出 101。修复后本地离线 `--lib delivery_thin::` 44/44、`--lib delivery_m285_tests::` 11/11 通过。

普通创建及 EOF 恢复都只创建一次。前者按编号、后者按核实的完整 URL 观察；恢复后仓库、源和目标分支、编号、草稿、跨库或队列保护变化时不采信新结果。两路核对 headRefOid，缺头、换头、检查残缺保留最后同头证据；区分五次待定、明确失败与成功。仅本地合成测试，未执行 Windows CI、生产交付或发布。

## 证据范围

程序候选 `96859aa93`：`node scripts/cargo-shared.mjs test --offline --manifest-path src-tauri/Cargo.toml --lib delivery_thin:: --quiet`，34 通过、0 失败。仅本地合成场景，非生产实测、远端 CI、合并或发布证明。此前本机全库 2604 通过、13 忽略、3 失败：电源断言、终端子进程、设备缓存；同环境主线归因待证。本次仅补账本，未重跑全库。
