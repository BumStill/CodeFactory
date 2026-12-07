-- Restore only M313b handoffs with a proven pre-upgrade terminal projection.
-- m313c_before must be the read-only pre-1.163.0 snapshot of this database.
UPDATE main.thin_session_state AS current
SET (state, waiting_for, wake_source, question, reason, outcome_location,
     failure_signature, consecutive_failures, updated_at) =
    (prior.state, prior.waiting_for, prior.wake_source, prior.question, prior.reason,
     prior.outcome_location, prior.failure_signature, prior.consecutive_failures, prior.updated_at)
FROM m313c_before.thin_session_state AS prior
WHERE current.session_id = prior.session_id
  AND prior.state = 'ended' AND current.state = 'waiting_user'
  AND current.updated_at >= prior.updated_at
  AND current.waiting_for IN ('上一条回复还有工作没有做完', '工作区还有未提交的改动，或暂时无法核验改动')
  AND current.question = '任务还不能结束：' || current.waiting_for || '。需要你决定下一步。'
  AND current.reason = current.question
  AND NOT EXISTS (SELECT 1 FROM main.messages m WHERE m.session_id = current.session_id AND m.created_at > prior.updated_at AND m.role = 'user')
  AND NOT EXISTS (SELECT 1 FROM main.chat_run_controls r WHERE r.session_id = current.session_id AND r.status IN ('active', 'cancel_requested'))
  AND NOT EXISTS (SELECT 1 FROM main.queued_dispatch_messages q WHERE q.session_id = current.session_id AND q.status = 'pending')
  AND NOT EXISTS (SELECT 1 FROM main.pending_steer_messages p WHERE p.session_id = current.session_id AND p.status = 'pending')
  AND NOT EXISTS (SELECT 1 FROM main.wakeup_schedules w WHERE w.session_id = current.session_id AND w.status = 'pending')
  AND NOT EXISTS (SELECT 1 FROM main.background_tasks b WHERE b.session_id = current.session_id AND (b.status = 'running' OR (b.wake_state = 'pending' AND NOT EXISTS (SELECT 1 FROM m313c_before.background_tasks old_task WHERE old_task.id = b.id AND old_task.wake_state = 'pending'))));
