// SPDX-License-Identifier: Apache-2.0
use chrono::Utc;
use sqlx::{
    migrate::MigrateDatabase,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
    Row, SqlitePool,
};
use std::str::FromStr;
use std::time::Duration;

#[cfg(unix)]
fn is_process_alive(pid: u32) -> bool {
    // Signal 0 performs a liveness/permission check without delivering a
    // signal. EPERM still proves that the process exists.
    let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(windows)]
fn is_process_alive(pid: u32) -> bool {
    use std::ffi::c_void;

    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    const ERROR_ACCESS_DENIED: u32 = 5;
    const ERROR_INVALID_PARAMETER: u32 = 87;

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit_handle: i32, process_id: u32) -> *mut c_void;
        fn GetExitCodeProcess(process: *mut c_void, exit_code: *mut u32) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn GetLastError() -> u32;
    }

    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return match GetLastError() {
                ERROR_INVALID_PARAMETER => false,
                ERROR_ACCESS_DENIED => true,
                // Unknown inspection failures must not cause a live owner to
                // be killed. A later startup can retry the liveness check.
                _ => true,
            };
        }
        let mut exit_code = 0;
        let alive = GetExitCodeProcess(handle, &mut exit_code) != 0 && exit_code == STILL_ACTIVE;
        CloseHandle(handle);
        alive
    }
}

#[cfg(not(any(unix, windows)))]
fn is_process_alive(_pid: u32) -> bool {
    // Conservative fallback: never close an owner we cannot inspect.
    true
}

#[cfg(target_os = "macos")]
fn process_start_token(pid: u32) -> Option<String> {
    let mut info = unsafe { std::mem::zeroed::<libc::proc_bsdinfo>() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let read = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    (read == size).then(|| format!("{}:{}", info.pbi_start_tvsec, info.pbi_start_tvusec))
}

#[cfg(target_os = "linux")]
fn process_start_token(pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_name = stat.rsplit_once(')')?.1.trim();
    // /proc/<pid>/stat field 22 is the process start time. `after_name`
    // begins at field 3 (state), so the zero-based offset is 19.
    after_name.split_whitespace().nth(19).map(str::to_string)
}

#[cfg(windows)]
fn process_start_token(pid: u32) -> Option<String> {
    use std::ffi::c_void;

    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit_handle: i32, process_id: u32) -> *mut c_void;
        fn GetProcessTimes(
            process: *mut c_void,
            creation: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut creation = FileTime { low: 0, high: 0 };
        let mut exit = FileTime { low: 0, high: 0 };
        let mut kernel = FileTime { low: 0, high: 0 };
        let mut user = FileTime { low: 0, high: 0 };
        let ok = GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) != 0;
        CloseHandle(handle);
        ok.then(|| (((creation.high as u64) << 32) | creation.low as u64).to_string())
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn process_start_token(_pid: u32) -> Option<String> {
    None
}

/// Wall-clock process birth, used only to prove prior-process activity.
/// Failure to obtain OS evidence must fail closed (never label a turn orphaned).
pub(crate) fn current_process_started_at_ms() -> Option<i64> {
    let token = current_process_start_token()?;
    #[cfg(target_os = "macos")]
    {
        let (seconds, micros) = token.split_once(':')?;
        Some(seconds.parse::<i64>().ok()?.checked_mul(1000)? + micros.parse::<i64>().ok()? / 1000)
    }
    #[cfg(windows)]
    {
        Some((token.parse::<u64>().ok()? / 10_000).checked_sub(11_644_473_600_000)? as i64)
    }
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string("/proc/stat").ok()?;
        let boot = stat.lines().find_map(|line| line.strip_prefix("btime "))?.parse::<i64>().ok()?;
        let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        if ticks <= 0 { return None; }
        Some(boot * 1000 + token.parse::<i64>().ok()? * 1000 / ticks as i64)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    { let _ = token; None }
}

pub(crate) fn current_process_start_token() -> Option<String> {
    process_start_token(std::process::id())
}

pub(crate) fn process_identity_is_live(pid: u32, expected_start_token: Option<&str>) -> bool {
    if !is_process_alive(pid) {
        return false;
    }
    match expected_start_token {
        Some(expected) => process_start_token(pid)
            .map(|actual| actual == expected)
            // Inspection failure is not proof that an owner is dead.
            .unwrap_or(true),
        // Legacy jobs predate process identity tokens. Preserve their original
        // conservative PID-only behavior instead of killing a possibly live job.
        None => true,
    }
}

// The write-transaction entry point and its contention vocabulary live in a
// dependency-free module (`storage::write_lock`) so the integration tests that
// include production modules via `#[path]` reuse the *same* implementation the
// app ships instead of a weaker test double. Re-exported here because
// `storage::db` is the path every caller already uses.
#[allow(unused_imports)]
pub use super::write_lock::{
    begin_write, contention_backoff, is_lock_contention, is_lock_contention_message, retry_write,
    rollback_idle_transactions, BUSY_TIMEOUT, CONTENTION_ATTEMPTS, LOCAL_STORE_CONTENDED,
};

/// Contention test for callers whose write goes through a store API that wraps
/// its driver error in `anyhow` (the Objective store). Without this the caller
/// only sees a rendered message string, which is exactly how a lost decision
/// write used to look like an ordinary agent failure.
pub fn is_contention_anyhow(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<sqlx::Error>()
        .map(is_lock_contention)
        .unwrap_or(false)
        || is_lock_contention_message(&format!("{error:#}"))
}

/// The explicit per-connection configuration for the production pool.
///
/// Every field here is a pragma SQLite does *not* default the way the app
/// needs, and it must hold for **every** connection in the pool, not just the
/// one that happened to run a startup `PRAGMA`. `SqliteConnectOptions` is
/// applied by sqlx on each new connection, which is the only way to guarantee
/// that.
fn pool_connect_options(
    db_path: &str,
) -> std::result::Result<SqliteConnectOptions, sqlx::Error> {
    Ok(SqliteConnectOptions::from_str(db_path)?
        .create_if_missing(true)
        // WAL: readers never block the writer and the writer never blocks
        // readers, which is what lets a monitoring `sqlite3` reader coexist
        // with a live turn. Pinned so a future default change cannot silently
        // move the app to a journal mode where that is false.
        .journal_mode(SqliteJournalMode::Wal)
        // FULL, the sqlx default this pool always ran with. NORMAL would save an
        // fsync per commit, but it lets a machine-level power loss drop the
        // last committed transactions — and side-effect receipts are what stop
        // a push or publish from being dispatched twice after a crash. Lock
        // contention is handled by IMMEDIATE writes and in-place retry, not by
        // weakening durability.
        .synchronous(SqliteSynchronous::Full)
        // ON for every connection: without it `ON DELETE CASCADE` ownership
        // (session → plan history, tasks → attempts) is silently not enforced
        // on any connection that missed a one-off startup PRAGMA.
        .foreign_keys(true)
        .busy_timeout(BUSY_TIMEOUT))
}

fn pool_builder() -> SqlitePoolOptions {
    SqlitePoolOptions::new()
        .max_connections(5)
        // Bounded wait for a pooled connection. Without it, every connection
        // being held (e.g. by a leaked transaction before the release cleanup
        // existed) turned "send a message" into an unbounded hang.
        .acquire_timeout(Duration::from_secs(30))
        // A bare `BEGIN IMMEDIATE` executed with `execute()` is invisible to
        // sqlx's transaction bookkeeping. If its owner returns early or is
        // cancelled, the connection comes back to the pool still holding the
        // database write lock, and every later send fails with code 5 until the
        // app restarts (Windows field report, 2026-10-21). SQLite's autocommit
        // flag is checked on return, and only a leaked transaction is rolled
        // back, so a resumed background write is no longer a permanent outage.
        .after_release(|connection, _metadata| {
            Box::pin(async move {
                if connection_open_transaction(connection).await {
                    tracing::warn!(
                        "rolling back a SQLite transaction leaked into the connection pool"
                    );
                    sqlx::query("ROLLBACK").execute(&mut *connection).await?;
                }
                Ok(true)
            })
        })
}

/// True when the connection is inside a transaction. Reads the same autocommit
/// flag sqlx's own executor uses, without needing a second statement (a
/// statement would itself be part of the leak we are cleaning).
async fn connection_open_transaction(connection: &mut sqlx::SqliteConnection) -> bool {
    // `libsqlite3-sys` is already linked by the sqlx SQLite driver, so this
    // symbol resolves without adding a second SQLite build dependency.
    extern "C" {
        fn sqlite3_get_autocommit(db: *mut std::ffi::c_void) -> i32;
    }
    let mut handle = match connection.lock_handle().await {
        Ok(handle) => handle,
        Err(_) => return false,
    };
    let raw = handle.as_raw_handle().as_ptr().cast();
    // SAFETY: `lock_handle` guarantees the driver's background thread is not
    // touching this handle, and sqlite3_get_autocommit only reads connection
    // state on the current thread.
    unsafe { sqlite3_get_autocommit(raw) == 0 }
}

pub async fn connect(db_path: &str) -> crate::errors::Result<SqlitePool> {
    connect_inner(db_path, false).await
}

pub async fn connect_startup(db_path: &str) -> crate::errors::Result<SqlitePool> {
    connect_inner(db_path, true).await
}

async fn connect_inner(db_path: &str, startup: bool) -> crate::errors::Result<SqlitePool> {
    if !sqlx::Sqlite::database_exists(db_path)
        .await
        .unwrap_or(false)
    {
        sqlx::Sqlite::create_database(db_path).await?;
    }
    // Configuring through `connect_with` (not a follow-up `PRAGMA`) is what
    // makes journal mode / sync / FK / busy timeout apply to every pooled
    // connection: sqlx runs these pragmas as part of each connection's
    // handshake, and a failure to apply them fails the connect instead of
    // being swallowed.
    let pool = pool_builder()
        .connect_with(pool_connect_options(db_path)?)
        .await?;

    initialize(&pool, startup).await?;
    Ok(pool)
}

// Known legacy framework prompts only. Do not classify arbitrary model prose.
const M327_LEGACY_QUESTIONS: &str = r#"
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
"#;

pub(crate) async fn retire_legacy_framework_questions(pool: &SqlitePool) -> sqlx::Result<u64> {
    Ok(sqlx::query(M327_LEGACY_QUESTIONS).execute(pool).await?.rows_affected())
}

async fn initialize(pool: &SqlitePool, startup: bool) -> crate::errors::Result<()> {
    // sqlx file-based migrations first — they handle the cases where a
    // version slot is unclaimed in the user's `_sqlx_migrations` table.
    // We ignore the result on a checksum/version mismatch so that the
    // ensure_schema pass below can still run; the row-level damage from
    // a half-applied migration is what we're working around here.
    let migrated = match sqlx::migrate!("./migrations").run(pool).await {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!("sqlx::migrate reported {e}; falling back to idempotent ensure_schema");
            false
        }
    };

    // Idempotent schema sync — see ensure_schema doc-comment for the why.
    ensure_schema_inner(pool, startup).await.map_err(|error| crate::errors::AppError::Other(
        format!("Database startup schema repair failed (MEM-A/legacy upgrade): {error}")
    ))?;
    // Fail at startup, never after a user starts a turn. Preparing these
    // statements verifies all MEM-A columns/tables before publishing the pool.
    for statement in [
        "SELECT seq, revision FROM messages LIMIT 0",
        "SELECT name, enabled, updated_at FROM feature_flags LIMIT 0",
        "SELECT id, session_id, created_at, flag_enabled, source_count, excluded_count, wire_fingerprint, payload_json FROM assembly_manifests LIMIT 0",
    ] {
        sqlx::query(statement).execute(pool).await.map_err(|error|
            crate::errors::AppError::Other(format!("Database startup schema verification failed (MEM-A): {error}"))
        )?;
    }

    // Foreign keys need no follow-up PRAGMA here: `foreign_keys(true)` in
    // `pool_connect_options` turns them on for every connection in the pool,
    // including the four the previous single-shot `PRAGMA foreign_keys = ON`
    // could never reach.
    if startup {
        crate::agent::thin_state::ensure(pool).await?;
        crate::commands::pm_runtime::migrate_local_router(pool).await?;
        if crate::session_title::repair_dispatch_titles(pool).await.is_err() {
            tracing::warn!("local dispatch title repair deferred until next startup");
        }
        if !migrated {
            // Old stores can fail SQLx checksum validation. Apply the retirement
            // once even on that compatibility path; never start the runtime if
            // outstanding schedules could not be retired.
            let mut tx = begin_write(pool).await?;
            sqlx::query("CREATE TABLE IF NOT EXISTS wake_migration_receipts(version INTEGER PRIMARY KEY)")
                .execute(&mut *tx).await?;
            if sqlx::query("INSERT OR IGNORE INTO wake_migration_receipts VALUES (326)")
                .execute(&mut *tx).await?.rows_affected() == 1
            {
                for migration in [
                    include_str!("../../migrations/0029_objective_continuation_wake_schema.sql"),
                    include_str!("../../migrations/0030_retire_scheduled_wakeups.sql"),
                ] {
                    // Let SQLite parse comments, strings and trigger bodies.
                    sqlx::Executor::execute(&mut *tx, sqlx::raw_sql(migration)).await?;
                }
            }
            tx.commit().await?;
        }
    }
    retire_unused_feature_tables(pool).await?;
    Ok(())
}

/// Historical SQLx migrations are immutable. Remove their retired tables only
/// after schema repair, with the emptiness check and DROP under a writer lock.
async fn retire_unused_feature_tables(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    // Child-first. If a child has data, its populated parent cannot be dropped
    // (but an empty parent may still be referenced by an empty legacy schema).
    const TABLES: &[(&str, &[&str])] = &[
        ("benchmark_trials", &[]),
        ("benchmark_runs", &["benchmark_trials"]),
        ("knowledge_fts", &[]),
        ("knowledge_chunks", &[]),
        ("knowledge_documents", &["knowledge_chunks"]),
        ("knowledge_libraries", &["knowledge_documents"]),
        ("retrieval_events", &[]),
        ("memories", &[]),
        ("memory_settings", &[]),
    ];
    let mut tx = begin_write(pool).await?;
    let mut present: std::collections::HashSet<String> = sqlx::query_scalar(
        "SELECT name FROM main.sqlite_schema WHERE type = 'table'",
    )
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .collect();
    for &(table, children) in TABLES {
        if !present.contains(table) {
            continue;
        }
        // FTS5 owns its shadow tables; check for indexed rows on the virtual
        // table and let SQLite remove the shadows together with it.
        let has_rows: bool = sqlx::query_scalar(&format!(
            "SELECT EXISTS(SELECT 1 FROM main.\"{table}\" LIMIT 1)"
        ))
        .fetch_one(&mut *tx)
        .await?;
        if has_rows || children.iter().any(|child| present.contains(*child)) {
            tracing::warn!(table, has_rows, "M316: retaining retired SQLite table with data or retained child");
            continue;
        }
        sqlx::query(&format!("DROP TABLE main.\"{table}\""))
            .execute(&mut *tx)
            .await?;
        present.remove(table);
    }
    tx.commit().await
}

/// Make sure every column the application code expects actually exists on
/// the live DB, regardless of which historical mix of migrations the user
/// has had applied.
///
/// Background: early versions of CodeFactory shipped a series of small
/// migration files (`0002_tool_calls`, `0003_tasks`, `0004_task_verification`,
/// `0005_cost_entries`, …) that were later consolidated/dropped from the
/// repo. Users' DBs still carry their effects, including entries in
/// `_sqlx_migrations` claiming versions 2-5 are applied. When a new
/// migration file gets dropped in at version 2 with different content
/// (as happened with `0002_reasoning_content.sql`), sqlx sees the slot
/// already taken and either errors out or silently skips — leaving the
/// expected column missing. The visible symptom was sessions failing to
/// load because `SELECT * FROM messages` returned rows that couldn't
/// deserialize into a Message struct expecting `reasoning_content`.
///
/// This function bypasses all of that: it reads `pragma_table_info` and
/// conditionally ALTERs missing columns. Safe to run on every startup,
/// works for fresh installs and any historical state alike.
async fn table_exists(pool: &SqlitePool, table: &str) -> crate::errors::Result<bool> {
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?")
            .bind(table)
            .fetch_one(pool)
            .await?;
    Ok(count > 0)
}

async fn ensure_schema(pool: &SqlitePool) -> crate::errors::Result<()> {
    ensure_schema_inner(pool, false).await
}

