# M310b 验收账本

| R | status | evidence |
| --- | --- | --- |
| R1 | done | agent::background_tasks::tests::m310b_final_request_for_authorization_stops_a_stale_external_wait |
| R2 | done | agent::background_tasks::tests::m310b_new_user_or_tool_progress_resets_the_streak；长对话回放显示不同措辞不延长空转 |
| R3 | done | commands::chat::tests::m310b_system_wake_text_cannot_revoke_a_persisted_delivery_grant；重开生产数据库、真实审批网关及隔离 DesktopToolBackend::execute |
| R4 | done | agent::background_tasks::tests::m310b_long_history_varied_replies_stop_before_fourth_claim；50 条历史工具消息、5 次计划、仅投递 3 次 |
