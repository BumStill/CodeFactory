-- Known legacy framework prompts only. Do not classify arbitrary model prose.
UPDATE thin_session_state AS thin
SET state = 'ended',
    reason = CASE
        WHEN question = '任务还不能结束：上一条回复还有工作没有做完。需要你决定下一步。' THEN '上一回合已结束，执行记录保留在本会话'
        WHEN question = '任务还不能结束：' || waiting_for || '。需要你决定下一步。' THEN waiting_for
        WHEN failure_signature = 'workspace_busy' THEN '工作区分配锁由另一个进程持有，本轮未启动'
        WHEN failure_signature = 'local_store_contended' THEN '本地数据库繁忙，当前步骤未完成'
        WHEN question LIKE '当前没有可用模型，也没有已知恢复时间。%' THEN '当前没有可用模型，也没有已知恢复时间'
        ELSE COALESCE(NULLIF(CASE WHEN reason IS NOT question THEN reason END, ''),
                      '此前的自动接续已经停止' || COALESCE('：' || waiting_for, '') || '，原始执行记录仍保留')
    END,
    question = NULL, waiting_for = NULL, wake_source = NULL,
    outcome_location = '本会话记录与工作区改动'
WHERE state = 'waiting_user'
  AND NOT EXISTS (SELECT 1 FROM permission_intents p WHERE p.session_id = thin.session_id AND p.status = 'pending')
  AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.session_id = thin.session_id AND m.role = 'assistant' AND instr(m.content, thin.question) > 0)
  AND (trim(question) IN (
        '任务还没有完成。请告诉我接下来要怎么做。',
        '任务还不能结束：上一条回复还有工作没有做完。需要你决定下一步。',
        '没有活着的唤醒源，请选择继续监视或结束任务',
        '外部事项尚无法确认完成，且没有活着的唤醒源。请选择继续监视或结束任务。',
        '这一步没有可用的自动恢复来源。请告诉我是否继续，或换一种做法。',
        '当前没有可用模型，也没有已知恢复时间。请选择其他模型或确认稍后再试。',
        '应用重启后发现这个会话停在运行中，但找不到可续跑的回合。要我继续吗？',
        '本次权限请求已失效，操作没有执行。请告诉我是否重新发起权限请求。',
        '本地数据库暂时无法完成这一步，已保留执行记录。请告诉我是否稍后继续。',
        '旧版自动唤醒已取消。请告诉我接下来要怎么做。',
        '自动继续连续 3 次没有产生进展，已停止自动唤醒；任务停在这里，需要你回复后才能继续。'
      )
      OR question = '任务还不能结束：' || waiting_for || '。需要你决定下一步。'
      OR question LIKE '目前无法自动继续处理「%」。请告诉我接下来要怎么做。'
      OR question LIKE '目前无法自动确认「%」的结果。请告诉我该换个做法继续，还是先结束？'
      OR question LIKE '还在等「%」。要我继续等，还是先结束这个任务？'
      OR question LIKE '我在等「%」，但这不是我能自己确认的对象。请你决定是否继续，或告诉我下一步。'
      OR question LIKE '你等的 % 已失效（唤醒源不存在或已过期）。需要你决定是否继续等待或结束。'
      OR question LIKE '「%」的提醒已取消。请告诉我是否继续处理。'
      OR question LIKE '项目工作区无法恢复：%。请确认项目目录或远端登记分支仍可访问。'
      OR question LIKE '任务未能启动：%。用户消息已保留在本会话。'
      OR (failure_signature = 'workspace_busy' AND question = '另一个进程还占用着工作区。请求和已有改动已保留；请告诉我是否改用其他工作区。')
      OR (failure_signature = 'local_store_contended' AND question = '本地数据库仍繁忙，当前步骤没有完成。请告诉我是否稍后继续。'));