// CF-DOT-030-W. Use the same runtime schema sync as delivery_authorized.
// A new SQLx slot would make older versions enter the M326 fallback on rollback.
// Zero and NULL never authorize observation of historical deliveries.
async fn ensure_delivery_epochs(pool: &SqlitePool, startup: bool) -> crate::errors::Result<()> {
    ensure_column(pool, "sessions", "delivery_auth_epoch", "INTEGER NOT NULL DEFAULT 0 CHECK(typeof(delivery_auth_epoch)='integer' AND delivery_auth_epoch>=0)").await?;
    ensure_column(pool, "delivery_runs", "observation_auth_epoch", "INTEGER CHECK(observation_auth_epoch IS NULL OR (typeof(observation_auth_epoch)='integer' AND observation_auth_epoch>0))").await?;
    // Partial schema sync can precede creation of sessions. Defer only its
    // triggers in that case. Runtime startup still requires all five triggers.
    if !startup && !table_exists(pool, "sessions").await? {
        return Ok(());
    }
    // Old binaries never write the new columns. Keep the invalidation in SQLite.
    // A repeated explicit grant is a new generation, a policy no-op is not.
    let mut tx = begin_write(pool).await?;
    sqlx::Executor::execute(&mut *tx, sqlx::raw_sql("CREATE TRIGGER IF NOT EXISTS delivery_epoch_grant AFTER UPDATE OF delivery_authorized ON sessions
        BEGIN UPDATE sessions SET delivery_auth_epoch=delivery_auth_epoch+1 WHERE id=NEW.id; END;
        CREATE TRIGGER IF NOT EXISTS delivery_epoch_policy AFTER UPDATE OF delivery_ceiling,release_urgency,delivery_mode ON sessions
        WHEN OLD.delivery_ceiling IS NOT NEW.delivery_ceiling OR OLD.release_urgency IS NOT NEW.release_urgency
          OR OLD.delivery_mode IS NOT NEW.delivery_mode
        BEGIN UPDATE sessions SET delivery_auth_epoch=delivery_auth_epoch+1 WHERE id=NEW.id; END;
        CREATE TRIGGER IF NOT EXISTS delivery_epoch_stop AFTER INSERT ON delivery_stop_fences
        BEGIN UPDATE sessions SET delivery_auth_epoch=delivery_auth_epoch+1 WHERE id=NEW.session_id; END;
        CREATE TRIGGER IF NOT EXISTS delivery_epoch_restop AFTER UPDATE ON delivery_stop_fences
        BEGIN UPDATE sessions SET delivery_auth_epoch=delivery_auth_epoch+1 WHERE id=NEW.session_id; END;
        CREATE TRIGGER IF NOT EXISTS delivery_epoch_resume AFTER DELETE ON delivery_stop_fences
        BEGIN UPDATE sessions SET delivery_auth_epoch=delivery_auth_epoch+1 WHERE id=OLD.session_id; END;")).await?;
    tx.commit().await?;
    Ok(())
}

async fn ensure_schema_inner(pool: &SqlitePool, startup: bool) -> crate::errors::Result<()> {
    // M287b R1: migration slots in long-lived user databases are not a
    // sufficient production guarantee. Keep the canonical 0027 DDL in the
    // same idempotent startup repair path as every other satellite schema.
    sqlx::raw_sql(include_str!("../../migrations/0027_session_liveness.sql"))
        .execute(pool)
        .await?;
    ensure_column(pool, "sessions", "delivery_mode", "TEXT NOT NULL DEFAULT 'legacy' CHECK (delivery_mode IN ('thin', 'legacy'))").await?;
    ensure_column(pool, "sessions", "parent_session_id", "TEXT").await?;
    sqlx::query("CREATE TABLE IF NOT EXISTS thin_delivery_refs (session_id TEXT PRIMARY KEY, branch TEXT NOT NULL, pr_number INTEGER NOT NULL, ceiling TEXT NOT NULL)")
        .execute(pool).await?;
    // Session → PR is durable product intent: the workspace may return to main
    // after merge, while the conversation still needs to show its own delivery.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS session_delivery_refs (
            session_id TEXT PRIMARY KEY,
            branch TEXT NOT NULL,
            pr_number INTEGER NOT NULL,
            pr_url TEXT NOT NULL,
            commit_sha TEXT,
            updated_at TEXT NOT NULL
        )",
    )
    .execute(pool)
    .await?;

    // CF-STOP：会话级交付停止栅栏。停止之后这个会话名下**还没发生**的交付动作
    // （推送 / 开 PR / 合并 / 发版）一律不再执行；背景见
    // `docs/specs/feature-specs/stop-means-stop.md`。
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS delivery_stop_fences (
            session_id    TEXT PRIMARY KEY,
            reason        TEXT NOT NULL,
            pr_number     INTEGER,
            stopped_at_ms INTEGER NOT NULL
        )",
    )
    .execute(pool)
    .await?;

    // ── Tables that historic ad-hoc migrations created — fresh installs
    //    miss them and the corresponding command modules would crash on
    //    first use. CREATE IF NOT EXISTS is a no-op on existing DBs.

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS cost_entries (
            id            TEXT PRIMARY KEY,
            session_id    TEXT NOT NULL,
            model         TEXT NOT NULL,
            endpoint      TEXT NOT NULL,
            input_tokens  INTEGER NOT NULL,
            output_tokens INTEGER NOT NULL,
            cost_usd      REAL    NOT NULL,
            created_at    TEXT    NOT NULL
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_cost_entries_session ON cost_entries(session_id)")
        .execute(pool)
        .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_cost_entries_created ON cost_entries(created_at)")
        .execute(pool)
        .await?;

    // Request-level model usage is the accounting truth source. The legacy
    // cost_entries table only captured the final tool-free round and applied a
    // single guessed price to every provider, so it remains for rollback but
    // is no longer suitable for user-facing totals.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS model_usage_events (
            id                 TEXT PRIMARY KEY,
            request_id         TEXT NOT NULL UNIQUE,
            attempt_id         TEXT,
            session_id         TEXT NOT NULL,
            task_id            TEXT,
            surface            TEXT NOT NULL,
            provider           TEXT NOT NULL,
            endpoint           TEXT NOT NULL,
            model              TEXT NOT NULL,
            input_tokens       INTEGER NOT NULL CHECK(input_tokens >= 0),
            output_tokens      INTEGER NOT NULL CHECK(output_tokens >= 0),
            reasoning_tokens   INTEGER NOT NULL DEFAULT 0 CHECK(reasoning_tokens >= 0),
            cached_tokens      INTEGER NOT NULL DEFAULT 0 CHECK(cached_tokens >= 0),
            actual_cost_usd    REAL,
            estimated_cost_usd REAL,
            cost_source        TEXT NOT NULL,
            source             TEXT NOT NULL DEFAULT 'provider_usage',
            created_at         TEXT NOT NULL
        )",
    )
    .execute(pool)
    .await?;
    ensure_column(pool, "model_usage_events", "attempt_id", "TEXT").await?;
    // M212：按端点每日预算用的人民币估算（元），与 estimated_cost_usd 并存。
    ensure_column(pool, "model_usage_events", "estimated_cost_cny", "REAL").await?;
    sqlx::query("CREATE TABLE IF NOT EXISTS endpoint_daily_balances (endpoint TEXT NOT NULL, day_start_ms INTEGER NOT NULL, opening_cny REAL NOT NULL, topped_up_cny REAL NOT NULL DEFAULT 0, current_cny REAL NOT NULL, PRIMARY KEY(endpoint, day_start_ms))")
        .execute(pool).await?;
    sqlx::query("UPDATE model_usage_events SET attempt_id = request_id WHERE attempt_id IS NULL")
        .execute(pool)
        .await?;
    sqlx::query(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_model_usage_attempt ON model_usage_events(attempt_id)",
    )
    .execute(pool)
    .await?;
    for index_sql in [
        "CREATE INDEX IF NOT EXISTS idx_model_usage_created ON model_usage_events(created_at)",
        "CREATE INDEX IF NOT EXISTS idx_model_usage_session ON model_usage_events(session_id, created_at)",
        "CREATE INDEX IF NOT EXISTS idx_model_usage_surface ON model_usage_events(surface, created_at)",
        "CREATE INDEX IF NOT EXISTS idx_model_usage_model ON model_usage_events(model, created_at)",
    ] {
        sqlx::query(index_sql).execute(pool).await?;
    }

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS usage_tracking_metadata (
            singleton  INTEGER PRIMARY KEY CHECK(singleton = 1),
            started_at TEXT NOT NULL
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS usage_budget_receipts (
            id            TEXT PRIMARY KEY,
            period_kind   TEXT NOT NULL,
            period_key    TEXT NOT NULL,
            threshold     REAL NOT NULL,
            usage_tokens  INTEGER NOT NULL,
            limit_tokens  INTEGER NOT NULL,
            triggered_at  TEXT NOT NULL,
            UNIQUE(period_kind, period_key, threshold)
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS usage_migration_receipts (
            version      TEXT PRIMARY KEY,
            scanned      INTEGER NOT NULL,
            inserted     INTEGER NOT NULL,
            skipped      INTEGER NOT NULL,
            conflicted   INTEGER NOT NULL,
            completed_at TEXT NOT NULL
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_usage_budget_period
         ON usage_budget_receipts(period_kind, period_key)",
    )
    .execute(pool)
    .await?;
    let tracking_started = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    sqlx::query(
        "INSERT OR IGNORE INTO usage_tracking_metadata(singleton, started_at) VALUES (1, ?)",
    )
    .bind(&tracking_started)
    .execute(pool)
    .await?;
    sqlx::query(
        "UPDATE usage_tracking_metadata
         SET started_at = strftime('%Y-%m-%dT%H:%M:%fZ', started_at)
         WHERE strftime('%Y-%m-%dT%H:%M:%fZ', started_at) IS NOT NULL",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "UPDATE model_usage_events
         SET created_at = strftime('%Y-%m-%dT%H:%M:%fZ', created_at)
         WHERE strftime('%Y-%m-%dT%H:%M:%fZ', created_at) IS NOT NULL",
    )
    .execute(pool)
    .await?;

    // Link the assistant transcript row to the exact provider attempt. This
    // lets startup repair distinguish a live-recorded round from a genuinely
    // historical message without comparing token values or timestamps.
    ensure_column(pool, "messages", "usage_request_id", "TEXT").await?;
    if table_exists(pool, "messages").await? {
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_messages_usage_request ON messages(usage_request_id)",
        )
        .execute(pool)
        .await?;
    }

    let migration_needed: i64 = sqlx::query_scalar("SELECT count(*) FROM usage_migration_receipts WHERE version='usage-v1'")
        .fetch_one(pool).await?;
    if !startup || migration_needed == 0 {
    let mut migration_scanned = 0_i64;
    let mut migration_inserted = 0_i64;
    let mut migration_skipped = 0_i64;
    let mut migration_conflicted = 0_i64;

    // Backfill per-message provider usage first. Assistant messages already
    // preserve one usage object per provider round, including tool rounds.
    // The deterministic request id makes startup repair safe to rerun.
    if table_exists(pool, "messages").await? && table_exists(pool, "sessions").await? {
        let message_scanned: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM messages m
             WHERE m.role = 'assistant'
               AND (COALESCE(m.input_tokens, 0) > 0 OR COALESCE(m.output_tokens, 0) > 0)
               AND m.created_at < CAST(strftime('%s', (
                   SELECT started_at FROM usage_tracking_metadata WHERE singleton = 1
               )) AS INTEGER) * 1000",
        )
        .fetch_one(pool)
        .await?;
        let message_conflicted: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM messages m
             WHERE m.role = 'assistant'
               AND (COALESCE(m.input_tokens, 0) > 0 OR COALESCE(m.output_tokens, 0) > 0)
               AND m.created_at < CAST(strftime('%s', (
                   SELECT started_at FROM usage_tracking_metadata WHERE singleton = 1
               )) AS INTEGER) * 1000
               AND (EXISTS (
                   SELECT 1 FROM model_usage_events existing
                   WHERE existing.request_id = 'message:' || m.id
               ) OR (m.usage_request_id IS NOT NULL AND EXISTS (
                   SELECT 1 FROM model_usage_events live
                   WHERE live.request_id = m.usage_request_id
               )))",
        )
        .fetch_one(pool)
        .await?;
        let message_result = sqlx::query(
            "INSERT OR IGNORE INTO model_usage_events (
                id, request_id, attempt_id, session_id, task_id, surface, provider, endpoint, model,
                input_tokens, output_tokens, reasoning_tokens, cached_tokens,
                actual_cost_usd, estimated_cost_usd, cost_source, source, created_at
             )
             SELECT 'message:' || m.id, 'message:' || m.id, 'message:' || m.id, m.session_id, NULL,
                    'interactive', 'historical', 'historical-message',
                    COALESCE(m.model_id, s.model_id, 'unknown'),
                    COALESCE(m.input_tokens, 0), COALESCE(m.output_tokens, 0), 0, 0,
                    NULL, NULL, 'unknown', 'backfill_message',
                    strftime('%Y-%m-%dT%H:%M:%fZ', m.created_at / 1000.0, 'unixepoch')
             FROM messages m
             LEFT JOIN sessions s ON s.id = m.session_id
             WHERE m.role = 'assistant'
               AND (COALESCE(m.input_tokens, 0) > 0 OR COALESCE(m.output_tokens, 0) > 0)
               AND m.created_at < CAST(strftime('%s', (
                   SELECT started_at FROM usage_tracking_metadata WHERE singleton = 1
               )) AS INTEGER) * 1000
               AND (m.usage_request_id IS NULL OR NOT EXISTS (
                   SELECT 1 FROM model_usage_events live
                   WHERE live.request_id = m.usage_request_id
               ))",
        )
        .execute(pool)
        .await?;
        migration_scanned += message_scanned;
        migration_inserted += message_result.rows_affected() as i64;
        migration_conflicted += message_conflicted;
        migration_skipped +=
            (message_scanned - message_result.rows_affected() as i64 - message_conflicted).max(0);
    }

    // Legacy cost rows are incomplete estimates. Import only rows that do not
    // match a message backfill, and never promote their guessed dollars to
    // provider-actual spend.
    let legacy_scanned: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM cost_entries")
        .fetch_one(pool)
        .await?;
    let legacy_skipped: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM cost_entries c
         WHERE EXISTS (
             SELECT 1 FROM model_usage_events u
             WHERE u.source = 'backfill_message'
               AND u.session_id = c.session_id
               AND u.input_tokens = c.input_tokens
               AND u.output_tokens = c.output_tokens
         )",
    )
    .fetch_one(pool)
    .await?;
    let legacy_conflicted: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM cost_entries c
         WHERE NOT EXISTS (
             SELECT 1 FROM model_usage_events u
             WHERE u.source = 'backfill_message'
               AND u.session_id = c.session_id
               AND u.input_tokens = c.input_tokens
               AND u.output_tokens = c.output_tokens
         ) AND EXISTS (
             SELECT 1 FROM model_usage_events existing
             WHERE existing.request_id = 'legacy:' || c.id
         )",
    )
    .fetch_one(pool)
    .await?;
    let legacy_result = sqlx::query(
        "INSERT OR IGNORE INTO model_usage_events (
            id, request_id, attempt_id, session_id, task_id, surface, provider, endpoint, model,
            input_tokens, output_tokens, reasoning_tokens, cached_tokens,
            actual_cost_usd, estimated_cost_usd, cost_source, source, created_at
         )
         SELECT 'legacy:' || c.id, 'legacy:' || c.id, 'legacy:' || c.id, c.session_id, NULL,
                'interactive', c.endpoint, c.endpoint, c.model,
                c.input_tokens, c.output_tokens, 0, 0,
                NULL, c.cost_usd, 'legacy_estimate', 'legacy_cost_entry',
                COALESCE(strftime('%Y-%m-%dT%H:%M:%fZ', c.created_at), c.created_at)
         FROM cost_entries c
         WHERE NOT EXISTS (
             SELECT 1 FROM model_usage_events u
             WHERE u.source = 'backfill_message'
               AND u.session_id = c.session_id
               AND u.input_tokens = c.input_tokens
               AND u.output_tokens = c.output_tokens
         )",
    )
    .execute(pool)
    .await?;
    migration_scanned += legacy_scanned;
    migration_inserted += legacy_result.rows_affected() as i64;
    migration_skipped += legacy_skipped;
    migration_conflicted += legacy_conflicted;

    sqlx::query(
        "INSERT OR IGNORE INTO usage_migration_receipts
         (version, scanned, inserted, skipped, conflicted, completed_at)
         VALUES ('usage-v1', ?, ?, ?, ?, ?)",
    )
    .bind(migration_scanned)
    .bind(migration_inserted)
    .bind(migration_skipped)
    .bind(migration_conflicted)
    .bind(Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
    .execute(pool)
    .await?;
    }

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS task_runs (
            id              TEXT PRIMARY KEY,
            session_id      TEXT NOT NULL,
            title           TEXT NOT NULL,
            description     TEXT NOT NULL,
            status          TEXT NOT NULL,
            cwd             TEXT NOT NULL,
            parent_task_id  TEXT,
            sub_session_id  TEXT,
            created_at      TEXT NOT NULL,
            started_at      TEXT,
            completed_at    TEXT,
            result          TEXT,
            error           TEXT,
            attempt_count   INTEGER NOT NULL DEFAULT 0,
            task_context_json TEXT
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_task_runs_session ON task_runs(session_id)")
        .execute(pool)
        .await?;
    // β (2026-09-28): the structured read-only flag for delegated tasks — the
    // only thing that makes a subagent turn review-only. Installed through the
    // idempotent column sync rather than a versioned migration because the
    // production startup order is `migrate!` → `ensure_schema`: a migration that
    // ALTERs `task_runs` would run before this CREATE TABLE on a fresh database
    // and fail with "no such table", leaving the column missing for good.
    ensure_column(pool, "task_runs", "read_only", "INTEGER NOT NULL DEFAULT 0").await?;

    // CF-EVO-R1: normalized tool lifecycle is the observation truth source.
    // Historic databases may only have messages.tool_calls JSON, so create
    // the table idempotently instead of trusting a migration version slot.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS tool_calls (
            id          TEXT PRIMARY KEY,
            message_id  TEXT NOT NULL,
            tool_name   TEXT NOT NULL,
            arguments   TEXT NOT NULL DEFAULT '{}',
            result      TEXT,
            metadata    TEXT,
            status      TEXT NOT NULL DEFAULT 'pending',
            error       TEXT,
            duration_ms INTEGER,
            created_at  INTEGER NOT NULL
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_tool_calls_message ON tool_calls(message_id)")
        .execute(pool)
        .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_tool_calls_status ON tool_calls(status)")
        .execute(pool)
        .await?;
    ensure_column(pool, "tool_calls", "metadata", "TEXT").await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS task_dependencies (
            task_id            TEXT NOT NULL,
            depends_on_task_id TEXT NOT NULL,
            PRIMARY KEY (task_id, depends_on_task_id)
        )",
    )
    .execute(pool)
    .await?;

    // Per-message git checkpoints: every user message that kicks off
    // agent work captures the working tree state so the user can revert
    // any wrong-direction change with one click. See agent/checkpoint.rs
    // for the snapshot mechanics.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS checkpoints (
            id          TEXT PRIMARY KEY,
            session_id  TEXT NOT NULL,
            message_id  TEXT,
            cwd         TEXT NOT NULL,
            git_sha     TEXT NOT NULL,
            label       TEXT NOT NULL,
            created_at  TEXT NOT NULL,
            reverted    INTEGER NOT NULL DEFAULT 0
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_checkpoints_session ON checkpoints(session_id)")
        .execute(pool)
        .await?;

    // Completion-gate control events. The gate injects prompts to make the
    // loop keep working; those are framework instructions, never conversation.
    // Keeping them in `messages` made them role=user rows that had to be
    // filtered out of replay, out of the transcript, out of user-turn paging
    // and out of intent extraction — and one missed filter once turned an
    // internal notice into the next turn's completion instruction. They live
    // here instead, where nothing has to defend against them.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS gate_events (
            id          TEXT PRIMARY KEY,
            session_id  TEXT NOT NULL,
            kind        TEXT NOT NULL,
            content     TEXT NOT NULL DEFAULT '',
            message_id  TEXT,
            created_at  INTEGER NOT NULL
        )",
    )
    .execute(pool)
    .await?;
    // `message_id` post-dates the table by one release slot — DBs created by
    // the first gate_events build need it added rather than recreated.
    ensure_column(pool, "gate_events", "message_id", "TEXT").await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_gate_events_session ON gate_events(session_id, kind)",
    )
    .execute(pool)
    .await?;
    // `load_agent_history` anti-joins on this for every agent turn.
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_gate_events_message ON gate_events(message_id, kind)",
    )
    .execute(pool)
    .await?;

    // ── Per-column adds for messages — covers the v0.3.7 regression and
    //    any prior divergence between code and old DBs.
    ensure_column(pool, "messages", "tool_calls", "TEXT").await?;
    ensure_column(pool, "messages", "reasoning_content", "TEXT").await?;
    ensure_column(pool, "messages", "completion_state", "TEXT").await?;
    ensure_column(pool, "messages", "endpoint_id", "TEXT").await?;
    ensure_message_sequence_schema(pool).await?;

    // The turn-notice dedup check filters by (session_id, completion_state)
    // before its LIKE, so this turns a full conversation scan per turn into an
    // index seek over the handful of notice rows.
    //
    // Two ordering constraints: it must follow the ensure_column above
    // (`completion_state` is not in 0001_init.sql), and it must tolerate a
    // `messages` table that predates `session_id` — ensure_schema's whole job
    // is surviving whatever historical schema the user actually has, so it
    // checks rather than assumes.
    let message_columns: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('messages')")
            .fetch_all(pool)
            .await?;
    if message_columns.iter().any(|c| c == "session_id") {
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_messages_session_completion_state \
             ON messages(session_id, completion_state)",
        )
        .execute(pool)
        .await?;
    }

    // Append-only structured execution-route snapshots. They remain beside
    // the transcript, so old builds can ignore them without losing messages.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS chat_plan_events (
            id             TEXT PRIMARY KEY,
            session_id     TEXT NOT NULL,
            root_turn_id   TEXT NOT NULL,
            revision       INTEGER NOT NULL,
            plan_json      TEXT NOT NULL,
            explanation    TEXT,
            waiting_reason TEXT,
            change_reason  TEXT,
            created_at     INTEGER NOT NULL,
            UNIQUE(root_turn_id, revision),
            FOREIGN KEY(session_id) REFERENCES sessions(id) ON DELETE CASCADE
        )",
    )
    .execute(pool)
    .await?;
    let plan_session_cascade: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)
         FROM pragma_foreign_key_list('chat_plan_events')
         WHERE \"table\" = 'sessions' AND on_delete = 'CASCADE'",
    )
    .fetch_one(pool)
    .await?;
    if plan_session_cascade == 0 {
        // Early development builds created this table before the ownership
        // cascade was specified. Rebuild it transactionally so those databases
        // do not retain orphaned plan history after a session is deleted.
        let sessions_exist: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type = 'table' AND name = 'sessions'",
        )
        .fetch_one(pool)
        .await?;
        let source_has_next_action_owner: bool = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM pragma_table_info('chat_plan_events')
             WHERE name = 'next_action_owner'",
        )
        .fetch_one(pool)
        .await?
            > 0;
        let mut migration = pool.begin().await?;
        sqlx::query("DROP TABLE IF EXISTS chat_plan_events_with_session_cascade")
            .execute(&mut *migration)
            .await?;
        sqlx::query(
            "CREATE TABLE chat_plan_events_with_session_cascade (
                id             TEXT PRIMARY KEY,
                session_id     TEXT NOT NULL,
                root_turn_id   TEXT NOT NULL,
                revision       INTEGER NOT NULL,
                plan_json      TEXT NOT NULL,
                explanation    TEXT,
                waiting_reason TEXT,
                next_action_owner TEXT NOT NULL DEFAULT 'system',
                change_reason  TEXT,
                created_at     INTEGER NOT NULL,
                UNIQUE(root_turn_id, revision),
                FOREIGN KEY(session_id) REFERENCES sessions(id) ON DELETE CASCADE
            )",
        )
        .execute(&mut *migration)
        .await?;
        let copy_sql = if sessions_exist == 0 && source_has_next_action_owner {
            "INSERT INTO chat_plan_events_with_session_cascade
             (id, session_id, root_turn_id, revision, plan_json, explanation,
              waiting_reason, next_action_owner, change_reason, created_at)
             SELECT id, session_id, root_turn_id, revision, plan_json, explanation,
                    waiting_reason, next_action_owner, change_reason, created_at
             FROM chat_plan_events"
        } else if sessions_exist == 0 {
            "INSERT INTO chat_plan_events_with_session_cascade
             (id, session_id, root_turn_id, revision, plan_json, explanation,
              waiting_reason, next_action_owner, change_reason, created_at)
             SELECT id, session_id, root_turn_id, revision, plan_json, explanation,
                    waiting_reason, 'system', change_reason, created_at
             FROM chat_plan_events"
        } else if source_has_next_action_owner {
            "INSERT INTO chat_plan_events_with_session_cascade
             (id, session_id, root_turn_id, revision, plan_json, explanation,
              waiting_reason, next_action_owner, change_reason, created_at)
             SELECT event.id, event.session_id, event.root_turn_id, event.revision,
                    event.plan_json, event.explanation, event.waiting_reason,
                    event.next_action_owner, event.change_reason, event.created_at
             FROM chat_plan_events event
             WHERE EXISTS (
                 SELECT 1 FROM sessions session WHERE session.id = event.session_id
             )"
        } else {
            "INSERT INTO chat_plan_events_with_session_cascade
             (id, session_id, root_turn_id, revision, plan_json, explanation,
              waiting_reason, next_action_owner, change_reason, created_at)
             SELECT event.id, event.session_id, event.root_turn_id, event.revision,
                    event.plan_json, event.explanation, event.waiting_reason,
                    'system', event.change_reason, event.created_at
             FROM chat_plan_events event
             WHERE EXISTS (
                 SELECT 1 FROM sessions session WHERE session.id = event.session_id
             )"
        };
        sqlx::query(copy_sql).execute(&mut *migration).await?;
        sqlx::query("DROP TABLE chat_plan_events")
            .execute(&mut *migration)
            .await?;
        sqlx::query(
            "ALTER TABLE chat_plan_events_with_session_cascade
             RENAME TO chat_plan_events",
        )
        .execute(&mut *migration)
        .await?;
        migration.commit().await?;
    }
    // Keep this after the legacy no-FK rebuild. The rebuild uses explicit
    // column lists so it can preserve an intermediate database that already
    // has the owner column and can default an older database that does not.
    ensure_column(
        pool,
        "chat_plan_events",
        "next_action_owner",
        "TEXT NOT NULL DEFAULT 'system'",
    )
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_chat_plan_events_session_turn
         ON chat_plan_events(session_id, root_turn_id, revision DESC)",
    )
    .execute(pool)
    .await?;

    // P1 session execution governance: additive, bounded state beside the
    // append-only transcript. Old builds ignore these tables safely.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS chat_task_segments (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            ordinal INTEGER NOT NULL,
            title TEXT NOT NULL,
            status TEXT NOT NULL,
            goal_root_turn_id TEXT NOT NULL,
            previous_segment_id TEXT,
            checkpoint_json TEXT,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            UNIQUE(session_id, ordinal),
            UNIQUE(session_id, goal_root_turn_id),
            FOREIGN KEY(session_id) REFERENCES sessions(id) ON DELETE CASCADE
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS chat_turn_state (
            root_turn_id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            task_segment_id TEXT,
            revision INTEGER NOT NULL DEFAULT 1,
            phase TEXT NOT NULL,
            status TEXT NOT NULL,
            recovery_attempt INTEGER NOT NULL DEFAULT 0,
            current_step_id TEXT,
            next_step TEXT,
            recent_activity_kind TEXT,
            recent_activity_label TEXT,
            waiting_reason TEXT,
            started_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            completed_at INTEGER,
            terminal_reason TEXT,
            FOREIGN KEY(session_id) REFERENCES sessions(id) ON DELETE CASCADE,
            FOREIGN KEY(task_segment_id) REFERENCES chat_task_segments(id) ON DELETE SET NULL
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS task_attempts (
            id TEXT PRIMARY KEY,
            task_id TEXT NOT NULL,
            attempt_index INTEGER NOT NULL,
            sub_session_id TEXT,
            status TEXT NOT NULL,
            failure_code TEXT,
            started_at TEXT NOT NULL,
            completed_at TEXT,
            error TEXT,
            result TEXT,
            verification_results TEXT,
            UNIQUE(task_id, attempt_index),
            UNIQUE(sub_session_id),
            FOREIGN KEY(task_id) REFERENCES task_runs(id) ON DELETE CASCADE
        )",
    )
    .execute(pool)
    .await?;
    for statement in [
        "CREATE INDEX IF NOT EXISTS idx_chat_task_segments_session ON chat_task_segments(session_id, ordinal)",
        "CREATE INDEX IF NOT EXISTS idx_chat_turn_state_session ON chat_turn_state(session_id, updated_at DESC)",
        "CREATE INDEX IF NOT EXISTS idx_task_attempts_task ON task_attempts(task_id, attempt_index)",
    ] {
        sqlx::query(statement).execute(pool).await?;
    }
    ensure_column(pool, "chat_turn_state", "user_reprompt_driver", "TEXT").await?;

    // Unified business objectives are the cross-domain truth; turn/task/tool
    // tables above remain compatibility projections. This runs before orphan
    // recovery so startup never converts a recoverable objective into a user
    // terminal merely because a prior process died.
    crate::agent::objective::ensure_schema(pool).await?;
    crate::agent::execution_workspace::ensure_schema(pool)
        .await
        .map_err(|error| crate::errors::AppError::Other(error.to_string()))?;

    // ── task_runs has a verification_results JSON column referenced by
    //    the verification engine. Some older DBs and all fresh installs
    //    miss it.
    ensure_column(pool, "task_runs", "verification_results", "TEXT").await?;
    ensure_column(pool, "task_runs", "task_context_json", "TEXT").await?;

    // ── learning_events: post-task observations the AI surfaces for
    //    user approval. status: pending | accepted | rejected.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS learning_events (
            id           TEXT PRIMARY KEY,
            session_id   TEXT NOT NULL,
            cwd          TEXT NOT NULL,
            observation  TEXT NOT NULL,
            suggestion   TEXT NOT NULL,
            status       TEXT NOT NULL DEFAULT 'pending',
            created_at   TEXT NOT NULL,
            decided_at   TEXT
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_learning_events_cwd_status \
         ON learning_events(cwd, status)",
    )
    .execute(pool)
    .await?;
    // ── learning_events.kind: distinguishes free-form memory entries
    //    from structured preference proposals. Existing rows default to
    //    'memory' (their original semantics). For 'preference' rows,
    //    pref_key / pref_value carry the structured payload — the
    //    suggestion column still holds a human-readable rendering for UI.
    ensure_column(
        pool,
        "learning_events",
        "kind",
        "TEXT NOT NULL DEFAULT 'memory'",
    )
    .await?;
    ensure_column(pool, "learning_events", "pref_key", "TEXT").await?;
    ensure_column(pool, "learning_events", "pref_value", "TEXT").await?;
    // ── Self-evolution P1: cross-session mined insights carry an evidence
    //    count (how many sessions back the pattern) + the raw metrics.
    //    Per-session post-mortem rows leave support_count = 0.
    ensure_column(
        pool,
        "learning_events",
        "support_count",
        "INTEGER NOT NULL DEFAULT 0",
    )
    .await?;
    ensure_column(
        pool,
        "learning_events",
        "evidence_json",
        "TEXT NOT NULL DEFAULT '{}'",
    )
    .await?;
    // Evolution workbench: keep learning_events as the backward-compatible
    // candidate source of truth and attach newly mined candidates to the job
    // that produced them. Legacy rows intentionally remain NULL.
    ensure_column(pool, "learning_events", "job_id", "TEXT").await?;

    // A deliberately small local job ledger. It records real analysis and
    // review/materialization executions without introducing a workflow engine.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS evolution_jobs (
            id                  TEXT PRIMARY KEY,
            cwd                 TEXT NOT NULL,
            trigger             TEXT NOT NULL,
            candidate_id        TEXT,
            status              TEXT NOT NULL,
            idempotency_key     TEXT,
            input_session_count INTEGER NOT NULL DEFAULT 0,
            input_trace_count   INTEGER NOT NULL DEFAULT 0,
            candidate_count     INTEGER NOT NULL DEFAULT 0,
            started_at          TEXT NOT NULL,
            completed_at        TEXT,
            error               TEXT,
            owner_pid           INTEGER,
            owner_start_token   TEXT
        )",
    )
    .execute(pool)
    .await?;
    ensure_column(pool, "evolution_jobs", "owner_pid", "INTEGER").await?;
    ensure_column(pool, "evolution_jobs", "owner_start_token", "TEXT").await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_evolution_jobs_cwd_started \
         ON evolution_jobs(cwd, started_at DESC)",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_evolution_jobs_candidate_started \
         ON evolution_jobs(candidate_id, started_at DESC)",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_evolution_jobs_idempotency \
         ON evolution_jobs(idempotency_key) WHERE idempotency_key IS NOT NULL",
    )
    .execute(pool)
    .await?;

    // Append-only structured nodes. detail_json is constrained by command code
    // to redacted aggregate metadata; raw prompts, reasoning and traces do not
    // belong in this table.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS evolution_job_events (
            id           TEXT PRIMARY KEY,
            cwd          TEXT NOT NULL,
            job_id       TEXT NOT NULL,
            candidate_id TEXT,
            stage        TEXT NOT NULL,
            status       TEXT NOT NULL,
            title        TEXT NOT NULL,
            detail_json  TEXT NOT NULL DEFAULT '{}',
            created_at   TEXT NOT NULL
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_evolution_job_events_cwd_job_created \
         ON evolution_job_events(cwd, job_id, created_at)",
    )
    .execute(pool)
    .await?;

    // Evolution Phase 4 keeps approval, evaluation and activation separate
    // from legacy learning_events.status. Existing accepted rows stay exactly
    // as they are and never receive fabricated Eval/activation records.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS improvement_candidates (
            id                       TEXT PRIMARY KEY,
            cwd                      TEXT NOT NULL,
            kind                     TEXT NOT NULL,
            source_learning_event_id TEXT UNIQUE,
            current_revision         INTEGER NOT NULL,
            current_state            TEXT NOT NULL,
            state_version            INTEGER NOT NULL DEFAULT 1,
            created_at               TEXT NOT NULL,
            updated_at               TEXT NOT NULL
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_improvement_candidates_cwd_updated
         ON improvement_candidates(cwd, updated_at DESC)",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS candidate_revisions (
            candidate_id TEXT NOT NULL,
            revision     INTEGER NOT NULL,
            payload_json TEXT NOT NULL,
            payload_hash TEXT NOT NULL,
            evidence_json TEXT NOT NULL DEFAULT '{}',
            risk_class   TEXT NOT NULL DEFAULT 'low',
            created_at   TEXT NOT NULL,
            PRIMARY KEY (candidate_id, revision)
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS candidate_reviews (
            id            TEXT PRIMARY KEY,
            candidate_id  TEXT NOT NULL,
            revision      INTEGER NOT NULL,
            decision      TEXT NOT NULL,
            actor         TEXT NOT NULL,
            auto_activate INTEGER NOT NULL DEFAULT 0,
            reason        TEXT,
            created_at    TEXT NOT NULL
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_candidate_reviews_candidate_created
         ON candidate_reviews(candidate_id, revision, created_at DESC)",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS evolution_eval_runs (
            id                 TEXT PRIMARY KEY,
            job_id             TEXT NOT NULL,
            cwd                TEXT NOT NULL,
            candidate_id       TEXT NOT NULL,
            revision           INTEGER NOT NULL,
            status             TEXT NOT NULL,
            manifest_hash      TEXT NOT NULL,
            runner_version     TEXT NOT NULL,
            baseline_hash      TEXT NOT NULL,
            treatment_hash     TEXT NOT NULL,
            target_fingerprint TEXT NOT NULL,
            required_count     INTEGER NOT NULL DEFAULT 0,
            passed_count       INTEGER NOT NULL DEFAULT 0,
            failed_count       INTEGER NOT NULL DEFAULT 0,
            idempotency_key    TEXT NOT NULL UNIQUE,
            owner_pid          INTEGER,
            owner_start_token  TEXT,
            started_at         TEXT NOT NULL,
            completed_at       TEXT,
            error              TEXT
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_evolution_eval_runs_cwd_started
         ON evolution_eval_runs(cwd, started_at DESC)",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_evolution_eval_running_candidate
         ON evolution_eval_runs(candidate_id, revision) WHERE status='running'",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS evolution_eval_case_results (
            id            TEXT PRIMARY KEY,
            run_id        TEXT NOT NULL,
            case_id       TEXT NOT NULL,
            title         TEXT NOT NULL,
            status        TEXT NOT NULL,
            hard_gate     INTEGER NOT NULL DEFAULT 1,
            detail_json   TEXT NOT NULL DEFAULT '{}',
            created_at    TEXT NOT NULL,
            UNIQUE (run_id, case_id)
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS evolution_activation_receipts (
            id              TEXT PRIMARY KEY,
            job_id          TEXT NOT NULL,
            cwd             TEXT NOT NULL,
            candidate_id    TEXT NOT NULL,
            revision        INTEGER NOT NULL,
            eval_run_id     TEXT NOT NULL,
            target_kind     TEXT NOT NULL,
            target_key      TEXT,
            status          TEXT NOT NULL,
            payload_hash    TEXT NOT NULL,
            before_hash     TEXT NOT NULL,
            after_hash      TEXT NOT NULL,
            before_json     TEXT NOT NULL DEFAULT '{}',
            idempotency_key TEXT NOT NULL UNIQUE,
            activated_at    TEXT,
            rolled_back_at  TEXT,
            error           TEXT
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_evolution_activation_cwd_activated
         ON evolution_activation_receipts(cwd, activated_at DESC)",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS evolution_active_memory (
            candidate_id  TEXT PRIMARY KEY,
            cwd           TEXT NOT NULL,
            revision      INTEGER NOT NULL,
            activation_id TEXT NOT NULL UNIQUE,
            content       TEXT NOT NULL,
            content_hash  TEXT NOT NULL,
            active        INTEGER NOT NULL DEFAULT 1,
            activated_at  TEXT NOT NULL,
            rolled_back_at TEXT
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_evolution_active_memory_cwd_active
         ON evolution_active_memory(cwd, active, activated_at DESC)",
    )
    .execute(pool)
    .await?;

    // Jobs execute in-process today. PID plus process-start token is the owner
    // identity: the token prevents PID reuse from making an interrupted job
    // look live. Another CodeFactory process may share this SQLite database.
    let running_jobs: Vec<(String, String, Option<String>, Option<i64>, Option<String>)> =
        sqlx::query_as(
            "SELECT id, cwd, candidate_id, owner_pid, owner_start_token FROM evolution_jobs
         WHERE status IN ('queued', 'running')",
        )
        .fetch_all(pool)
        .await?;
    let interrupted_jobs: Vec<_> = running_jobs
        .into_iter()
        .filter(|(_, _, _, owner_pid, owner_start_token)| {
            match owner_pid.and_then(|pid| u32::try_from(pid).ok()) {
                Some(pid) => !process_identity_is_live(pid, owner_start_token.as_deref()),
                None => true,
            }
        })
        .collect();
    let interrupted_at = Utc::now().to_rfc3339();
    let mut recovery = pool.begin().await?;
    for (job_id, cwd, candidate_id, _, _) in interrupted_jobs {
        sqlx::query(
            "INSERT INTO evolution_job_events
             (id, cwd, job_id, candidate_id, stage, status, title, detail_json, created_at)
             VALUES (?, ?, ?, ?, 'job', 'failed', '应用重启，作业未完成',
                     '{\"schema_version\":1,\"reason\":\"process_restart\"}', ?)",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(&cwd)
        .bind(&job_id)
        .bind(candidate_id)
        .bind(&interrupted_at)
        .execute(&mut *recovery)
        .await?;
        sqlx::query(
            "UPDATE evolution_jobs
             SET status='failed', completed_at=?, error='应用在作业完成前中断；作业记录与失败证据已保留，后续恢复由系统接管'
             WHERE id=? AND status IN ('queued', 'running')",
        )
        .bind(&interrupted_at)
        .bind(&job_id)
        .execute(&mut *recovery)
        .await?;
    }
    recovery.commit().await?;
    // Only one accept/reject command may own a candidate at a time, including
    // across two desktop processes sharing the same local SQLite database.
    // Recovery runs first so stale owners from a previous process do not block
    // creation of the partial unique index.
    sqlx::query(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_evolution_jobs_candidate_running \
         ON evolution_jobs(candidate_id) \
         WHERE candidate_id IS NOT NULL AND status = 'running'",
    )
    .execute(pool)
    .await?;
    // A project may have one active local analysis at a time. This prevents
    // two app processes from mining the same evolving scope concurrently;
    // it is not a claim of analysis-window idempotency.
    sqlx::query(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_evolution_jobs_scope_analysis_running \
         ON evolution_jobs(cwd) \
         WHERE trigger = 'cross_session' AND status = 'running'",
    )
    .execute(pool)
    .await?;

    // 'project' (default) for full software-factory sessions, 'quick' for
    // ephemeral one-off chats launched from the home page's Quick Task entry.
    // List-sessions excludes 'quick' from the Recent Projects card.
    ensure_column(pool, "sessions", "kind", "TEXT NOT NULL DEFAULT 'project'").await?;
    // Titles that predate automatic semantic naming are stable legacy titles,
    // never overwriteable placeholders. New sessions explicitly opt into the
    // placeholder lifecycle at their INSERT sites.
    ensure_column(
        pool,
        "sessions",
        "title_source",
        "TEXT NOT NULL DEFAULT 'legacy'",
    )
    .await?;
    if table_exists(pool, "sessions").await? {
        sqlx::query(
            "UPDATE sessions SET title_source = 'legacy'
             WHERE title_source IS NULL OR title_source = ''",
        )
        .execute(pool)
        .await?;
    }
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS session_title_jobs (
            session_id TEXT PRIMARY KEY,
            lease_id TEXT NOT NULL,
            started_at INTEGER NOT NULL
         )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS session_title_attempts (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            endpoint TEXT NOT NULL,
            model TEXT NOT NULL,
            status TEXT NOT NULL,
            failure_code TEXT,
            duration_ms INTEGER NOT NULL,
            created_at INTEGER NOT NULL
         )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_session_title_attempts_session_created
         ON session_title_attempts(session_id, created_at DESC)",
    )
    .execute(pool)
    .await?;
    // Per-session reasoning effort override (NULL → use the global default).
    ensure_column(pool, "sessions", "reasoning_effort", "TEXT").await?;
    // Per-session delivery authorization (0/1). Survives app restarts so a
    // user who said "提交上线" is not asked to re-confirm after relaunching.
    ensure_column(
        pool,
        "sessions",
        "delivery_authorized",
        "INTEGER NOT NULL DEFAULT 0",
    )
    .await?;
    ensure_column(pool, "sessions", "release_urgency", "TEXT NOT NULL DEFAULT 'default'").await?;
    ensure_column(pool, "sessions", "delivery_ceiling", "TEXT").await?;
    // Per-session permission preset. Existing sessions get standard so old
    // global allow/ask/deny details no longer leak into the primary UX.
    ensure_column(
        pool,
        "sessions",
        "permission_mode",
        "TEXT NOT NULL DEFAULT 'standard'",
    )
    .await?;
    if table_exists(pool, "sessions").await? {
        sqlx::query(
            "UPDATE sessions SET permission_mode = 'standard'
             WHERE permission_mode IS NULL OR permission_mode NOT IN ('safe','standard','trusted')",
        )
        .execute(pool)
        .await?;
    }
    // Model runtime ownership moved from global Settings to the session.
    // Existing rows stay fixed and unresolved rather than silently crossing
    // providers after upgrade.
    ensure_column(pool, "sessions", "endpoint_id", "TEXT").await?;
    ensure_column(
        pool,
        "sessions",
        "model_policy",
        "TEXT NOT NULL DEFAULT 'fixed'",
    )
    .await?;
    if table_exists(pool, "sessions").await? {
        sqlx::query(
            "UPDATE sessions SET model_policy = 'fixed'
             WHERE model_policy IS NULL OR model_policy NOT IN ('fixed','prefer','auto')",
        )
        .execute(pool)
        .await?;
    }

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS model_route_attempts (
            id                  TEXT PRIMARY KEY,
            root_turn_id        TEXT NOT NULL,
            session_id          TEXT NOT NULL,
            endpoint            TEXT NOT NULL,
            model               TEXT NOT NULL,
            policy              TEXT NOT NULL,
            status              TEXT NOT NULL,
            failure_code        TEXT,
            output_started      INTEGER NOT NULL DEFAULT 0,
            side_effect_started INTEGER NOT NULL DEFAULT 0,
            created_at          TEXT NOT NULL,
            completed_at        TEXT
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_model_route_attempts_turn
         ON model_route_attempts(session_id, root_turn_id, created_at)",
    )
    .execute(pool)
    .await?;
    // M210/R3：`PROVIDER_FATAL` 要留下服务方状态码与脱敏摘要。只加列，旧库照常可读。
    ensure_column(pool, "model_route_attempts", "provider_status", "INTEGER").await?;
    ensure_column(pool, "model_route_attempts", "failure_summary", "TEXT").await?;
    // M210/R1：模型可用性等待是一等持久事实（有自己的恢复时间与重试计数）。
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS model_availability_waits (
            session_id   TEXT PRIMARY KEY,
            reason       TEXT NOT NULL,
            resume_at_ms INTEGER,
            attempts     INTEGER NOT NULL DEFAULT 0,
            updated_at   INTEGER NOT NULL
        )",
    )
    .execute(pool)
    .await?;

    // task_runs.acceptance_criteria_json: JSON Vec<String> set by the
    // decompose commands at task creation time. The autonomous subagent
    // reads it, must verify each criterion, and the scheduler post-task
    // hook respawns the agent if any criterion isn't evidenced in the
    // result. NULL on legacy rows = no-criteria back-compat.
    ensure_column(pool, "task_runs", "acceptance_criteria_json", "TEXT").await?;

    // task_runs spec link: which spec this task was decomposed from, so the
    // workspace task tree can show "来自规范《X》" and close the spec→task loop.
    ensure_column(pool, "task_runs", "spec_req_id", "TEXT").await?;
    ensure_column(pool, "task_runs", "spec_title", "TEXT").await?;

    // ── user_preferences: structured key→value the AI reads at
    //    decomposition / execution time. Scoped per cwd so different
    //    projects can have different defaults. `source` is one of:
    //      'user'    — manually set in the Profile UI
    //      'ai'      — proposed by post-mortem, user accepted
    //      'default' — seeded by the app on first run
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS user_preferences (
            cwd         TEXT NOT NULL,
            key         TEXT NOT NULL,
            value       TEXT NOT NULL,
            source      TEXT NOT NULL DEFAULT 'user',
            updated_at  TEXT NOT NULL,
            PRIMARY KEY (cwd, key)
        )",
    )
    .execute(pool)
    .await?;
    ensure_column(pool, "user_preferences", "activation_id", "TEXT").await?;

    // ── task_journal: durable last-known-good record of a completed task's
    //    dispatch, kept SEPARATE from live task_runs state. task_runs.result is
    //    NULLed by retry_failed_tasks + resume invalidation to re-run a row, so
    //    it cannot be the durable cache; task_journal.result_json is. Keyed by
    //    task_id (the task's stable position in the session tree). Powers the
    //    content-addressed resume journal: a completed task is replayed from
    //    cache only if its recomputed dispatch_key still matches AND its output
    //    is still materialized on disk.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS task_journal (
            task_id             TEXT PRIMARY KEY,
            session_id          TEXT NOT NULL,
            hash_version        INTEGER NOT NULL DEFAULT 1,
            local_digest        TEXT NOT NULL,
            dispatch_key        TEXT NOT NULL,
            dep_keys_json       TEXT NOT NULL DEFAULT '[]',
            resolved_model      TEXT NOT NULL,
            resolved_tools_json TEXT NOT NULL DEFAULT '[]',
            isolation_mode      TEXT NOT NULL,
            state               TEXT NOT NULL,
            merge_applied       INTEGER NOT NULL DEFAULT 0,
            materialization     TEXT NOT NULL,
            checkpoint_id       TEXT,
            base_sha            TEXT,
            patch_path          TEXT,
            repo_root           TEXT,
            result_json         TEXT,
            completed_at        TEXT NOT NULL,
            updated_at          TEXT NOT NULL
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_task_journal_session ON task_journal(session_id)")
        .execute(pool)
        .await?;
    // 会话级审计事件。权限模式一类的"用户动作"必须留下可查的痕迹:界面被关掉、
    // 进程重启之后,仍然要能回答"这个会话什么时候被从安全切成信任"。
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS session_audit_events (
            id          TEXT PRIMARY KEY,
            session_id  TEXT NOT NULL,
            kind        TEXT NOT NULL,
            actor       TEXT NOT NULL,
            detail_json TEXT NOT NULL DEFAULT '{}',
            created_at  INTEGER NOT NULL
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_session_audit_events_session
            ON session_audit_events(session_id, created_at)",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_task_journal_checkpoint ON task_journal(checkpoint_id)",
    )
    .execute(pool)
    .await?;

    // Owner identity on task_runs, mirroring evolution_jobs: PID + process-start
    // token so a crash-orphaned 'running' row can be distinguished from one a
    // live sibling process still owns. Default NULL — TaskRun's SELECT * FromRow
    // is untouched; these are read by targeted tuple queries in journal.rs.
    ensure_column(pool, "task_runs", "owner_pid", "INTEGER").await?;
    ensure_column(pool, "task_runs", "owner_start_token", "TEXT").await?;

    // GAP 1 boot recovery: turn every crash-orphaned 'running' task (dead owner)
    // into 'completed' (worktree merge that already applied) or 'pending', before
    // any scheduler runs. Session-agnostic; mirrors the evolution_jobs recovery
    // above. Best-effort: a recovery hiccup must never block app startup.
    if !startup {
        if let Err(e) = crate::agent::journal::recover_orphaned_tasks(
            pool, crate::agent::journal::OrphanScope::All,
        ).await {
            tracing::warn!("task orphan recovery at boot failed (non-fatal): {e}");
        }
    }

    // Delivery recovery has its own durable identity and lease model. Schema
    // setup is idempotent because historical databases may have already used
    // migration version 4 for an older, now-consolidated migration.
    crate::agent::delivery_run::ensure_schema(pool).await?;
    ensure_delivery_epochs(pool, startup).await?;

    // Existing rows all carry a frozen activity time; pull them up to their
    // newest message so the sidebar's order is right on first launch after the
    // upgrade. Best-effort: a stale session list must never block startup.
    match backfill_session_activity_time(pool).await {
        Ok(0) => {}
        Ok(rows) => tracing::info!("backfilled session activity time for {rows} session(s)"),
        Err(e) => tracing::warn!("session activity backfill failed (non-fatal): {e}"),
    }

    Ok(())
}

