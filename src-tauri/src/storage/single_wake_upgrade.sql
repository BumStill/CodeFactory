-- M322: retire legacy polling, only retaining rows with provable one-shot provenance.
CREATE TABLE IF NOT EXISTS model_availability_waits (
    session_id TEXT PRIMARY KEY, reason TEXT NOT NULL, resume_at_ms INTEGER,
    attempts INTEGER NOT NULL DEFAULT 0, updated_at INTEGER NOT NULL
);

-- Legacy model rows do not distinguish provider backoff from restriction expiry.
-- Keep only records with matching persisted deadlines and explicit quota/window evidence.
UPDATE wakeup_schedules
SET status = 'cancelled'
WHERE status = 'pending'
  AND (EXISTS (SELECT 1 FROM thin_session_state s WHERE s.session_id = wakeup_schedules.session_id AND s.state = 'ended')
       OR EXISTS (SELECT 1 FROM chat_session_cancel_intents c WHERE c.session_id = wakeup_schedules.session_id AND c.status IN ('requested', 'settled'))
       OR EXISTS (SELECT 1 FROM delivery_stop_fences f WHERE f.session_id = wakeup_schedules.session_id)
       OR NOT (
           (source = 'user_requested' AND every_sec IS NULL AND fire_count = 0)
           OR (id LIKE 'model-availability-%' AND fire_count = 0 AND EXISTS (
               SELECT 1 FROM model_availability_waits m WHERE m.session_id = wakeup_schedules.session_id
                 AND m.resume_at_ms > 0 AND (m.resume_at_ms + 999) / 1000 = wakeup_schedules.next_at
                 AND (m.reason LIKE '%额度%' OR m.reason LIKE '%用量上限%' OR m.reason LIKE '%使用时段%')
                 AND m.reason NOT LIKE '%分钟后重试%' AND m.reason NOT LIKE '%启动阶段中断%'
           ))
       ));

UPDATE thin_session_state
SET state = 'waiting_user', waiting_for = NULL, wake_source = NULL,
    reason = '旧版自动唤醒已取消，任务记录已保留。',
    question = '旧版自动唤醒已取消。请告诉我接下来要怎么做。'
WHERE state = 'waiting_wake'
  AND EXISTS (SELECT 1 FROM wakeup_schedules w WHERE w.session_id = thin_session_state.session_id AND w.status = 'cancelled')
  AND NOT EXISTS (SELECT 1 FROM wakeup_schedules w WHERE w.session_id = thin_session_state.session_id AND w.status = 'pending');
