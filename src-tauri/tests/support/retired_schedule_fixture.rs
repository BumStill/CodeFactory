//! Test-only queries for upgrade fixtures; production never opens the retired schedule table.
use sqlx::SqlitePool;

pub(crate) fn legacy_fixture_sql(sql: &str) -> String {
    sql.replace("{legacy_wake_row}", "INSERT INTO wakeup_schedules")
}
macro_rules! legacy_wake_query {
    ($sql:literal $(,)?) => { sqlx::query(&$crate::agent::retired_schedule_fixture::legacy_fixture_sql($sql)) };
}
macro_rules! legacy_wake_raw {
    ($sql:literal $(,)?) => { sqlx::raw_sql(&$crate::agent::retired_schedule_fixture::legacy_fixture_sql($sql)) };
}
pub(crate) use {legacy_wake_query, legacy_wake_raw};

pub(crate) async fn pending_count(db: &SqlitePool, session: &str) -> i64 {
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='wakeup_schedules')").fetch_one(db).await.unwrap();
    if !exists { return 0; }
    sqlx::query_scalar("SELECT COUNT(*) FROM wakeup_schedules WHERE session_id=? AND status='pending'").bind(session).fetch_one(db).await.unwrap()
}
