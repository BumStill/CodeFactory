# CF-DOT-042A R2：已建 PR 的 thin 回执

## Primary User Path
用户授权交付 → 已建 PR → thin 执行器取得检查快照 → wait_for_delivery_result_with 收尾 → finish_result 返回工具正文与 delivery 元数据。仅处理后端回执，不改变参数、标题、授权、审批、签名、发布或调度。原评审稿独立保留。

## Requirements Traceability
- R2-1 保留 state、pr_number、pr_url（如有）、ci、next_action。blocked_reason 区分 ci_failed、observation_budget_exhausted、observation_error、ci_unconfirmed、pr_closed、merge_conflict、queue_blocked。ci 是原 PR 最后有效观察；查询异常另存 observation_error，不能用异常覆盖事实。
- R2-2 技术跟进 next_action_owner=system，不等于已建立监控。耗尽不推断失败或成功，不要求用户查询，不另建 PR。间隔 180 秒，最多追加五次观察。
- R2-3 对要求 CI 的目标至少一个 SUCCESS，其余仅允许成功、中性或跳过；合并事实单独不足。仅建 PR 的授权仍只确认建 PR。已合并同提交短路缺少检查证据时不追加调用。

- R2-4 首次与后续观察在原查询中同时读取 headRefOid。候选不符时 head_changed；新观察不完整时保留 ci，另列 observed_pr_state、observed_head 和 observation_error。历史检查不得与新合并状态拼成成功；完整的新待定检查取代旧绿色。

## 本地测试证据

复审 d575bff95：R2 合成反例 4 过 2 失败（残缺快照覆盖、换头误报）；同提交带 CI 的已交付回执重放原本通过，不改该路径。补充空数组反例复现覆盖。混合 SUCCESS 与 SKIPPED 或 NEUTRAL 的红测复现了“全绿”误报；保持原门禁，只说明本次观察满足门禁并保留逐项结论。复验范围为 delivery_thin::，不操作真实 PR。
`node scripts/cargo-shared.mjs test --offline --manifest-path src-tauri/Cargo.toml --lib delivery_thin::`

红测 26 过 3 失败：缺失败原因、缺观察错误原因、仅 MERGED + SKIPPED 误报 delivered。修复后 30 过 0 失败。m326 覆盖失败/成功各一次、待定五次及原编号、检查状态、负责人和停止文案；r2_last_valid_snapshot_survives_observation_errors 覆盖断网、非法 JSON 和 null；r2_merge_or_skips_alone_do_not_prove_green 与 r2_same_head_receipt_does_not_infer_ci_or_poll 覆盖合并证据边界及零查询。使用合成观察器，未验证线上 PR 或模型最终措辞。调度交接时仅取 R2 提交。

全库离线 `--lib`：2604 通过，13 忽略，3 失败：power_assertion.rs:103（IOPMAssertionCreateWithName 返回 -536870199）、terminal.rs:314（叶进程忙闲断言）、device_cache.rs:226（None）。未做主线对照，不判定为既有失败；未修改这些模块。仅本地候选，not live。
