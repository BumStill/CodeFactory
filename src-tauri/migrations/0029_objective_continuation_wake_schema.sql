-- Migration 0028 shipped empty; keep its bytes and recorded checksum intact.
-- The same table may already exist from the runtime continuation scheduler.
CREATE TABLE IF NOT EXISTS wakeup_schedules (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    root_turn_id TEXT,
    prompt TEXT NOT NULL,
    source TEXT NOT NULL,
    after_sec INTEGER,
    every_sec INTEGER,
    next_at INTEGER NOT NULL,
    status TEXT NOT NULL,
    fire_count INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    last_fired_at INTEGER
);