/// Pull each session's activity time up to its newest message.
///
/// Until this shipped, nothing advanced `sessions.updated_at` when messages
/// were written — only changing the model or naming the session did, and the
/// name is generated once at the start. Every existing row therefore carries a
/// timestamp frozen near creation, which the sidebar shows as the session's
/// time and sorts by. Without this backfill the fix would be invisible on
/// existing data: old busy sessions would keep sorting below idle ones forever.
///
/// **Only ever moves forward.** A rename can legitimately set `updated_at`
/// later than the last message, and dragging that backwards would be a second
/// bug. Moving forward only also makes this idempotent: after the first pass
/// the WHERE clause matches nothing, so it stays a cheap no-op on every boot
/// instead of needing a one-shot migration slot.
pub(crate) async fn backfill_session_activity_time(
    pool: &SqlitePool,
) -> crate::errors::Result<u64> {
    let result = sqlx::query(
        "UPDATE sessions
         SET updated_at = (
             SELECT MAX(m.created_at) FROM messages m WHERE m.session_id = sessions.id
         )
         WHERE EXISTS (SELECT 1 FROM messages m WHERE m.session_id = sessions.id)
           AND updated_at < (
             SELECT MAX(m.created_at) FROM messages m WHERE m.session_id = sessions.id
           )",
    )
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

/// M185: repair MEM-A even when the migration ledger has historical checksums.
async fn ensure_message_sequence_schema(pool: &SqlitePool) -> crate::errors::Result<()> {
    let columns: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info('messages')")
        .fetch_all(pool).await?;
    // Partial-table fixtures are supported by ensure_schema; connect validates
    // the complete production shape before exposing a usable pool.
    if !columns.iter().any(|name| name == "session_id") {
        return Ok(());
    }
    ensure_column(pool, "messages", "seq", "INTEGER").await?;
    ensure_column(pool, "messages", "revision", "INTEGER NOT NULL DEFAULT 1").await?;
    let mut tx = pool.begin().await?;
    sqlx::query(
        "WITH missing AS (
            SELECT id, COALESCE((SELECT MAX(existing.seq) FROM messages existing
                WHERE existing.session_id = m.session_id), 0)
                + ROW_NUMBER() OVER (PARTITION BY session_id ORDER BY created_at, rowid) AS assigned
            FROM messages m WHERE seq IS NULL
         ) UPDATE messages SET seq=(SELECT assigned FROM missing WHERE missing.id=messages.id)
         WHERE seq IS NULL",
    ).execute(&mut *tx).await?;
    // Keep trigger/table definitions identical to the canonical migration,
    // without replaying its non-idempotent ALTERs or renumbering existing rows.
    let migration = include_str!("../../migrations/0025_message_sequence.sql");
    let objects = migration.split_once("CREATE INDEX IF NOT EXISTS messages_session_seq")
        .expect("MEM-A migration contains its sequence index").1;
    let objects = format!("CREATE INDEX IF NOT EXISTS messages_session_seq{objects}");
    sqlx::Executor::execute(&mut *tx, objects.as_str()).await?;
    tx.commit().await?;
    Ok(())
}

