-- M326: retire all outstanding schedules, preserving history for upgrade audits.
DROP TRIGGER IF EXISTS thin_ended_cancel_wakes;
DROP TRIGGER IF EXISTS thin_ended_insert_cancel_wakes;
UPDATE wakeup_schedules SET status = 'cancelled' WHERE status = 'pending';