async fn ensure_column(
    pool: &SqlitePool,
    table: &str,
    column: &str,
    col_type: &str,
) -> crate::errors::Result<()> {
    let rows = sqlx::query(&format!("PRAGMA table_info({table})"))
        .fetch_all(pool)
        .await?;
    // PRAGMA returns 0 rows when the table doesn't exist. Don't try to
    // ALTER a missing table — it would error. In production the table is
    // created by the migration before ensure_schema runs; in tests the
    // fixture may only create a subset of tables.
    if rows.is_empty() {
        return Ok(());
    }
    let exists = rows.iter().any(|r| {
        r.try_get::<String, _>("name")
            .map(|n| n == column)
            .unwrap_or(false)
    });
    if !exists {
        tracing::info!("schema sync: adding column {table}.{column} {col_type}");
        sqlx::query(&format!(
            "ALTER TABLE {table} ADD COLUMN {column} {col_type}"
        ))
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// Close `pool` and make SQLite release *every* file the database owns —
/// including the `-wal` and `-shm` sidecars — so the containing directory can
/// be deleted immediately afterwards.
///
/// [`connect`] does not set a journal mode, so sqlx's default applies and every
/// database is opened in WAL mode. WAL creates two sidecars next to the `.db`
/// file, and the `-shm` one is *memory-mapped*. SQLite only checkpoints and
/// unlinks those sidecars when the **last** connection closes, and only if that
/// connection can take an exclusive lock — with a multi-connection pool the
/// closes race and the unlink is skipped. Measured on a 5-connection pool:
/// roughly two thirds of plain `pool.close()` calls leave `-wal`/`-shm` on disk.
///
/// That is invisible on Unix, where an unlinked-but-mapped file just goes away.
/// On Windows a file with a live section object cannot be deleted until the
/// kernel tears the mapping down, and that teardown is asynchronous with handle
/// close — so `remove_dir_all` fails with `ERROR_SHARING_VIOLATION` (os error
/// 32) even though no process visibly holds the file.
///
/// Reopening the database alone with `journal_mode = DELETE` forces that
/// checkpoint-and-unlink to actually happen.
///
/// The retry is load-bearing, and it was learned from Windows CI rather than
/// from local runs: a single-shot version of this function still left the
/// sidecars behind in **3 of 20 Windows attempts** while being perfect locally.
/// `pool.close()` returning does not guarantee Windows has finished releasing
/// the old handles, so the exclusive access this needs can lose a race. Both
/// macOS measurements — plain reopen and DELETE-mode reopen — cleared the
/// sidecars 100% of the time, which is exactly why the local signal was useless
/// here and the loop condition is the *filesystem*, not an error code: it keeps
/// retrying until the sidecars are actually gone, whatever the reason was.
///
/// Setting the journal mode through [`SqliteConnectOptions`] rather than as a
/// follow-up `PRAGMA` is a smaller point: it folds a failed mode switch into the
/// connect error, so it is retried rather than swallowed.
///
/// Callers that are about to delete the database's directory should use this
/// instead of a bare `pool.close()`. Everything here is best-effort: the
/// database is being torn down regardless, so failures are logged, not raised.
pub async fn close_and_release_files(pool: SqlitePool) {
    /// Long enough to outlast a contended handoff, short enough that a database
    /// genuinely still in use does not stall a teardown for long.
    const BUDGET: std::time::Duration = std::time::Duration::from_secs(5);
    const FIRST_BACKOFF: std::time::Duration = std::time::Duration::from_millis(20);
    const MAX_BACKOFF: std::time::Duration = std::time::Duration::from_millis(400);

    let filename = pool.connect_options().get_filename().to_path_buf();
    pool.close().await;
    drop(pool);

    // An in-memory database owns no files to release.
    if filename.as_os_str() == ":memory:" {
        return;
    }

    let wal = sidecar_path(&filename, "-wal");
    let shm = sidecar_path(&filename, "-shm");
    let settled = |wal: &std::path::Path, shm: &std::path::Path| !wal.exists() && !shm.exists();

    let deadline = std::time::Instant::now() + BUDGET;
    let mut backoff = FIRST_BACKOFF;
    // Assigned by every branch that reaches the deadline warning below; the
    // early returns leave the loop before it is ever read.
    let mut last_error: Option<String>;

    loop {
        // A database the caller already deleted, or one whose sidecars are
        // already gone, needs nothing further.
        if !filename.exists() || settled(&wal, &shm) {
            return;
        }

        // `create_if_missing(false)` keeps this from resurrecting a database a
        // caller has already deleted.
        match SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&filename)
                    .create_if_missing(false)
                    .journal_mode(SqliteJournalMode::Delete),
            )
            .await
        {
            Ok(solo) => {
                solo.close().await;
                if settled(&wal, &shm) {
                    return;
                }
                last_error = Some("sidecars survived a successful DELETE-mode open".into());
            }
            Err(error) => last_error = Some(error.to_string()),
        }

        if std::time::Instant::now() + backoff >= deadline {
            tracing::warn!(
                "could not release the WAL sidecars of {} within {:?}: {}",
                filename.display(),
                BUDGET,
                last_error.as_deref().unwrap_or("unknown"),
            );
            return;
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

/// `foo.db` + `-wal` → `foo.db-wal`, matching how SQLite names its sidecars.
/// Deliberately appends to the whole filename rather than replacing an
/// extension, which would produce `foo-wal` and silently check the wrong path.
fn sidecar_path(db: &std::path::Path, suffix: &str) -> std::path::PathBuf {
    let mut name = db.as_os_str().to_os_string();
    name.push(suffix);
    std::path::PathBuf::from(name)
}

#[cfg(test)]
mod delivery_epoch_tests {
    use super::*;
    #[tokio::test]
    async fn delivery_epoch_partial_schema_does_not_relax_startup() {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::query("CREATE TABLE messages (id TEXT)")
            .execute(&db)
            .await
            .unwrap();
        ensure_schema(&db).await.unwrap();
        sqlx::query("SELECT observation_auth_epoch FROM delivery_runs LIMIT 0")
            .execute(&db)
            .await
            .unwrap();
        assert!(!table_exists(&db, "sessions").await.unwrap());
        let error = ensure_schema_inner(&db, true).await.unwrap_err();
        assert!(error.to_string().contains("sessions"), "{error}");
    }

    #[tokio::test]
    async fn delivery_epoch_file_roundtrip() {
        use sqlx::sqlite::SqlitePoolOptions;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("upgrade.sqlite");
        let uri = format!("sqlite://{}?mode=rwc", path.display());
        let prior = SqlitePoolOptions::new()
            .max_connections(1)
            .connect(&uri)
            .await
            .unwrap();
        let mut old = sqlx::migrate!("./migrations");
        old.migrations.to_mut().retain(|m| m.version < 31);
        old.run(&prior).await.unwrap();
        assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM pragma_table_info('sessions') WHERE name='delivery_auth_epoch'").fetch_one(&prior).await.unwrap(),0);
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at) VALUES ('old','test','/synthetic','model',1,1)").execute(&prior).await.unwrap();
        prior.close().await;
        let first = connect_startup(&uri).await.unwrap();
        let epoch = "SELECT delivery_auth_epoch FROM sessions WHERE id='old'";
        assert_eq!(
            sqlx::query_scalar::<_, i64>(epoch)
                .fetch_one(&first)
                .await
                .unwrap(),
            0
        );
        sqlx::query("UPDATE sessions SET delivery_authorized=1 WHERE id='old'")
            .execute(&first)
            .await
            .unwrap();
        let grant = sqlx::query_scalar::<_, i64>(epoch)
            .fetch_one(&first)
            .await
            .unwrap();
        sqlx::query("INSERT INTO delivery_runs(id,session_id,run_kind,requested_ceiling,reached_ceiling,stage,status,last_observed_at,last_progress_at,app_version,app_build,process_instance,created_at,updated_at,observation_auth_epoch) VALUES ('prior','old','thin_pr_read_only','through_merge','pr_open','pr_open','waiting',1,1,'old','old','old',1,1,?)").bind(grant).execute(&first).await.unwrap();
        sqlx::query("INSERT INTO wakeup_schedules(id,session_id,prompt,source,next_at,status,created_at) VALUES ('pending','old','reminder','user_requested',5,'pending',1)")
        .execute(&first).await.unwrap();
        first.close().await;
        let rollback = SqlitePoolOptions::new()
            .max_connections(1)
            .connect(&uri)
            .await
            .unwrap();
        // VersionMissing would send a downgraded client through the M326
        // fallback, which retires schedules created after the original upgrade.
        old.run(&rollback)
            .await
            .expect("old migrator must recognize the upgraded store");
        sqlx::raw_sql("UPDATE sessions SET delivery_authorized=0 WHERE id='old'; UPDATE sessions SET delivery_authorized=1 WHERE id='old';").execute(&rollback).await.unwrap();
        rollback.close().await;
        let upgraded = connect_startup(&uri).await.unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, String>(
                "SELECT status FROM wakeup_schedules WHERE id='pending'"
            )
            .fetch_one(&upgraded)
            .await
            .unwrap(),
            "pending"
        );
        assert!(
            sqlx::query_scalar::<_, i64>(epoch)
                .fetch_one(&upgraded)
                .await
                .unwrap()
                > grant
        );
        assert_eq!(sqlx::query_scalar::<_,i64>("SELECT COUNT(*) FROM delivery_runs r JOIN sessions s ON s.id=r.session_id WHERE r.observation_auth_epoch=s.delivery_auth_epoch").fetch_one(&upgraded).await.unwrap(),0);
        let read_epoch = || sqlx::query_scalar::<_, i64>(epoch).fetch_one(&upgraded);
        let mut last = read_epoch().await.unwrap();
        for reason in ["stop", "stop again"] {
            crate::agent::stop_fence::record_stop(&upgraded, "old", reason, Some(42))
                .await
                .unwrap();
            let next = read_epoch().await.unwrap();
            assert!(next > last);
            last = next;
        }
        assert!(crate::agent::stop_fence::resume_delivery(&upgraded, "old")
            .await
            .unwrap());
        let resumed = read_epoch().await.unwrap();
        assert!(resumed > last);
        upgraded.close().await;
        let reopened = connect_startup(&uri).await.unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>(epoch)
                .fetch_one(&reopened)
                .await
                .unwrap(),
            resumed
        );
        assert!(crate::agent::stop_fence::stop_fence(&reopened, "old")
            .await
            .unwrap()
            .is_none());
        reopened.close().await;
    }

    #[tokio::test]
    async fn delivery_epoch_upgrade_downgrade() {
        let db = connect("sqlite::memory:").await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at) VALUES ('prior','synthetic','/synthetic','model',1,1)").execute(&db).await.unwrap();
        sqlx::query("UPDATE sessions SET delivery_authorized=1 WHERE id='prior'")
            .execute(&db)
            .await
            .unwrap();
        let epoch = "SELECT delivery_auth_epoch FROM sessions WHERE id='prior'";
        let grant = sqlx::query_scalar::<_, i64>(epoch)
            .fetch_one(&db)
            .await
            .unwrap();
        // Older clients update the original columns only, including redundant grants.
        sqlx::query("UPDATE sessions SET delivery_authorized=1 WHERE id='prior'")
            .execute(&db)
            .await
            .unwrap();
        assert!(
            sqlx::query_scalar::<_, i64>(epoch)
                .fetch_one(&db)
                .await
                .unwrap()
                > grant
        );
        ensure_schema(&db).await.unwrap();
        let _: crate::storage::Session = sqlx::query_as("SELECT * FROM sessions WHERE id='prior'")
            .fetch_one(&db)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn delivery_epoch_legacy_and_fault() {
        let db = connect("sqlite::memory:").await.unwrap();
        let mut c = db.acquire().await.unwrap();
        let epoch = "SELECT delivery_auth_epoch FROM sessions WHERE id='legacy'";
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at) VALUES ('legacy','synthetic','/synthetic','model',1,1)").execute(&mut *c).await.unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>(epoch)
                .fetch_one(&mut *c)
                .await
                .unwrap(),
            0
        );
        sqlx::query("CREATE TEMP TRIGGER deny_run BEFORE UPDATE ON delivery_runs BEGIN SELECT RAISE(ABORT,'offline'); END").execute(&mut *c).await.unwrap();
        for action in ["UPDATE sessions SET delivery_authorized=1", "UPDATE sessions SET delivery_authorized=0", "UPDATE sessions SET delivery_authorized=1", "INSERT INTO delivery_stop_fences(session_id,reason,stopped_at_ms) VALUES ('legacy','stop',1)"] {
        let old = sqlx::query_scalar::<_,i64>(epoch).fetch_one(&mut *c).await.unwrap();
        sqlx::query(action).execute(&mut *c).await.unwrap();
        assert!(sqlx::query_scalar::<_,i64>(epoch).fetch_one(&mut *c).await.unwrap()>old);
    }
        let old = sqlx::query_scalar::<_, i64>(epoch)
            .fetch_one(&mut *c)
            .await
            .unwrap();
        sqlx::query("CREATE TEMP TRIGGER deny_epoch BEFORE UPDATE OF delivery_auth_epoch ON sessions BEGIN SELECT RAISE(ABORT,'epoch fault'); END").execute(&mut *c).await.unwrap();
        assert!(sqlx::query("UPDATE sessions SET delivery_authorized=0")
            .execute(&mut *c)
            .await
            .is_err());
        assert_eq!(
            sqlx::query_as::<_, (i64, i64)>(
                "SELECT delivery_authorized,delivery_auth_epoch FROM sessions WHERE id='legacy'"
            )
            .fetch_one(&mut *c)
            .await
            .unwrap(),
            (1, old)
        );
    }

    #[tokio::test]
    async fn delivery_epoch_fences_policy_roundtrips_only_for_owner() {
        let db = connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode)
        VALUES ('owner','synthetic','/synthetic','model',1,1,'thin'),('peer','synthetic','/synthetic','model',1,1,'legacy');
        UPDATE sessions SET delivery_authorized=1;").execute(&db).await.unwrap();
        let read = "SELECT delivery_auth_epoch FROM sessions WHERE id='owner'";
        let grant = sqlx::query_scalar::<_, i64>(read)
            .fetch_one(&db)
            .await
            .unwrap();
        assert!(grant > 0);
        sqlx::raw_sql(
            "UPDATE sessions SET title='renamed',delivery_mode='thin' WHERE id='owner';
                   UPDATE sessions SET delivery_authorized=0 WHERE id='peer';",
        )
        .execute(&db)
        .await
        .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>(read)
                .fetch_one(&db)
                .await
                .unwrap(),
            grant
        );
        let mut last = grant;
        for change in [
            "UPDATE sessions SET delivery_mode='legacy' WHERE id='owner'",
            "UPDATE sessions SET delivery_mode='thin' WHERE id='owner'",
            "UPDATE sessions SET release_urgency='hold' WHERE id='owner'",
            "UPDATE sessions SET release_urgency='default' WHERE id='owner'",
            "UPDATE sessions SET delivery_ceiling='pr_only' WHERE id='owner'",
            "UPDATE sessions SET delivery_ceiling=NULL WHERE id='owner'",
        ] {
            sqlx::query(change).execute(&db).await.unwrap();
            let epoch = sqlx::query_scalar::<_, i64>(read)
                .fetch_one(&db)
                .await
                .unwrap();
            assert!(epoch > last, "stale grant survived {change}");
            last = epoch;
        }
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT delivery_authorized FROM sessions WHERE id='owner'"
            )
            .fetch_one(&db)
            .await
            .unwrap(),
            1
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT delivery_authorized FROM sessions WHERE id='peer'"
            )
            .fetch_one(&db)
            .await
            .unwrap(),
            0
        );
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn m316_knowledge_tools_are_not_registered() {
        let names: Vec<_> = crate::tools::all_definitions().into_iter().map(|tool| tool.function.name).collect();
        for retired in ["kb_search", "kb_get_chunk"] {
            assert!(!names.iter().any(|name| name == retired), "retired tool registered: {retired}");
        }
        assert!(names.iter().any(|name| name == "read_file"));
        let commands = include_str!("../lib.rs");
        assert!(!commands.contains("commands::knowledge::"));
    }

    #[test]
    fn m316_dispatch_rejects_retired_memory_operations() {
        for raw in [
            r#"{"operation":"list_memories"}"#,
            r#"{"operation":"delete_memory","id":"synthetic"}"#,
            r#"{"operation":"set_memory_enabled","enabled":false}"#,
        ] {
            assert!(crate::headless_dispatch::parse_request(raw).is_err(), "retired operation accepted: {raw}");
        }
    }

    #[tokio::test]
    async fn m316_startup_removes_empty_retired_tables_without_changing_other_counts() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}", dir.path().join("synthetic-upgrade.sqlite").display());
        let legacy = super::pool_builder().connect_with(super::pool_connect_options(&url).unwrap()).await.unwrap();
        sqlx::migrate!("./migrations").run(&legacy).await.unwrap();
        sqlx::raw_sql("CREATE TABLE benchmark_runs (id TEXT PRIMARY KEY); CREATE TABLE benchmark_trials (run_id TEXT REFERENCES benchmark_runs(id) ON DELETE CASCADE);")
            .execute(&legacy).await.unwrap();
        sqlx::query("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<1000) INSERT INTO sessions (id,title,cwd,model_id,created_at,updated_at) SELECT 'session-'||i,'Synthetic','.','synthetic',i,i FROM n")
            .execute(&legacy).await.unwrap();
        sqlx::query("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<10000) INSERT INTO messages (id,session_id,role,content,created_at) SELECT 'message-'||i,'session-'||(1+(i%1000)),'user','Synthetic',i FROM n")
            .execute(&legacy).await.unwrap();
        super::close_and_release_files(legacy).await;
        for _ in 0..2 {
            let upgraded = super::connect_startup(&url).await.unwrap();
            let retired: Vec<String> = sqlx::query_scalar("SELECT name FROM sqlite_schema WHERE type='table' AND (name IN ('knowledge_libraries','knowledge_documents','knowledge_chunks','retrieval_events','memories','memory_settings','benchmark_runs','benchmark_trials') OR name GLOB 'knowledge_fts*') ORDER BY name")
                .fetch_all(&upgraded).await.unwrap();
            assert!(retired.is_empty(), "retired tables still present: {retired:?}");
            for (table, expected) in [("sessions", 1000), ("messages", 10000)] {
                let count: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}")).fetch_one(&upgraded).await.unwrap();
                assert_eq!(count, expected, "unexpected row count for {table}");
            }
            super::close_and_release_files(upgraded).await;
        }
    }

    #[tokio::test]
    async fn m316_startup_preserves_populated_retired_tables() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}", dir.path().join("synthetic-opt-out.sqlite").display());
        let legacy = super::pool_builder().connect_with(super::pool_connect_options(&url).unwrap()).await.unwrap();
        sqlx::migrate!("./migrations").run(&legacy).await.unwrap();
        sqlx::query("INSERT INTO knowledge_libraries (id,name,root_path,created_at) VALUES ('library','Synthetic','/synthetic','1')").execute(&legacy).await.unwrap();
        super::close_and_release_files(legacy).await;
        for _ in 0..2 {
            let upgraded = super::connect_startup(&url).await.unwrap();
            let identity: String = sqlx::query_scalar("SELECT id FROM knowledge_libraries").fetch_one(&upgraded).await.unwrap();
            assert_eq!(identity, "library");
            super::close_and_release_files(upgraded).await;
        }
    }

    #[tokio::test]
    async fn m330_startup_retires_schedules_after_checksum_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}", dir.path().join("sessions.db").display());
        let pool = super::pool_builder()
            .connect_with(super::pool_connect_options(&url).unwrap())
            .await.unwrap();
        let migrations = sqlx::migrate!("./migrations");
        let released = sqlx::migrate::Migrator {
            migrations: std::borrow::Cow::Owned(migrations.iter()
                .filter(|migration| migration.version <= 29).cloned().collect()),
            ..sqlx::migrate::Migrator::DEFAULT
        };
        released.run(&pool).await.unwrap();
        sqlx::query("UPDATE _sqlx_migrations SET checksum = zeroblob(length(checksum)) WHERE version = 2")
            .execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO wakeup_schedules(id,session_id,prompt,source,next_at,status,created_at) VALUES ('pending','fixture','reminder','user_requested',5,'pending',1)")
            .execute(&pool).await.unwrap();
        assert!(matches!(migrations.run(&pool).await,
            Err(sqlx::migrate::MigrateError::VersionMismatch(2))));

        super::initialize(&pool, true).await.expect("checksum-mismatch startup must succeed");
        let status: String = sqlx::query_scalar("SELECT status FROM wakeup_schedules WHERE id = 'pending'")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(status, "cancelled");
        let receipts = || sqlx::query_scalar::<_, i64>("SELECT version FROM wake_migration_receipts").fetch_all(&pool);
        assert_eq!(receipts().await.unwrap(), vec![326]);

        // A tripwire distinguishes skipping the migration from merely re-running
        // an UPDATE that happens to have nothing to do on this fixture.
        sqlx::raw_sql("UPDATE wakeup_schedules SET status = 'pending' WHERE id = 'pending';
            CREATE TRIGGER no_second_retirement BEFORE UPDATE ON wakeup_schedules
            BEGIN SELECT RAISE(ABORT, 'retirement ran again'); END;")
            .execute(&pool).await.unwrap();
        super::initialize(&pool, true).await.expect("second startup must skip retirement");
        assert_eq!(receipts().await.unwrap(), vec![326]);
    }

    #[tokio::test]
    async fn m326_upgrade_retires_pending_schedules_without_erasing_history() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql(include_str!("../../migrations/0029_objective_continuation_wake_schema.sql"))
            .execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO wakeup_schedules(id,session_id,prompt,source,next_at,status,created_at) VALUES ('pending','fixture','reminder','user_requested',5,'pending',1),('done','fixture','old','agent_decided',5,'done',1)")
            .execute(&pool).await.unwrap();
        let retirement = include_str!("../../migrations/0030_retire_scheduled_wakeups.sql");
        for _ in 0..2 {
            sqlx::raw_sql(retirement).execute(&pool).await.unwrap();
            let rows: Vec<(String, String)> = sqlx::query_as("SELECT id,status FROM wakeup_schedules ORDER BY id")
                .fetch_all(&pool).await.unwrap();
            assert_eq!(rows, vec![("done".into(), "done".into()), ("pending".into(), "cancelled".into())]);
        }
    }

    #[tokio::test]
    async fn m306b_reopens_released_0028_and_applies_continuation_schema() {
        use std::borrow::Cow;
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}", dir.path().join("released-0028.sqlite").display());
        let old_pool = super::pool_builder().connect_with(super::pool_connect_options(&url).unwrap()).await.unwrap();
        let migrations = sqlx::migrate!("./migrations");
        let released = sqlx::migrate::Migrator {
            migrations: Cow::Owned(migrations.iter().filter(|migration| migration.version <= 28).cloned().collect()),
            ..sqlx::migrate::Migrator::DEFAULT
        };
        released.run(&old_pool).await.unwrap();
        let checksum: String = sqlx::query_scalar("SELECT lower(hex(checksum)) FROM _sqlx_migrations WHERE version=28 AND success=1").fetch_one(&old_pool).await.unwrap();
        assert_eq!(checksum, "38b060a751ac96384cd9327eb1b1e36a21fdb71114be07434c0cc7bf63f6e1da274edebfe76f65fbd51ad2f14898b95b");
        old_pool.close().await;
        let pool = super::connect_startup(&url).await.unwrap();
        let applied: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations WHERE version=29 AND success=1").fetch_one(&pool).await.unwrap();
        assert_eq!(applied, 1, "startup must not silently fall back from migration validation");
        migrations.run(&pool).await.unwrap();
        sqlx::query("SELECT id, root_turn_id, next_at, status FROM wakeup_schedules LIMIT 0").execute(&pool).await.unwrap();
    }

    #[tokio::test]
    async fn m137_dispatch_policy_survives_database_reopen_and_omitted_followup() {
        use crate::headless_dispatch::parse_request;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("synthetic.sqlite");
        let url = format!("sqlite://{}", path.display());
        let pool = super::connect(&url).await.unwrap();
        sqlx::query("INSERT INTO sessions (id,title,cwd,model_id,created_at,updated_at) VALUES ('synthetic','Synthetic','/synthetic','model',1,1)").execute(&pool).await.unwrap();
        let initial: String = sqlx::query_scalar("SELECT release_urgency FROM sessions WHERE id='synthetic'").fetch_one(&pool).await.unwrap();
        assert_eq!(initial, "default");
        for policy in ["immediate", "default", "hold"] {
            for operation in ["send", "create_and_send"] {
                let mut payload = serde_json::json!({"operation":operation,"message":"Synthetic message","delivery_authorized":true,"release_urgency":policy});
                if operation == "send" { payload["session_id"] = "synthetic".into(); }
                else { payload["project"] = "/synthetic".into(); }
                let request = parse_request(&payload.to_string()).unwrap();
                assert_eq!(serde_json::to_value(request).unwrap()["release_urgency"], policy);
                sqlx::query("UPDATE sessions SET release_urgency=? WHERE id='synthetic'").bind(policy).execute(&pool).await.unwrap();
            }
        }
        pool.close().await;
        let pool = super::connect(&url).await.unwrap();
        let followup = parse_request(r#"{"operation":"send","session_id":"synthetic","message":"next","delivery_authorized":true}"#).unwrap();
        assert!(serde_json::to_value(followup).unwrap().get("release_urgency").is_none());
        let persisted: String = sqlx::query_scalar("SELECT release_urgency FROM sessions WHERE id='synthetic'").fetch_one(&pool).await.unwrap();
        assert_eq!(persisted, "hold");
        pool.close().await;
    }

    use super::*;

    #[tokio::test]
    async fn historical_schema_migration_prefixes_preserve_sessions() {
        for version in [1, 6, 10, 19] {
            let root = tempfile::tempdir().unwrap();
            let url = format!("sqlite:{}", root.path().join("synthetic.db").display());
            let pool = SqlitePoolOptions::new().max_connections(1)
                .connect_with(url.parse::<SqliteConnectOptions>().unwrap().create_if_missing(true))
                .await.unwrap();
            let all = sqlx::migrate!("./migrations");
            let prefix = sqlx::migrate::Migrator {
                migrations: std::borrow::Cow::Owned(all.iter().filter(|m| m.version <= version).cloned().collect()),
                ..sqlx::migrate::Migrator::DEFAULT
            };
            prefix.run(&pool).await.unwrap();
            sqlx::query("INSERT INTO sessions (id,title,cwd,model_id,created_at,updated_at) VALUES ('synthetic-schema-session','synthetic','.','synthetic',1,1)").execute(&pool).await.unwrap();
            close_and_release_files(pool).await;
            let pool = connect(&url).await.unwrap();
            let ledger: i64 = sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations WHERE success=1").fetch_one(&pool).await.unwrap();
            assert_eq!(ledger, all.iter().map(|m| m.version).max().unwrap());
            let identity: String = sqlx::query_scalar("SELECT id FROM sessions").fetch_one(&pool).await.unwrap();
            assert_eq!(identity, "synthetic-schema-session");
            close_and_release_files(pool).await;
        }
    }
    use crate::util::no_window::NoWindow;
    use sqlx::sqlite::SqlitePoolOptions;
    use sqlx::ConnectOptions;

    /// The WAL sidecars must be gone once the pool is closed, every single time.
    ///
    /// This is the deterministic form of a Windows-only CI flake: the evidence
    /// pack test failed in fixture cleanup with `os error 32` because a
    /// memory-mapped `-shm` file outlived the pool. Asserting the invariant here
    /// catches a teardown regression on every platform, rather than waiting for
    /// a sharing violation to surface on windows-latest.
    #[tokio::test]
    async fn close_and_release_files_unlinks_wal_sidecars() {
        let mut survivors = Vec::new();

        for attempt in 0..20 {
            let root = std::env::temp_dir()
                .join(format!("codefactory-db-sidecar-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&root).unwrap();
            let db_path = root.join("test.db");
            let db_url = format!("sqlite:{}", db_path.display());

            let pool = connect(&db_url).await.unwrap();
            sqlx::query(
                "INSERT INTO sessions (id, title, cwd, model_id, created_at, updated_at) \
                 VALUES ('s', 't', 'c', 'm', 1, 1)",
            )
            .execute(&pool)
            .await
            .unwrap();

            close_and_release_files(pool).await;

            let wal = root.join("test.db-wal").exists();
            let shm = root.join("test.db-shm").exists();
            if wal || shm {
                survivors.push(format!("attempt {attempt}: -wal={wal} -shm={shm}"));
            }

            let _ = std::fs::remove_dir_all(&root);
        }

        assert!(
            survivors.is_empty(),
            "WAL sidecars outlived close_and_release_files in {}/20 attempts \
             (on Windows each survivor is a potential ERROR_SHARING_VIOLATION \
             during cleanup):\n  {}",
            survivors.len(),
            survivors.join("\n  ")
        );
    }

    /// Synthesise the exact "old user DB" shape from the v0.3.7 regression:
    /// `messages` table predates the `reasoning_content` column, but the
    /// Message struct expects it. This test reproduces the bug and asserts
    /// that `ensure_schema` repairs the schema in place.
    #[tokio::test]
    async fn ensure_schema_recovers_pre_reasoning_messages_table() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("open in-memory db");

        // Old schema: messages without tool_calls or reasoning_content columns.
        sqlx::query(
            "CREATE TABLE messages (
                id TEXT PRIMARY KEY,
                session_id TEXT,
                role TEXT,
                content TEXT,
                model_id TEXT,
                input_tokens INTEGER,
                output_tokens INTEGER,
                created_at INTEGER
            )",
        )
        .execute(&pool)
        .await
        .unwrap();

        // Seed a row so the post-sync SELECT * has something to find.
        sqlx::query("INSERT INTO messages (id, session_id, role, content, created_at) VALUES ('m1','s1','user','hi',1)")
            .execute(&pool)
            .await
            .unwrap();

        ensure_schema(&pool).await.expect("ensure_schema OK");

        // The repaired schema must expose both the columns the app code
        // requires today — otherwise SELECT * → struct FromRow blows up
        // exactly like in production.
        let cols: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('messages')")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert!(
            cols.contains(&"tool_calls".to_string()),
            "ensure_schema must add tool_calls column. Got: {cols:?}"
        );
        assert!(
            cols.contains(&"reasoning_content".to_string()),
            "ensure_schema must add reasoning_content column. Got: {cols:?}"
        );
        assert!(
            cols.contains(&"completion_state".to_string()),
            "ensure_schema must add completion_state column. Got: {cols:?}"
        );
        assert!(
            cols.contains(&"endpoint_id".to_string()),
            "ensure_schema must add endpoint_id column for actual route provenance. Got: {cols:?}"
        );

        // Gate control events get their own table, and the index over
        // messages(session_id, completion_state) must survive the fact that
        // completion_state is added by ALTER, not by 0001_init.sql.
        let objects: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE name IN \
             ('gate_events','idx_gate_events_session','idx_messages_session_completion_state')",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            objects.len(),
            3,
            "gate_events + both indexes. Got: {objects:?}"
        );

        let plan_foreign_keys: Vec<(String, String)> = sqlx::query_as(
            "SELECT \"table\", on_delete
             FROM pragma_foreign_key_list('chat_plan_events')",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            plan_foreign_keys,
            vec![("sessions".to_string(), "CASCADE".to_string())],
            "chat plan history must be deleted with its owning session"
        );
        let plan_columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('chat_plan_events')")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert!(plan_columns.contains(&"next_action_owner".to_string()));

        // The seeded row's data must survive the ALTER TABLE.
        let role: String = sqlx::query_scalar("SELECT role FROM messages WHERE id='m1'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(role, "user");
    }

    #[tokio::test]
    async fn ensure_schema_repairs_plan_history_without_session_cascade() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("open in-memory db");
        sqlx::query(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                cwd TEXT NOT NULL,
                model_id TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                total_input_tokens INTEGER NOT NULL DEFAULT 0,
                total_output_tokens INTEGER NOT NULL DEFAULT 0
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE messages (
                id TEXT PRIMARY KEY,
                session_id TEXT,
                role TEXT,
                content TEXT,
                model_id TEXT,
                input_tokens INTEGER,
                output_tokens INTEGER,
                created_at INTEGER
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE chat_plan_events (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                root_turn_id TEXT NOT NULL,
                revision INTEGER NOT NULL,
                plan_json TEXT NOT NULL,
                explanation TEXT,
                waiting_reason TEXT,
                next_action_owner TEXT NOT NULL DEFAULT 'system',
                change_reason TEXT,
                created_at INTEGER NOT NULL,
                UNIQUE(root_turn_id, revision)
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO sessions
             (id, title, cwd, model_id, created_at, updated_at)
             VALUES ('owned-session', 'owned', '/tmp', 'model', 1, 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        for (id, session_id, root_turn_id, next_action_owner) in [
            ("owned-event", "owned-session", "owned-root", "external"),
            ("orphan-event", "missing-session", "orphan-root", "user"),
        ] {
            sqlx::query(
                "INSERT INTO chat_plan_events
                 (id, session_id, root_turn_id, revision, plan_json,
                  next_action_owner, created_at)
                 VALUES (?, ?, ?, 1, '[]', ?, 1)",
            )
            .bind(id)
            .bind(session_id)
            .bind(root_turn_id)
            .bind(next_action_owner)
            .execute(&pool)
            .await
            .unwrap();
        }

        ensure_schema(&pool).await.expect("repair schema");

        let retained_ids: Vec<String> =
            sqlx::query_scalar("SELECT id FROM chat_plan_events ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(retained_ids, vec!["owned-event"]);
        let plan_foreign_keys: Vec<(String, String)> = sqlx::query_as(
            "SELECT \"table\", on_delete
             FROM pragma_foreign_key_list('chat_plan_events')",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            plan_foreign_keys,
            vec![("sessions".to_string(), "CASCADE".to_string())]
        );
        let retained_owner: String = sqlx::query_scalar(
            "SELECT next_action_owner FROM chat_plan_events WHERE id = 'owned-event'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(retained_owner, "external");

        // The older no-owner shape takes the other rebuild branch and receives
        // the fail-safe system default without a SELECT * column mismatch.
        let legacy_pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("open legacy in-memory db");
        sqlx::query(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY, title TEXT NOT NULL, cwd TEXT NOT NULL,
                model_id TEXT NOT NULL, created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                total_input_tokens INTEGER NOT NULL DEFAULT 0,
                total_output_tokens INTEGER NOT NULL DEFAULT 0
            )",
        )
        .execute(&legacy_pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE messages (
                id TEXT PRIMARY KEY, session_id TEXT, role TEXT, content TEXT,
                model_id TEXT, input_tokens INTEGER, output_tokens INTEGER,
                created_at INTEGER
            )",
        )
        .execute(&legacy_pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE chat_plan_events (
                id TEXT PRIMARY KEY, session_id TEXT NOT NULL,
                root_turn_id TEXT NOT NULL, revision INTEGER NOT NULL,
                plan_json TEXT NOT NULL, explanation TEXT, waiting_reason TEXT,
                change_reason TEXT, created_at INTEGER NOT NULL,
                UNIQUE(root_turn_id, revision)
            )",
        )
        .execute(&legacy_pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO sessions
             (id, title, cwd, model_id, created_at, updated_at)
             VALUES ('legacy-session', 'legacy', '/tmp', 'model', 1, 1)",
        )
        .execute(&legacy_pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO chat_plan_events
             (id, session_id, root_turn_id, revision, plan_json, created_at)
             VALUES ('legacy-event', 'legacy-session', 'legacy-root', 1, '[]', 1)",
        )
        .execute(&legacy_pool)
        .await
        .unwrap();

        ensure_schema(&legacy_pool)
            .await
            .expect("repair no-owner legacy schema");
        let legacy_owner: String = sqlx::query_scalar(
            "SELECT next_action_owner FROM chat_plan_events WHERE id = 'legacy-event'",
        )
        .fetch_one(&legacy_pool)
        .await
        .unwrap();
        assert_eq!(legacy_owner, "system");
    }

    /// ensure_schema must be safe to run twice — startup may execute it on
    /// every launch.
    #[tokio::test]
    async fn ensure_schema_is_idempotent() {
        let pool = SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE messages (id TEXT)")
            .execute(&pool)
            .await
            .unwrap();

        ensure_schema(&pool).await.unwrap();
        ensure_schema(&pool).await.unwrap();
        ensure_schema(&pool).await.unwrap();

        let cols: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('messages')")
                .fetch_all(&pool)
                .await
                .unwrap();
        // No duplicate columns (sqlite would have errored if we double-added).
        assert_eq!(cols.iter().filter(|c| *c == "reasoning_content").count(), 1);
    }

    #[tokio::test]
    async fn legacy_sessions_gain_fixed_model_runtime_config_and_route_journal() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                cwd TEXT NOT NULL,
                model_id TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                total_input_tokens INTEGER NOT NULL DEFAULT 0,
                total_output_tokens INTEGER NOT NULL DEFAULT 0
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO sessions
             (id, title, cwd, model_id, created_at, updated_at)
             VALUES ('legacy', 'legacy', '/tmp', 'gpt-5.5', 1, 1)",
        )
        .execute(&pool)
        .await
        .unwrap();

        ensure_schema(&pool).await.unwrap();
        ensure_schema(&pool).await.unwrap();

        let cols: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('sessions')")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert!(cols.contains(&"endpoint_id".to_string()), "{cols:?}");
        assert!(cols.contains(&"model_policy".to_string()), "{cols:?}");
        assert!(cols.contains(&"permission_mode".to_string()), "{cols:?}");
        let policy: String =
            sqlx::query_scalar("SELECT model_policy FROM sessions WHERE id='legacy'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(policy, "fixed");
        let permission_mode: String =
            sqlx::query_scalar("SELECT permission_mode FROM sessions WHERE id='legacy'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(permission_mode, "standard");

        let attempts: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type='table' AND name='model_route_attempts'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(attempts, 1);
    }

    #[tokio::test]
    async fn legacy_sessions_gain_legacy_title_source_idempotently() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                cwd TEXT NOT NULL,
                model_id TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                total_input_tokens INTEGER NOT NULL DEFAULT 0,
                total_output_tokens INTEGER NOT NULL DEFAULT 0
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO sessions
             (id, title, cwd, model_id, created_at, updated_at)
             VALUES ('legacy-title', 'Existing title', '/tmp', 'gpt-5.5', 1, 1)",
        )
        .execute(&pool)
        .await
        .unwrap();

        ensure_schema(&pool).await.unwrap();
        ensure_schema(&pool).await.unwrap();

        let cols: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('sessions')")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            cols.iter()
                .filter(|column| *column == "title_source")
                .count(),
            1,
            "title_source must be added exactly once: {cols:?}"
        );
        let source: String =
            sqlx::query_scalar("SELECT title_source FROM sessions WHERE id='legacy-title'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(source, "legacy");
    }

    #[tokio::test]
    async fn session_auto_title_migration_marks_existing_rows_legacy() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE sessions (id TEXT PRIMARY KEY, title TEXT NOT NULL)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO sessions (id, title) VALUES ('old', 'Existing title')")
            .execute(&pool)
            .await
            .unwrap();

        sqlx::raw_sql(include_str!("../../migrations/0006_session_auto_title.sql"))
            .execute(&pool)
            .await
            .unwrap();

        let source: String = sqlx::query_scalar("SELECT title_source FROM sessions WHERE id='old'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(source, "legacy");
        let lease_table: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type='table' AND name='session_title_jobs'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(lease_table, 1);
        let attempts_table: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type='table' AND name='session_title_attempts'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(attempts_table, 1);
    }

    /// M287b R1/R4: this exercises the same production startup initializer as
    /// the desktop app. It must cover both a fresh file DB and an existing DB
    /// whose historical migration ledger cannot be trusted to supply 0027.
    #[tokio::test]
    async fn m287b_production_startup_creates_and_upgrades_liveness_schema() {
        async fn assert_startup_path(url: &str) {
            let pool = connect_startup(url).await.expect("production startup opens database");
            let objects: Vec<String> = sqlx::query_scalar(
                "SELECT name FROM sqlite_master
                 WHERE (type='table' AND name IN ('session_liveness_leases','session_liveness_events'))
                    OR (type='index' AND name IN ('idx_session_liveness_leases_deadline','idx_session_liveness_events_detected'))
                 ORDER BY name",
            )
            .fetch_all(&pool)
            .await
            .unwrap();
            assert_eq!(
                objects,
                vec![
                    "idx_session_liveness_events_detected",
                    "idx_session_liveness_leases_deadline",
                    "session_liveness_events",
                    "session_liveness_leases",
                ]
            );

            sqlx::query(
                "INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at)
                 VALUES ('m287b-session','Synthetic','.','synthetic',0,0)",
            )
            .execute(&pool)
            .await
            .unwrap();
            crate::agent::objective::ensure_schema(&pool).await.unwrap();
            let store = crate::agent::objective::ObjectiveStore::new(pool.clone());
            store
                .create(crate::agent::objective::CreateObjective {
                    id: "m287b-objective".into(),
                    kind: crate::agent::objective::ObjectiveKind::Informational,
                    session_id: Some("m287b-session".into()),
                    root_turn_id: Some("m287b-turn".into()),
                    domain: crate::agent::objective::RecoveryDomain::Provider,
                    requested_acceptance: "synthetic acceptance".into(),
                    created_surface: "m287b_startup_test".into(),
                })
                .await
                .unwrap();
            sqlx::query("UPDATE objectives SET updated_at=1 WHERE id='m287b-objective'")
                .execute(&pool)
                .await
                .unwrap();

            crate::commands::liveness_store::run_supervision_cycle(&pool, 100_000)
                .await
                .expect("production supervision cycle");
            let lease_count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM session_liveness_leases WHERE session_id='m287b-session'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            let violation_count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM session_liveness_events
                 WHERE session_id='m287b-session' AND violation_kind='deadline_exceeded'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!((lease_count, violation_count), (1, 1));
        }

        let fresh = tempfile::tempdir().unwrap();
        let fresh_url = format!("sqlite:{}", fresh.path().join("fresh.db").display());
        assert_startup_path(&fresh_url).await;

        let legacy = tempfile::tempdir().unwrap();
        let legacy_url = format!("sqlite:{}", legacy.path().join("legacy.db").display());
        let legacy_pool = connect(&legacy_url).await.unwrap();
        sqlx::query("DROP TABLE session_liveness_events")
            .execute(&legacy_pool)
            .await
            .unwrap();
        sqlx::query("DROP TABLE session_liveness_leases")
            .execute(&legacy_pool)
            .await
            .unwrap();
        legacy_pool.close().await;
        assert_startup_path(&legacy_url).await;
    }

    /// Fresh-install path: ensure_schema must also create the satellite
    /// tables the application uses but that aren't in 0001_init.sql any
    /// more (cost_entries, task_runs, task_dependencies).
    #[tokio::test]
    async fn ensure_schema_creates_satellite_tables_on_fresh_db() {
        let pool = SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        // No tables at all — pretend this is a brand-new DB created after
        // 0001_init.sql ran.
        sqlx::query("CREATE TABLE messages (id TEXT)")
            .execute(&pool)
            .await
            .unwrap();

        ensure_schema(&pool).await.unwrap();

        for table in [
            "cost_entries",
            "task_runs",
            "task_dependencies",
            "tool_calls",
            "learning_events",
            "evolution_jobs",
            "evolution_job_events",
        ] {
            let exists: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?",
            )
            .bind(table)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(exists, 1, "ensure_schema must create {table}");
        }

        let task_cols: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('task_runs')")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert!(
            task_cols.contains(&"task_context_json".to_string()),
            "task_runs must persist connector context for task execution evidence. Got: {task_cols:?}"
        );

        let tool_cols: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('tool_calls')")
                .fetch_all(&pool)
                .await
                .unwrap();
        for expected in [
            "arguments",
            "result",
            "metadata",
            "status",
            "error",
            "duration_ms",
        ] {
            assert!(
                tool_cols.contains(&expected.to_string()),
                "tool_calls must expose {expected}. Got: {tool_cols:?}"
            );
        }
        let learning_cols: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('learning_events')")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert!(learning_cols.contains(&"job_id".to_string()));
    }

    #[tokio::test]
    async fn ensure_schema_adds_evolution_jobs_without_rewriting_legacy_learnings() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE messages (id TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE learning_events (
                id TEXT PRIMARY KEY, session_id TEXT NOT NULL, cwd TEXT NOT NULL,
                observation TEXT NOT NULL, suggestion TEXT NOT NULL, status TEXT NOT NULL,
                created_at TEXT NOT NULL, decided_at TEXT
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO learning_events
             (id, session_id, cwd, observation, suggestion, status, created_at)
             VALUES ('legacy', 's1', '/proj', 'obs', 'sug', 'accepted', '2026-07-15')",
        )
        .execute(&pool)
        .await
        .unwrap();

        ensure_schema(&pool).await.unwrap();

        let learning_cols: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('learning_events')")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert!(
            learning_cols.contains(&"job_id".to_string()),
            "legacy learning_events must gain nullable job_id: {learning_cols:?}"
        );
        for table in ["evolution_jobs", "evolution_job_events"] {
            let exists: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?",
            )
            .bind(table)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(exists, 1, "ensure_schema must create {table}");
        }
        let legacy: (String, Option<String>) =
            sqlx::query_as("SELECT status, job_id FROM learning_events WHERE id='legacy'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(legacy, ("accepted".into(), None));
    }

    #[tokio::test]
    async fn ensure_schema_closes_in_process_jobs_interrupted_by_restart() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE messages (id TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        ensure_schema(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO evolution_jobs (id, cwd, trigger, status, started_at)
             VALUES ('interrupted', '/proj', 'cross_session', 'running', '2026-07-15')",
        )
        .execute(&pool)
        .await
        .unwrap();

        ensure_schema(&pool).await.unwrap();

        let job: (String, Option<String>, Option<String>) = sqlx::query_as(
            "SELECT status, completed_at, error FROM evolution_jobs WHERE id='interrupted'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(job.0, "failed");
        assert!(job.1.is_some());
        assert_eq!(
            job.2.as_deref(),
            Some("应用在作业完成前中断；作业记录与失败证据已保留，后续恢复由系统接管")
        );
        assert!(!job.2.as_deref().unwrap_or_default().contains("重新运行"));
        let event: (String, String, String) = sqlx::query_as(
            "SELECT stage, status, detail_json FROM evolution_job_events
             WHERE job_id='interrupted' ORDER BY created_at DESC, rowid DESC LIMIT 1",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((event.0.as_str(), event.1.as_str()), ("job", "failed"));
        assert!(event.2.contains("process_restart"));
    }

    #[tokio::test]
    async fn ensure_schema_does_not_interrupt_a_job_owned_by_this_live_process() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE messages (id TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        ensure_schema(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO evolution_jobs
             (id, cwd, trigger, status, owner_pid, owner_start_token, started_at)
             VALUES ('live-owner', '/proj', 'cross_session', 'running', ?, ?, '2026-07-15')",
        )
        .bind(std::process::id() as i64)
        .bind(current_process_start_token())
        .execute(&pool)
        .await
        .unwrap();

        ensure_schema(&pool).await.unwrap();

        let status: String =
            sqlx::query_scalar("SELECT status FROM evolution_jobs WHERE id='live-owner'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(status, "running");
        let recovery_events: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM evolution_job_events
             WHERE job_id='live-owner' AND detail_json LIKE '%process_restart%'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(recovery_events, 0);
    }

    #[tokio::test]
    async fn ensure_schema_closes_a_job_when_pid_was_reused() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE messages (id TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        ensure_schema(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO evolution_jobs
             (id, cwd, trigger, status, owner_pid, owner_start_token, started_at)
             VALUES ('reused-pid', '/proj', 'cross_session', 'running', ?, 'not-the-current-process', '2026-07-15')",
        )
        .bind(std::process::id() as i64)
        .execute(&pool)
        .await
        .unwrap();

        ensure_schema(&pool).await.unwrap();

        let status: String =
            sqlx::query_scalar("SELECT status FROM evolution_jobs WHERE id='reused-pid'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(status, "failed");
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn ensure_schema_closes_a_job_owned_by_a_real_dead_process() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE messages (id TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        ensure_schema(&pool).await.unwrap();

        #[cfg(unix)]
        let mut child = std::process::Command::new("sh")
            .no_window()
            .args(["-c", "sleep 0.1"])
            .spawn()
            .unwrap();
        #[cfg(windows)]
        let mut child = std::process::Command::new("cmd")
            .no_window()
            .args(["/C", "ping -n 2 127.0.0.1 >NUL"])
            .spawn()
            .unwrap();
        let child_pid = child.id();
        let child_start_token = process_start_token(child_pid)
            .expect("supported platforms must expose a process start token");
        child.wait().unwrap();

        sqlx::query(
            "INSERT INTO evolution_jobs
             (id, cwd, trigger, status, owner_pid, owner_start_token, started_at)
             VALUES ('dead-owner', '/proj', 'cross_session', 'running', ?, ?, '2026-07-15')",
        )
        .bind(child_pid as i64)
        .bind(child_start_token)
        .execute(&pool)
        .await
        .unwrap();

        ensure_schema(&pool).await.unwrap();

        let status: String =
            sqlx::query_scalar("SELECT status FROM evolution_jobs WHERE id='dead-owner'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(status, "failed");
    }

    #[tokio::test]
    async fn ensure_schema_adds_phase4_evals_activation_without_backfilling_legacy_accepts() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE messages (id TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        ensure_schema(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO learning_events
             (id, session_id, cwd, observation, suggestion, status, created_at)
             VALUES ('legacy-phase4', 's1', '/proj', 'obs', 'legacy active', 'accepted', '2026-07-15')",
        )
        .execute(&pool)
        .await
        .unwrap();

        ensure_schema(&pool).await.unwrap();

        for table in [
            "improvement_candidates",
            "candidate_revisions",
            "candidate_reviews",
            "evolution_eval_runs",
            "evolution_eval_case_results",
            "evolution_activation_receipts",
            "evolution_active_memory",
        ] {
            let exists: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?",
            )
            .bind(table)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(exists, 1, "Phase 4 schema must create {table}");
        }
        let legacy_state: String =
            sqlx::query_scalar("SELECT status FROM learning_events WHERE id='legacy-phase4'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(legacy_state, "accepted");
        let fake_candidates: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM improvement_candidates")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            fake_candidates, 0,
            "legacy accepts must not receive fabricated Eval state"
        );
    }

    #[tokio::test]
    async fn ensure_schema_adds_session_execution_governance_tables_idempotently() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE messages (id TEXT)")
            .execute(&pool)
            .await
            .unwrap();

        ensure_schema(&pool).await.unwrap();
        ensure_schema(&pool).await.unwrap();

        for table in ["chat_task_segments", "chat_turn_state", "task_attempts"] {
            let exists: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?",
            )
            .bind(table)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(exists, 1, "missing additive table {table}");
        }
    }

    #[tokio::test]
    async fn ensure_schema_adds_unified_objective_control_plane_idempotently() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE messages (id TEXT)")
            .execute(&pool)
            .await
            .unwrap();

        ensure_schema(&pool).await.unwrap();
        ensure_schema(&pool).await.unwrap();

        for table in [
            "objectives",
            "objective_bindings",
            "objective_events",
            "objective_decisions",
            "objective_remediations",
            "side_effect_receipts",
            "objective_evidence",
            "execution_workspaces",
            "execution_workspace_repo_locks",
        ] {
            let exists: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?",
            )
            .bind(table)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(exists, 1, "missing unified objective table {table}");
        }
    }

    #[tokio::test]
    async fn objective_schema_rejects_false_completion_and_system_owned_user_handoff() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE messages (id TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        ensure_schema(&pool).await.unwrap();
        sqlx::query("SELECT 1 FROM objectives LIMIT 1")
            .execute(&pool)
            .await
            .expect("objective table must exist before constraint assertions");

        let now = 1_723_000_000_000_i64;
        let false_complete = sqlx::query(
            "INSERT INTO objectives
             (id, revision, kind, status, decision_type, domain,
              requested_acceptance, reached_acceptance, requires_user_action,
              created_at, updated_at, completed_at)
             VALUES ('false-complete', 1, 'informational', 'completed', 'complete', 'chat',
                     'answer', 'answer', 0, ?, ?, ?)",
        )
        .bind(now)
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await;
        assert!(
            false_complete.is_err(),
            "completed without arbiter evidence must fail closed"
        );

        let system_handoff = sqlx::query(
            "INSERT INTO objectives
             (id, revision, kind, status, decision_type, domain,
              requested_acceptance, requires_user_action,
              recovery_owner, remediation_id, next_observation_at,
              created_at, updated_at)
             VALUES ('system-handoff', 1, 'local_mutation', 'waiting_system', 'waiting', 'tool',
                     'local_validation', 1, 'remediation-supervisor', 'repair-1', ?, ?, ?)",
        )
        .bind(now + 30_000)
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await;
        assert!(
            system_handoff.is_err(),
            "system-owned technical recovery must never require a user CTA"
        );
    }

    /// The backfill is what makes the fix visible on existing data — and it
    /// must never drag a timestamp backwards, because a rename can legitimately
    /// set `updated_at` past the last message.
    #[tokio::test]
    async fn backfill_moves_stale_sessions_forward_only() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE sessions (id TEXT PRIMARY KEY, updated_at INTEGER)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE messages (id TEXT PRIMARY KEY, session_id TEXT, created_at INTEGER)",
        )
        .execute(&pool)
        .await
        .unwrap();

        // frozen: the bug's signature — busy session stuck at creation time.
        sqlx::query("INSERT INTO sessions VALUES ('frozen', 100)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO messages VALUES ('m1','frozen',100),('m2','frozen',900)")
            .execute(&pool)
            .await
            .unwrap();
        // renamed later than its last message — must NOT be pulled back.
        sqlx::query("INSERT INTO sessions VALUES ('renamed', 5000)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO messages VALUES ('m3','renamed',900)")
            .execute(&pool)
            .await
            .unwrap();
        // empty session — nothing to derive from.
        sqlx::query("INSERT INTO sessions VALUES ('empty', 42)")
            .execute(&pool)
            .await
            .unwrap();

        let rows = backfill_session_activity_time(&pool).await.unwrap();
        assert_eq!(rows, 1, "only the frozen session needed moving");

        let at = |id: &'static str| {
            let pool = pool.clone();
            async move {
                sqlx::query_scalar::<_, i64>("SELECT updated_at FROM sessions WHERE id = ?")
                    .bind(id)
                    .fetch_one(&pool)
                    .await
                    .unwrap()
            }
        };
        assert_eq!(at("frozen").await, 900, "pulled up to its newest message");
        assert_eq!(
            at("renamed").await,
            5000,
            "a later rename must not be undone"
        );
        assert_eq!(at("empty").await, 42, "no messages, nothing to derive");

        // Idempotent: a second pass is a no-op, so it can run on every boot.
        assert_eq!(backfill_session_activity_time(&pool).await.unwrap(), 0);
    }

    // ─────────────────────────────────────────────────────────────────────
    // U23 — parallel sessions must not interrupt each other on the SQLite
    // write lock. These use a real temp-file database in WAL mode (never
    // `:memory:`, which shares one connection and cannot reproduce the
    // cross-connection lock behaviour at all).
    // ─────────────────────────────────────────────────────────────────────

    /// A real on-disk WAL database plus the URL the app hands to `connect`.
    /// Returns the pool and the directory so the caller can clean it up.
    async fn temp_file_pool() -> (SqlitePool, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("codefactory-u23-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let db_path = root.join("u23.db");
        let url = format!("sqlite:{}", db_path.display());
        let pool = connect(&url).await.unwrap();
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS u23_counter (
                 id INTEGER PRIMARY KEY CHECK(id = 1),
                 n  INTEGER NOT NULL
             )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT OR IGNORE INTO u23_counter(id, n) VALUES (1, 0)")
            .execute(&pool)
            .await
            .unwrap();
        (pool, root)
    }

    async fn counter(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT n FROM u23_counter WHERE id = 1")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// The control: this is the shape the app shipped for years, and it is what
    /// produced the two production failures on 2026-10-08. A deferred
    /// transaction reads first (taking a WAL read snapshot) and writes later; if
    /// any other connection commits in between, the write upgrade fails
    /// **immediately** — `busy_timeout` deliberately does not apply to
    /// `SQLITE_BUSY_SNAPSHOT`.
    ///
    /// If this ever stops failing, the green result of the test below stops
    /// proving anything: it would mean the harness can no longer see the bug.
    #[tokio::test]
    async fn deferred_read_then_write_still_collides_between_connections() {
        let (pool, root) = temp_file_pool().await;

        let mut deferred = pool.begin().await.unwrap();
        // Read first — this is what pins the snapshot.
        let _: i64 = sqlx::query_scalar("SELECT n FROM u23_counter WHERE id = 1")
            .fetch_one(&mut *deferred)
            .await
            .unwrap();

        // A second connection (a parallel session) commits in between.
        let sibling = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                pool_connect_options(&format!("sqlite:{}", root.join("u23.db").display()))
                    .expect("parse connect options"),
            )
            .await
            .unwrap();
        sqlx::query("UPDATE u23_counter SET n = n + 1 WHERE id = 1")
            .execute(&sibling)
            .await
            .unwrap();

        let error = sqlx::query("UPDATE u23_counter SET n = n + 1 WHERE id = 1")
            .execute(&mut *deferred)
            .await
            .expect_err("a deferred read-then-write must not be allowed to upgrade");
        assert!(
            is_lock_contention(&error),
            "expected SQLITE_BUSY/BUSY_SNAPSHOT contention, got: {error}"
        );

        drop(deferred);
        sibling.close().await;
        pool.close().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The fix. N sessions each run the *same* read-then-write transaction shape
    /// concurrently against one database. Before `begin_write` this reproduced
    /// code 517 (or code 5 once the busy timeout expired) and lost writes; with
    /// it every transaction completes and every write lands.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_read_then_write_transactions_all_land() {
        const SESSIONS: i64 = 8;
        const ROUNDS: i64 = 12;

        let (pool, root) = temp_file_pool().await;
        let mut sessions = Vec::new();
        for _ in 0..SESSIONS {
            let pool = pool.clone();
            sessions.push(tokio::spawn(async move {
                for _ in 0..ROUNDS {
                    // BEGIN IMMEDIATE: the write lock is taken before the read,
                    // so a parallel commit can never invalidate our snapshot.
                    let mut tx = begin_write(&pool)
                        .await
                        .expect("a parallel session must not lose the write lock");
                    let _: i64 = sqlx::query_scalar("SELECT n FROM u23_counter WHERE id = 1")
                        .fetch_one(&mut *tx)
                        .await
                        .expect("read inside the write transaction");
                    sqlx::query("UPDATE u23_counter SET n = n + 1 WHERE id = 1")
                        .execute(&mut *tx)
                        .await
                        .expect("write inside the write transaction");
                    tx.commit().await.expect("commit");
                }
            }));
        }
        for session in sessions {
            session.await.expect("no session panicked");
        }

        assert_eq!(
            counter(&pool).await,
            SESSIONS * ROUNDS,
            "every read-then-write round must have landed exactly once"
        );
        pool.close().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// An external read-only observer (the user's `sqlite3` CLI, a monitoring
    /// script) periodically holds a read snapshot. Writers share the WAL with
    /// readers by design, so this must never make a write fail.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn external_read_only_observer_never_fails_a_writer() {
        const ROUNDS: i64 = 25;

        let (pool, root) = temp_file_pool().await;
        let observer = SqliteConnectOptions::from_str(&format!(
            "sqlite:{}",
            root.join("u23.db").display()
        ))
        .unwrap()
        .read_only(true)
        .busy_timeout(Duration::from_secs(2));

        let observer_task = tokio::spawn(async move {
            let mut connection = observer.connect().await.unwrap();
            for _ in 0..ROUNDS {
                // Hold a read snapshot across the writer's commit window.
                sqlx::query("BEGIN").execute(&mut connection).await.unwrap();
                let _: i64 = sqlx::query_scalar("SELECT n FROM u23_counter WHERE id = 1")
                    .fetch_one(&mut connection)
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(3)).await;
                sqlx::query("COMMIT")
                    .execute(&mut connection)
                    .await
                    .unwrap();
            }
        });

        for _ in 0..ROUNDS {
            let mut tx = begin_write(&pool)
                .await
                .expect("an external reader must never fail a writer");
            sqlx::query("UPDATE u23_counter SET n = n + 1 WHERE id = 1")
                .execute(&mut *tx)
                .await
                .expect("write while a reader holds a snapshot");
            tx.commit().await.expect("commit while a reader holds a snapshot");
            tokio::time::sleep(Duration::from_millis(3)).await;
        }
        observer_task.await.unwrap();

        assert_eq!(counter(&pool).await, ROUNDS);
        pool.close().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn m144_returned_raw_transaction_cannot_poison_later_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("poison.sqlite");
        let pool = pool_builder()
            .max_connections(1)
            .connect_with(pool_connect_options(path.to_str().unwrap()).unwrap())
            .await
            .unwrap();
        sqlx::query("CREATE TABLE synthetic_lock_test (n INTEGER)").execute(&pool).await.unwrap();
        let mut connection = pool.acquire().await.unwrap();
        sqlx::query("BEGIN IMMEDIATE").execute(&mut *connection).await.unwrap();
        sqlx::query("INSERT INTO synthetic_lock_test VALUES (99)").execute(&mut *connection).await.unwrap();
        // Simulate a failed COMMIT / cancelled bare-SQL transaction owner.
        // sqlx cannot track BEGIN issued as a query, unlike Transaction RAII.
        drop(connection);
        let attempt = tokio::time::timeout(Duration::from_secs(2), async {
            let mut tx = begin_write(&pool).await?;
            sqlx::query("INSERT INTO synthetic_lock_test VALUES (1)").execute(&mut *tx).await?;
            tx.commit().await
        }).await.expect("a returned connection must not retain a permanent write lock");
        attempt.expect("later writes must recover without restarting the app");
        let values: Vec<i64> = sqlx::query_scalar("SELECT n FROM synthetic_lock_test").fetch_all(&pool).await.unwrap();
        assert_eq!(values, vec![1], "uncommitted abandoned write must be rolled back");
        pool.close().await;
    }

    /// Negative control for the release cleanup: the same sequence against a
    /// pool *without* `after_release` keeps returning code 5 forever. If this
    /// test starts failing, the positive recovery test above is no longer
    /// proving anything about the cleanup.
    #[tokio::test]
    async fn m144_without_release_cleanup_the_lock_would_stay_poisoned() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("poison-control.sqlite");
        let bare = SqlitePoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(5))
            .connect_with(
                pool_connect_options(path.to_str().unwrap())
                    .unwrap()
                    .busy_timeout(Duration::ZERO),
            )
            .await
            .unwrap();
        sqlx::query("CREATE TABLE control (n INTEGER)").execute(&bare).await.unwrap();
        let mut connection = bare.acquire().await.unwrap();
        sqlx::query("BEGIN IMMEDIATE").execute(&mut *connection).await.unwrap();
        drop(connection);
        let second = bare.begin_with("BEGIN IMMEDIATE").await;
        assert!(
            second.is_err(),
            "without release cleanup a leaked transaction must still own the write lock"
        );
        // The production self-recovery path: releasing idle leaked transactions
        // restores writes without rebuilding the pool or restarting the app.
        assert_eq!(rollback_idle_transactions(&bare).await, 1);
        let mut tx = begin_write(&bare)
            .await
            .expect("recovery must restore writes after one failed attempt");
        sqlx::query("INSERT INTO control VALUES (1)")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        bare.close().await;
    }

    /// Every writer that lost a lock race must still be able to write once the
    /// holder releases — a failed attempt may never leave the pool unusable.
    /// This is the Windows field symptom ("after one database is locked, every
    /// later send fails until restart") expressed as executable evidence.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn m144_failed_contended_write_does_not_disable_later_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("contended.sqlite");
        let options = pool_connect_options(path.to_str().unwrap())
            .unwrap()
            .busy_timeout(Duration::ZERO);
        let pool = pool_builder()
            .max_connections(2)
            .connect_with(options)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE synthetic_send_test (n INTEGER)")
            .execute(&pool)
            .await
            .unwrap();

        let mut holder = pool.acquire().await.unwrap();
        sqlx::query("BEGIN IMMEDIATE").execute(&mut *holder).await.unwrap();
        sqlx::query("INSERT INTO synthetic_send_test VALUES (0)")
            .execute(&mut *holder)
            .await
            .unwrap();
        let failed = begin_write(&pool).await.expect_err("a zero-timeout contender must see code 5");
        assert!(
            is_lock_contention(&failed),
            "the first attempt must fail as documented contention: {failed}"
        );
        // The simulated lock holder goes away; the very next send must work
        // without restarting anything.
        sqlx::query("ROLLBACK").execute(&mut *holder).await.unwrap();
        drop(holder);
        let mut tx = begin_write(&pool).await.expect("later sends must recover");
        sqlx::query("INSERT INTO synthetic_send_test VALUES (1)")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let values: Vec<i64> = sqlx::query_scalar("SELECT n FROM synthetic_send_test ORDER BY n")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(values, vec![1]);
        pool.close().await;
    }

    /// Windows CI runs this on a real NTFS-backed database. Concurrent sends
    /// must serialize through SQLite and all land; any code-5 leak fails here.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn m144_parallel_writers_all_commit_on_every_platform() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("parallel.sqlite");
        let pool = pool_builder()
            .connect_with(pool_connect_options(path.to_str().unwrap()).unwrap())
            .await
            .unwrap();
        sqlx::query("CREATE TABLE synthetic_parallel (writer INTEGER, round INTEGER)")
            .execute(&pool)
            .await
            .unwrap();
        let mut writers = Vec::new();
        for writer in 0..8_i64 {
            let pool = pool.clone();
            writers.push(tokio::spawn(async move {
                for round in 0..5_i64 {
                    let mut tx = begin_write(&pool).await?;
                    sqlx::query("INSERT INTO synthetic_parallel VALUES (?, ?)")
                        .bind(writer)
                        .bind(round)
                        .execute(&mut *tx)
                        .await?;
                    tx.commit().await?;
                }
                Ok::<(), sqlx::Error>(())
            }));
        }
        for writer in writers {
            writer.await.unwrap().expect("every concurrent writer must commit");
        }
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM synthetic_parallel")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 40);
        pool.close().await;
    }

    /// A writer that holds the write lock briefly must make a parallel session
    /// *wait*, not fail. This is the "retry in place" contract at the acquisition
    /// boundary: nothing is surfaced to the agent while the lock is only busy.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn begin_write_waits_for_a_contended_writer_instead_of_failing() {
        let (pool, root) = temp_file_pool().await;

        let (holding, holds_lock) = tokio::sync::oneshot::channel();
        let holder_pool = pool.clone();
        let holder = tokio::spawn(async move {
            let mut tx = holder_pool.begin().await.unwrap();
            sqlx::query("UPDATE u23_counter SET n = n + 1 WHERE id = 1")
                .execute(&mut *tx)
                .await
                .unwrap();
            // The write lock is held from here until `commit` releases it.
            holding.send(()).unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
            tx.commit().await.unwrap();
        });

        // Never guess how quickly the spawned holder gets scheduled: wait until
        // it really holds the write lock. A fixed sleep turns a scheduler stall
        // into a coin flip about who wins the race, which is what made this
        // test fail intermittently on a loaded runtime.
        holds_lock
            .await
            .expect("the holder must report when it holds the write lock");

        let mut tx = begin_write(&pool)
            .await
            .expect("a busy-but-live writer must not surface as an error");
        // Lock ordering is observed in the *database* timeline, not by comparing
        // two `Instant`s captured on two different threads: at the moment commit
        // releases the lock the OS may wake this task before the holder thread
        // runs its next instruction, so `acquired < released` even though the
        // ordering was correct (this was the Windows-CI flake). The committed
        // value is race-free evidence — the second writer can only read `n = 1`
        // because `BEGIN IMMEDIATE` kept it out until the holder committed.
        let visible: i64 = sqlx::query_scalar("SELECT n FROM u23_counter WHERE id = 1")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(
            visible, 1,
            "the second writer acquired the write lock before the holder committed"
        );
        holder.await.expect("the holder must not panic");
        sqlx::query("UPDATE u23_counter SET n = n + 1 WHERE id = 1")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        assert_eq!(counter(&pool).await, 2, "both writes must land");
        pool.close().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The old code ran `PRAGMA foreign_keys = ON` once, on whichever connection
    /// the pool happened to hand back. Every connection in the pool must carry
    /// the app's pragmas, because a connection that missed them silently skips
    /// `ON DELETE CASCADE` and can block on a 5s timeout.
    #[tokio::test]
    async fn every_pooled_connection_carries_the_configured_pragmas() {
        let (pool, root) = temp_file_pool().await;

        // Hold every connection the pool owns at once (deferred BEGIN does not
        // take the write lock), so each query below runs on a distinct one.
        let mut held = Vec::new();
        for index in 0..5 {
            held.push(
                pool.begin()
                    .await
                    .unwrap_or_else(|error| panic!("pin pooled connection {index}: {error}")),
            );
        }

        let mut observed = Vec::new();
        for tx in held.iter_mut() {
            let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
                .fetch_one(&mut **tx)
                .await
                .unwrap();
            let busy_timeout: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
                .fetch_one(&mut **tx)
                .await
                .unwrap();
            let journal_mode: String = sqlx::query_scalar("PRAGMA journal_mode")
                .fetch_one(&mut **tx)
                .await
                .unwrap();
            let synchronous: i64 = sqlx::query_scalar("PRAGMA synchronous")
                .fetch_one(&mut **tx)
                .await
                .unwrap();
            observed.push((foreign_keys, busy_timeout, journal_mode, synchronous));
        }
        for tx in held {
            tx.rollback().await.unwrap();
        }

        assert_eq!(observed.len(), 5, "all five connections were pinned");
        for (foreign_keys, busy_timeout, journal_mode, synchronous) in observed {
            assert_eq!(
                foreign_keys, 1,
                "foreign key enforcement must be on per connection"
            );
            assert_eq!(
                busy_timeout,
                BUSY_TIMEOUT.as_millis() as i64,
                "each connection must carry the explicit busy timeout"
            );
            assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
            // SQLITE_SYNC_FULL = 2.
            assert_eq!(synchronous, 2, "FULL: receipts must survive a power loss");
        }

        pool.close().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Table-driven: the rendered messages of the two production failures must
    /// be recognised as local storage contention, and unrelated text must not.
    /// The chat runner turns this predicate into the `local_store_contended`
    /// failure code instead of `agent_loop_error`.
    #[test]
    fn busy_lock_messages_are_classified_as_local_contention() {
        for message in [
            "provider output checkpoint failed: error returned from database: (code: 5) database is locked",
            "provider failure receipt failed: error returned from database: (code: 517) database is locked",
            "database is locked",
            "SQLITE_BUSY",
            "sqlite3.SqliteError: database table is locked",
            "a session could not write: DatabaseTableIsLocked",
        ] {
            assert!(
                is_lock_contention_message(message),
                "must classify as local contention: {message}"
            );
        }
        for message in [
            "something unrelated broke",
            "provider request rejected: HTTP (code: 500)",
            "open provider episode: prior provider episode is not proven replay-safe",
            "",
        ] {
            assert!(
                !is_lock_contention_message(message),
                "must NOT classify as local contention: {message}"
            );
        }
    }

    /// R6 (U23): a write that survives the busy timeout is retried in place, with
    /// backoff, before it is ever surfaced — and a retry that succeeds must
    /// return the operation's own result rather than a synthetic one. The
    /// contention error here is a driver error carrying the rendered message,
    /// which is exactly how a wrapped store error arrives.
    #[tokio::test]
    async fn retry_write_retries_a_contended_operation_in_place() {
        let contended = || sqlx::Error::Protocol("error returned from database: database is locked".into());
        assert!(
            is_lock_contention(&contended()),
            "the injected error must be recognised as contention"
        );

        let attempts = std::sync::atomic::AtomicU32::new(0);
        let result = retry_write(|| async {
            let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            if attempt < 3 {
                Err(contended())
            } else {
                Ok(attempt)
            }
        })
        .await;

        assert_eq!(result.expect("the third attempt must succeed"), 3);
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            3,
            "the operation must be replayed until it is no longer contended"
        );
    }

    /// The failure classification for a *driver* error is the code, not the
    /// rendered text: `SQLITE_BUSY` (5) and `SQLITE_BUSY_SNAPSHOT` (517) are
    /// both contention, and neither is an agent-loop error.
    #[tokio::test]
    async fn driver_busy_codes_are_contention_not_agent_errors() {
        let (pool, root) = temp_file_pool().await;
        let mut deferred = pool.begin().await.unwrap();
        let _: i64 = sqlx::query_scalar("SELECT n FROM u23_counter WHERE id = 1")
            .fetch_one(&mut *deferred)
            .await
            .unwrap();
        let sibling = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                pool_connect_options(&format!("sqlite:{}", root.join("u23.db").display()))
                    .expect("parse connect options"),
            )
            .await
            .unwrap();
        sqlx::query("UPDATE u23_counter SET n = n + 1 WHERE id = 1")
            .execute(&sibling)
            .await
            .unwrap();
        let error = sqlx::query("UPDATE u23_counter SET n = n + 1 WHERE id = 1")
            .execute(&mut *deferred)
            .await
            .expect_err("deferred upgrade must fail");

        let code = match &error {
            sqlx::Error::Database(database) => database
                .code()
                .and_then(|code| code.parse::<i32>().ok())
                .unwrap_or_default(),
            other => panic!("expected a driver error, got {other}"),
        };
        assert_eq!(
            code, 517,
            "a deferred read-then-write upgrade is SQLITE_BUSY_SNAPSHOT"
        );
        assert!(is_lock_contention(&error));
        assert!(is_lock_contention_message(&error.to_string()));

        drop(deferred);
        sibling.close().await;
        pool.close().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The measured BEFORE number, on the exact same parallel shape as the test
    /// above (8 sessions × 12 read-then-write rounds) but with the connection
    /// configuration the app actually shipped: `SqlitePoolOptions::new()
    /// .max_connections(5).connect(url)` and therefore sqlx's plain default
    /// 5-second busy timeout. Writes are lost and the collisions are real.
    ///
    /// It is written as a test rather than a one-off measurement so the green
    /// result of the fix stays meaningful: if this ever stops failing, the
    /// harness has stopped being able to see the bug.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn before_the_fix_the_same_parallel_shape_lost_writes() {
        const SESSIONS: i64 = 8;
        const ROUNDS: i64 = 12;

        let root = std::env::temp_dir().join(format!("codefactory-u23-before-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let url = format!("sqlite:{}", root.join("u23.db").display());
        // The pre-fix production configuration, verbatim: sqlx's own defaults
        // (`SqlitePoolOptions::new().max_connections(5)`), never our pinned
        // pragmas. Only `create_if_missing` is set, because the file does not
        // exist yet and the shipped code created it through
        // `sqlx::Sqlite::create_database` first.
        let pool = SqlitePoolOptions::new()
            .max_connections(5)
            .connect_with(
                SqliteConnectOptions::from_str(&url)
                    .expect("parse the url")
                    .create_if_missing(true),
            )
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS u23_counter (
                 id INTEGER PRIMARY KEY CHECK(id = 1), n INTEGER NOT NULL)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT OR IGNORE INTO u23_counter(id, n) VALUES (1, 0)")
            .execute(&pool)
            .await
            .unwrap();

        let failures = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(0));
        let mut sessions = Vec::new();
        for _ in 0..SESSIONS {
            let pool = pool.clone();
            let failures = failures.clone();
            sessions.push(tokio::spawn(async move {
                for _ in 0..ROUNDS {
                    // The shipped shape: deferred, read first, upgrade later.
                    let mut tx = pool.begin().await.unwrap();
                    let _: i64 = sqlx::query_scalar("SELECT n FROM u23_counter WHERE id = 1")
                        .fetch_one(&mut *tx)
                        .await
                        .unwrap();
                    if sqlx::query("UPDATE u23_counter SET n = n + 1 WHERE id = 1")
                        .execute(&mut *tx)
                        .await
                        .is_err()
                    {
                        failures.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        drop(tx);
                        continue;
                    }
                    if tx.commit().await.is_err() {
                        failures.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                }
            }));
        }
        for session in sessions {
            session.await.unwrap();
        }

        let landed = counter(&pool).await;
        let failures = failures.load(std::sync::atomic::Ordering::SeqCst);
        println!(
            "U23 before/after — BEFORE: {failures} of {} read-then-write rounds lost, \
             {landed} writes landed",
            SESSIONS * ROUNDS
        );
        assert!(
            failures > 0,
            "the pre-fix configuration must lose at least one write under {SESSIONS} parallel \
             sessions; if it does not, this harness can no longer see the bug the fix addresses"
        );
        assert!(
            landed < SESSIONS * ROUNDS,
            "the pre-fix configuration must not land every write"
        );

        pool.close().await;
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// M185: production startup must repair checksum-divergent historical databases.
#[cfg(test)]
mod m185_sequence_upgrade {
    use crate::storage;

    /// Frozen v1.91.44 message/session shape, taken before the MEM-A columns.
    /// The historical ledger intentionally differs from today's migration 1 checksum.
    const LEGACY_PRE_MEM_A_SQL: &str = r#"
CREATE TABLE _sqlx_migrations (
 version BIGINT PRIMARY KEY, description TEXT NOT NULL, installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
 success BOOLEAN NOT NULL, checksum BLOB NOT NULL, execution_time BIGINT NOT NULL
);
INSERT INTO _sqlx_migrations(version,description,success,checksum,execution_time)
 VALUES(1,'historical init',1,X'00',0);
CREATE TABLE sessions (
 id TEXT PRIMARY KEY, title TEXT NOT NULL, cwd TEXT NOT NULL, model_id TEXT NOT NULL,
 created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
 total_input_tokens INTEGER NOT NULL DEFAULT 0, total_output_tokens INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE messages (
 id TEXT PRIMARY KEY, session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
 role TEXT NOT NULL, content TEXT NOT NULL, endpoint_id TEXT, model_id TEXT,
 input_tokens INTEGER, output_tokens INTEGER, created_at INTEGER NOT NULL,
 tool_calls TEXT, reasoning_content TEXT, completion_state TEXT, usage_request_id TEXT
);
CREATE INDEX idx_messages_session ON messages(session_id,created_at);
"#;

    #[tokio::test]
    async fn m310_dispatch_authorization_survives_startup_reopen() {
        let root = tempfile::tempdir().unwrap();
        let url = format!("sqlite:{}", root.path().join("m310.db").display());
        let pool = super::connect_startup(&url).await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_authorized) VALUES ('m310','Synthetic','.','synthetic',0,0,0)")
            .execute(&pool).await.unwrap();
        crate::agent::set_session_delivery_authorized(&pool, "m310", true).await;
        assert!(crate::agent::fetch_session_delivery_authorized(&pool, "m310").await);
        pool.close().await;

        let reopened = super::connect_startup(&url).await.unwrap();
        assert!(crate::agent::fetch_session_delivery_authorized(&reopened, "m310").await,
            "create_and_send 的结构化授权必须跨重启、恢复和续接保留");
        let contract = crate::agent::with_persisted_delivery_authorization(
            crate::agent::decide_chat_contract(None, "继续原任务"),
            crate::agent::fetch_session_delivery_authorized(&reopened, "m310").await,
        );
        assert_eq!(contract.capability, crate::agent::TurnCapability::Deliver);
        reopened.close().await;
    }

    #[tokio::test]
    async fn m185_empty_database_can_admit_and_replay_new_turn() {
        let root = tempfile::tempdir().unwrap();
        let url = format!("sqlite:{}", root.path().join("fresh.db").display());
        let pool = storage::db::connect(&url).await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at) VALUES ('fresh','Synthetic','.','synthetic',0,0)").execute(&pool).await.unwrap();
        crate::commands::chat::admit_headless_chat_turn(&pool, "fresh", "合成首回合").await.unwrap();
        let history = storage::load_agent_history(&pool, "fresh").await.unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].content, "合成首回合");
        assert_eq!((history[0].seq, history[0].revision), (Some(1), 1));
        pool.close().await;
    }

    #[tokio::test]
    async fn m185_checksum_mismatch_repairs_sequence_before_chat_history() {
        check_upgrade(false).await;
    }

    #[tokio::test]
    async fn m185_partial_mem_a_install_is_repaired_without_renumbering() {
        check_upgrade(true).await;
    }

    async fn check_upgrade(partial: bool) {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("legacy.db");
        let url = format!("sqlite:{}", path.display());
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1)
            .connect_with(url.parse::<sqlx::sqlite::SqliteConnectOptions>().unwrap().create_if_missing(true))
            .await.unwrap();
        sqlx::raw_sql(LEGACY_PRE_MEM_A_SQL).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO sessions (id,title,cwd,model_id,created_at,updated_at) VALUES ('s','Synthetic','.','synthetic',0,0)").execute(&pool).await.unwrap();
        for (id, time) in [("later", 2), ("first", 1), ("tied", 1)] {
            sqlx::query("INSERT INTO messages (id,session_id,role,content,created_at) VALUES (?,'s','user','synthetic',?)").bind(id).bind(time).execute(&pool).await.unwrap();
        }
        if partial {
            sqlx::raw_sql("ALTER TABLE messages ADD COLUMN seq INTEGER; UPDATE messages SET seq=1 WHERE id='first';").execute(&pool).await.unwrap();
        }
        pool.close().await;
        for _ in 0..2 {
            let pool = storage::db::connect(&url).await.unwrap();
            let history = storage::load_agent_history(&pool, "s").await.unwrap();
            assert_eq!(history.iter().map(|m| (m.id.as_str(), m.seq, m.revision)).collect::<Vec<_>>(), vec![("first",Some(1),1),("tied",Some(2),1),("later",Some(3),1)]);
            pool.close().await;
        }
        let pool = storage::db::connect(&url).await.unwrap();
        let admitted = crate::commands::chat::admit_headless_chat_turn(&pool, "s", "合成新回合").await.unwrap();
        assert_eq!(admitted.objective.session_id.as_deref(), Some("s"));
        let history = storage::load_agent_history(&pool, "s").await.unwrap();
        assert_eq!(history.last().unwrap().content, "合成新回合");
        assert_eq!(history.last().unwrap().seq, Some(4));
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('reply','s','assistant','synthetic reply',3)").execute(&pool).await.unwrap();
        sqlx::query("UPDATE messages SET content='edited reply' WHERE id='reply'").execute(&pool).await.unwrap();
        let reply: (i64,i64) = sqlx::query_as("SELECT seq,revision FROM messages WHERE id='reply'").fetch_one(&pool).await.unwrap();
        assert_eq!(reply, (5,2));
        for table in ["feature_flags", "assembly_manifests"] {
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?").bind(table).fetch_one(&pool).await.unwrap();
            assert_eq!(count,1);
        }
        pool.close().await;
    }
}
