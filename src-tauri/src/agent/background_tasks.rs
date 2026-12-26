// SPDX-License-Identifier: Apache-2.0
//! CF-BG 阶段 1 — 会话级后台命令（R1 后台命令与唤醒、R3 管理与上限、R4 与前台同权限）。
//!
//! 规格：`docs/specs/feature-specs/session-background-tasks.md`。
//!
//! 这一层刻意不依赖 Tauri：进程启动、监视、对账、上限、进程树回收都是纯 Rust，
//! 需要应用的装配（数据目录、唤醒入队）由调用方注入，因此 headless 测试可以覆盖
//! 真实进程与真实 SQLite，而不是 mock。

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::Duration;

use crate::util::no_window::NoWindow;
use serde::{Deserialize, Serialize};
use sqlx::{Row, SqlitePool};

/// D6：每会话并发后台任务上限。
pub const MAX_RUNNING_PER_SESSION: i64 = 3;
/// D6：全局并发后台任务上限。
pub const MAX_RUNNING_GLOBAL: i64 = 8;
/// D6：单任务最长时长（3 小时）。
pub const MAX_TASK_SECS: u64 = 10_800;
/// 默认单任务时长。
pub const DEFAULT_TASK_SECS: u64 = 1_800;
/// 唤醒文本里输出尾部的上限（D2 / Payload Harness）。
pub const WAKE_OUTPUT_LIMIT: usize = 2_000;
/// `background_task_output` 返回的输出上限。
pub const OUTPUT_TOOL_LIMIT: usize = 20_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Running,
    Exited,
    Failed,
    TimedOut,
    Stopped,
    Lost,
}

impl TaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Exited => "exited",
            Self::Failed => "failed",
            Self::TimedOut => "timed_out",
            Self::Stopped => "stopped",
            Self::Lost => "lost",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "running" => Self::Running,
            "exited" => Self::Exited,
            "failed" => Self::Failed,
            "timed_out" => Self::TimedOut,
            "stopped" => Self::Stopped,
            "lost" => Self::Lost,
            _ => return None,
        })
    }

    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Running)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskSource {
    AgentDecided,
    UserRequested,
}

impl TaskSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AgentDecided => "agent_decided",
            Self::UserRequested => "user_requested",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value {
            "user_requested" => Self::UserRequested,
            _ => Self::AgentDecided,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackgroundTask {
    pub id: String,
    pub session_id: String,
    pub root_turn_id: Option<String>,
    pub command: String,
    pub cwd: String,
    pub source: TaskSource,
    pub status: TaskStatus,
    pub exit_code: Option<i32>,
    pub pid: Option<u32>,
    pub process_started_at: Option<String>,
    pub output_path: String,
    pub created_at: i64,
    pub finished_at: Option<i64>,
    pub timeout_sec: u64,
    pub wake_state: String,
}

impl BackgroundTask {
    pub fn is_terminal(&self) -> bool {
        self.status.is_terminal()
    }
}

pub struct StartRequest {
    pub session_id: String,
    pub root_turn_id: Option<String>,
    pub cwd: PathBuf,
    pub output_dir: PathBuf,
    pub command: String,
    pub source: TaskSource,
    pub timeout_sec: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct Started {
    pub id: String,
    pub pid: Option<u32>,
    pub output_path: String,
}

// ── store ────────────────────────────────────────────────────────────────────

pub async fn ensure_schema(pool: &SqlitePool) -> sqlx::Result<()> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS background_tasks (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            root_turn_id TEXT,
            command TEXT NOT NULL,
            cwd TEXT NOT NULL,
            source TEXT NOT NULL,
            status TEXT NOT NULL,
            exit_code INTEGER,
            pid INTEGER,
            process_started_at TEXT,
            output_path TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            finished_at INTEGER,
            timeout_sec INTEGER NOT NULL,
            wake_state TEXT NOT NULL DEFAULT 'none'
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_background_tasks_session ON background_tasks(session_id, status)",
    )
    .execute(pool)
    .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_background_tasks_status ON background_tasks(status)")
        .execute(pool)
        .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_background_tasks_wake ON background_tasks(wake_state)")
        .execute(pool)
        .await?;
    // M304/R4：后台任务时间与应用其余持久状态统一使用 epoch milliseconds。
    // 旧版本曾写入秒值，启动时幂等归一化，避免 UI 显示到 1970 年并修复
    // liveness deadline 的单位比较。
    // Only convert plausible legacy epoch seconds. Normalize each column
    // independently: a legacy task may have been settled by a newer process.
    sqlx::query(
        "UPDATE background_tasks
            SET created_at=CASE WHEN created_at BETWEEN 1000000000 AND 99999999999 THEN created_at*1000 ELSE created_at END,
                finished_at=CASE WHEN finished_at BETWEEN 1000000000 AND 99999999999 THEN finished_at*1000 ELSE finished_at END
          WHERE created_at BETWEEN 1000000000 AND 99999999999
             OR finished_at BETWEEN 1000000000 AND 99999999999",
    )
    .execute(pool)
    .await?;
    Ok(())
}

fn row_to_task(row: &sqlx::sqlite::SqliteRow) -> BackgroundTask {
    let status: String = row.get("status");
    let source: String = row.get("source");
    let exit_code: Option<i64> = row.get("exit_code");
    let pid: Option<i64> = row.get("pid");
    let timeout_sec: i64 = row.get("timeout_sec");
    BackgroundTask {
        id: row.get("id"),
        session_id: row.get("session_id"),
        root_turn_id: row.get("root_turn_id"),
        command: row.get("command"),
        cwd: row.get("cwd"),
        source: TaskSource::parse(&source),
        status: TaskStatus::parse(&status).unwrap_or(TaskStatus::Lost),
        exit_code: exit_code.map(|code| code as i32),
        pid: pid.map(|pid| pid as u32),
        process_started_at: row.get("process_started_at"),
        output_path: row.get("output_path"),
        created_at: row.get("created_at"),
        finished_at: row.get("finished_at"),
        timeout_sec: timeout_sec.max(0) as u64,
        wake_state: row.get("wake_state"),
    }
}

pub async fn get(pool: &SqlitePool, id: &str) -> Result<Option<BackgroundTask>, String> {
    ensure_schema(pool).await.map_err(|error| error.to_string())?;
    let row = sqlx::query("SELECT * FROM background_tasks WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(|error| error.to_string())?;
    Ok(row.as_ref().map(row_to_task))
}

pub async fn list_session(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<Vec<BackgroundTask>, String> {
    ensure_schema(pool).await.map_err(|error| error.to_string())?;
    let rows = sqlx::query(
        "SELECT * FROM background_tasks WHERE session_id = ? ORDER BY created_at DESC, id",
    )
    .bind(session_id)
    .fetch_all(pool)
    .await
    .map_err(|error| error.to_string())?;
    Ok(rows.iter().map(row_to_task).collect())
}

async fn running_rows(pool: &SqlitePool) -> Result<Vec<BackgroundTask>, String> {
    let rows = sqlx::query("SELECT * FROM background_tasks WHERE status = 'running' ORDER BY created_at")
        .fetch_all(pool)
        .await
        .map_err(|error| error.to_string())?;
    Ok(rows.iter().map(row_to_task).collect())
}

/// D6：上限判断。超限时返回一句可直接展示给用户的错误，不创建任何行。
async fn admit(pool: &SqlitePool, session_id: &str) -> Result<(), String> {
    let running = running_rows(pool).await?;
    let session_running = running
        .iter()
        .filter(|task| task.session_id == session_id)
        .count();
    if session_running as i64 >= MAX_RUNNING_PER_SESSION {
        return Err(format!(
            "本会话已有 {session_running} 个后台任务在运行，达到单会话上限 {MAX_RUNNING_PER_SESSION}。\
             先等其中一个结束（结束后会自动唤醒本会话），或用 background_task_stop 停掉不用的任务。"
        ));
    }
    if running.len() as i64 >= MAX_RUNNING_GLOBAL {
        return Err(format!(
            "当前共有 {} 个后台任务在运行，达到全局上限 {MAX_RUNNING_GLOBAL}。\
             请先结束其中一个后台任务再启动新的。",
            running.len()
        ));
    }
    Ok(())
}

pub fn validate_timeout(timeout_sec: Option<u64>) -> Result<u64, String> {
    let timeout = timeout_sec.unwrap_or(DEFAULT_TASK_SECS);
    if timeout == 0 {
        return Err("timeout_sec 必须大于 0。".to_string());
    }
    if timeout > MAX_TASK_SECS {
        return Err(format!(
            "timeout_sec={timeout} 超过单任务最长时长上限 {MAX_TASK_SECS} 秒（3 小时）。\
             需要更长时间的等待时，请用多个短任务接续，或让命令自己带截止时间。"
        ));
    }
    Ok(timeout)
}

async fn settle(
    pool: &SqlitePool,
    id: &str,
    status: TaskStatus,
    exit_code: Option<i32>,
    _notify: bool,
) -> bool {
    let now = now_millis();
    let result = sqlx::query("UPDATE background_tasks SET status=?,exit_code=?,finished_at=?,wake_state='none' WHERE id=? AND status='running'")
        .bind(status.as_str()).bind(exit_code).bind(now).bind(id)
        .execute(pool).await.map(|result| result.rows_affected() != 0);
    match result {
        Ok(done) => done,
        Err(error) => { tracing::warn!(task = id, %error, "background task settlement failed"); false }
    }
}

// ── 输出与唤醒文本 ────────────────────────────────────────────────────────────

/// 读取输出尾部：保留最后 `limit` 字节，但不切坏多字节字符。
pub fn output_tail(path: &Path, limit: usize) -> String {
    let Ok(bytes) = std::fs::read(path) else {
        return String::new();
    };
    // Decode before truncating: a raw byte offset may split CP936 characters.
    let text = crate::util::command_env::decode_output(&bytes);
    let mut start = text.len().saturating_sub(limit);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let mut tail = text[start..].to_owned();
    #[cfg(windows)]
    {
        let shell = crate::util::command_env::shell_invocation("");
        tail.push_str(crate::util::command_env::shell_failure_hint(shell.program, &text));
    }
    tail
}

fn status_sentence(task: &BackgroundTask) -> String {
    match task.status {
        TaskStatus::Exited => match task.exit_code {
            Some(code) => format!("退出码 {code}"),
            None => "退出码未知".to_string(),
        },
        TaskStatus::Failed => match task.exit_code {
            Some(code) => format!("失败，退出码 {code}"),
            None => "失败（退出码未知）".to_string(),
        },
        TaskStatus::TimedOut => format!("超时（{} 秒上限已到，进程树已结束）", task.timeout_sec),
        TaskStatus::Stopped => "被停止".to_string(),
        TaskStatus::Lost => "后台任务因应用重启中断，请核对事实后继续（原进程已丢失，无法确认结果）".to_string(),
        TaskStatus::Running => "仍在运行".to_string(),
    }
}

/// D2：唤醒文本的固定形状——任务 id + 结局 + 输出尾部 + 输出文件。
pub fn wake_text(task: &BackgroundTask) -> String {
    let tail = output_tail(Path::new(&task.output_path), WAKE_OUTPUT_LIMIT);
    let mut text = format!(
        "后台任务 {} 已结束：{}。\n命令：{}\ncwd：{}\n",
        task.id,
        status_sentence(task),
        task.command,
        task.cwd
    );
    if tail.trim().is_empty() {
        text.push_str("输出尾部：（无输出）\n");
    } else {
        text.push_str("输出尾部：\n");
        text.push_str(tail.trim_end());
        text.push('\n');
    }
    text.push_str(&format!("完整输出：{}", task.output_path));
    text
}

// ── 平台进程操作 ──────────────────────────────────────────────────────────────

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0)
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(unix)]
fn shell_invocation(command: &str) -> (String, Vec<String>) {
    let program = if Path::new("/bin/sh").exists() {
        "/bin/sh".to_string()
    } else {
        "sh".to_string()
    };
    (program, vec!["-c".to_string(), command.to_string()])
}

#[cfg(windows)]
fn shell_invocation(command: &str) -> (String, Vec<String>) {
    let shell = crate::util::command_env::shell_invocation(command);
    (shell.program.to_string(), shell.args)
}

/// 进程启动时间的可比对标记；取不到时返回 None（对账必须落到 lost，不猜 running）。
#[cfg(target_os = "macos")]
pub fn process_start_marker(pid: u32) -> Option<String> {
    let output = std::process::Command::new("/bin/ps")
        .no_window()
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!text.is_empty()).then_some(text)
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn process_start_marker(pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let tail = &stat[stat.rfind(')')? + 1..];
    // 字段 3 = state，所以字段 22（starttime）在切片后的索引 19。
    tail.split_whitespace().nth(19).map(|value| value.to_string())
}

#[cfg(windows)]
fn windows_process_identity(pid: u32) -> Option<(String, bool)> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, FILETIME},
        System::Threading::{GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    };
    // SAFETY: 只以查询权限打开进程；所有输出指针均为有效局部变量，句柄在返回前关闭。
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut created: FILETIME = std::mem::zeroed();
        let mut exited: FILETIME = std::mem::zeroed();
        let mut kernel: FILETIME = std::mem::zeroed();
        let mut user: FILETIME = std::mem::zeroed();
        let mut code = 0;
        let times_ok = GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) != 0;
        let exit_ok = GetExitCodeProcess(handle, &mut code) != 0;
        CloseHandle(handle);
        if !times_ok || !exit_ok {
            return None;
        }
        let ticks = ((created.dwHighDateTime as u64) << 32) | created.dwLowDateTime as u64;
        // .NET DateTime ticks（原持久化格式）与 FILETIME 的纪元差，保留旧记录兼容性。
        Some(((ticks + 504_911_232_000_000_000).to_string(), code == 259))
    }
}

#[cfg(windows)]
pub fn process_start_marker(pid: u32) -> Option<String> {
    windows_process_identity(pid).and_then(|(marker, live)| live.then_some(marker))
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    // SAFETY: kill(pid, 0) 只做存在性与权限探测，不发送信号。
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

#[cfg(windows)]
fn process_alive(pid: u32) -> bool {
    windows_process_identity(pid).is_some_and(|(_, live)| live)
}

#[cfg(unix)]
fn signal_process_group(pid: u32, signal: i32) {
    // 负 pid = 整个进程组（启动时 process_group(0) 使 pgid == pid）。
    // SAFETY: 只向本任务创建的进程组发信号。
    unsafe {
        libc::kill(-(pid as i32), signal);
    }
}

#[cfg(unix)]
fn process_group_alive(pid: u32) -> bool {
    // SAFETY: 与上面同理，只是存在性探测。
    unsafe { libc::kill(-(pid as i32), 0) == 0 }
}

#[cfg(windows)]
fn signal_process_group(pid: u32, _signal: i32) {
    let _ = std::process::Command::new("taskkill")
        .no_window()
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .output();
}

#[cfg(windows)]
fn process_group_alive(pid: u32) -> bool {
    process_alive(pid)
}

/// D5：先 SIGTERM，再有界等待，仍在则 SIGKILL；Windows 用 `taskkill /T /F`。
pub async fn terminate_tree(pid: u32) {
    #[cfg(unix)]
    {
        signal_process_group(pid, libc::SIGTERM);
        for _ in 0..30 {
            if !process_group_alive(pid) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        signal_process_group(pid, libc::SIGKILL);
        for _ in 0..10 {
            if !process_group_alive(pid) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    #[cfg(windows)]
    {
        signal_process_group(pid, 0);
        for _ in 0..20 {
            if !process_group_alive(pid) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

// ── 启动 / 监视 ───────────────────────────────────────────────────────────────

/// 步骤 1：分类与上限。任何一步失败都不落库、不 spawn（R4 + D6）。
pub fn preflight(command: &str, timeout_sec: Option<u64>) -> Result<u64, String> {
    if let crate::tools::shell_policy::ShellCommandPolicy::Deny { reason } =
        crate::tools::shell_policy::classify_command(command)
    {
        return Err(format!(
            "后台命令被拒绝（与前台 bash 同一份分类规则）：{reason}"
        ));
    }
    validate_timeout(timeout_sec)
}

pub async fn start(pool: &SqlitePool, request: StartRequest) -> Result<Started, String> {
    ensure_schema(pool).await.map_err(|error| error.to_string())?;
    let timeout_sec = preflight(&request.command, request.timeout_sec)?;
    admit(pool, &request.session_id).await?;

    std::fs::create_dir_all(&request.output_dir).map_err(|error| error.to_string())?;
    let id = format!("bg-{}", uuid::Uuid::new_v4().simple());
    let output_path = request.output_dir.join(format!("{id}.log"));
    let output_file = std::fs::File::create(&output_path).map_err(|error| error.to_string())?;
    let cwd_text = request.cwd.to_string_lossy().to_string();
    let created_at = now_millis();

    // 先落库再 spawn：进程存在时一定有记录。
    sqlx::query(
        "INSERT INTO background_tasks
            (id, session_id, root_turn_id, command, cwd, source, status, exit_code, pid,
             process_started_at, output_path, created_at, finished_at, timeout_sec, wake_state)
         VALUES (?, ?, ?, ?, ?, ?, 'running', NULL, NULL, NULL, ?, ?, NULL, ?, 'none')",
    )
    .bind(&id)
    .bind(&request.session_id)
    .bind(&request.root_turn_id)
    .bind(&request.command)
    .bind(&cwd_text)
    .bind(request.source.as_str())
    .bind(output_path.to_string_lossy().to_string())
    .bind(created_at)
    .bind(timeout_sec as i64)
    .execute(pool)
    .await
    .map_err(|error| error.to_string())?;

    let (program, args) = shell_invocation(&request.command);
    // M224/R3：后台任务与前台 bash 共用同一个沙箱入口，不允许一个在沙箱内、
    // 一个在沙箱外。沙箱不可用时退回审批路径（spawn 前已被网关放行）。
    let (program, args, _sandbox) =
        crate::agent::trusted_sandbox::wrap_command(&request.cwd, None, &program, &args);
    let mut command = tokio::process::Command::new(&program).no_window();
    command
        .args(&args)
        .current_dir(&request.cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(
            output_file.try_clone().map_err(|error| error.to_string())?,
        ))
        .stderr(std::process::Stdio::from(output_file))
        .kill_on_drop(false);
    crate::util::command_env::apply_noninteractive(&mut command);
    crate::util::command_env::apply_developer_path(&mut command);
    // D5：独立进程组，停止/超时才能杀整棵树。
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.as_std_mut().process_group(0);
    }

    let child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let _ = settle(pool, &id, TaskStatus::Failed, None, true).await;
            return Err(format!("后台命令启动失败：{error}"));
        }
    };
    let pid = child.id();
    #[cfg(windows)]
    let job = match child.raw_handle()
        .ok_or_else(|| std::io::Error::other("missing child process handle"))
        .and_then(crate::util::command_activity::attach_job) {
        Ok(job) => job,
        Err(error) => {
            let mut child = child;
            let _ = child.kill().await;
            settle(pool, &id, TaskStatus::Failed, None, true).await;
            return Err(format!("后台命令无法加入 Job Object，已停止：{error}"));
        }
    };
    let marker = pid.and_then(process_start_marker);
    if let Some(pid) = pid {
        let _ = sqlx::query("UPDATE background_tasks SET pid = ?, process_started_at = ? WHERE id = ?")
            .bind(pid as i64)
            .bind(marker)
            .bind(&id)
            .execute(pool)
            .await;
    }

    tokio::spawn(monitor_child(
        pool.clone(),
        id.clone(),
        child,
        pid,
        Duration::from_secs(timeout_sec),
        output_path.clone(),
        #[cfg(windows)]
        job,
    ));

    Ok(Started {
        id,
        pid,
        output_path: output_path.to_string_lossy().to_string(),
    })
}

async fn monitor_child(
    pool: SqlitePool,
    id: String,
    mut child: tokio::process::Child,
    pid: Option<u32>,
    timeout: Duration,
    output_path: PathBuf,
    #[cfg(windows)] job: crate::util::command_activity::JobGuard,
) {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut tick = tokio::time::interval(Duration::from_millis(200));
    loop {
        tokio::select! {
            result = child.wait() => {
                let code = result.ok().and_then(|status| status.code());
                let tail = output_tail(&output_path, 4096);
                if crate::util::command_env::waiting_for_input(&tail) {
                    append_input_notice(&output_path);
                    settle(&pool, &id, TaskStatus::Failed, code, true).await;
                } else {
                    settle(&pool, &id, if code == Some(0) { TaskStatus::Exited } else { TaskStatus::Failed }, code, true).await;
                }
                return;
            }
            _ = tick.tick() => {
                let stopped = get(&pool, &id).await.ok().flatten().is_some_and(|task| task.status == TaskStatus::Stopped);
                let input = crate::util::command_env::waiting_for_input(&output_tail(&output_path, 4096));
                let timed_out = tokio::time::Instant::now() >= deadline;
                if !stopped && !input && !timed_out { continue; }
                #[cfg(windows)]
                drop(job);
                if let Some(pid) = pid { terminate_tree(pid).await; }
                let _ = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
                if input { append_input_notice(&output_path); }
                let status = if stopped { TaskStatus::Stopped } else if input { TaskStatus::Failed } else { TaskStatus::TimedOut };
                settle(&pool, &id, status, None, true).await;
                return;
            }
        }
    }
}

fn append_input_notice(path: &Path) {
    use std::io::Write;
    if let Ok(mut log) = std::fs::OpenOptions::new().append(true).open(path) {
        let _ = writeln!(log, "\n{}", crate::util::command_env::INPUT_REQUIRED_MESSAGE);
    }
}

// ── 对账（重启后） ────────────────────────────────────────────────────────────

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReconcileReport {
    pub resumed: usize,
    pub finished: usize,
    pub lost: usize,
}

enum Verdict {
    Live,
    Dead,
    Unknown,
}

fn verdict_for(task: &BackgroundTask) -> Verdict {
    let (Some(pid), Some(recorded)) = (task.pid, task.process_started_at.as_deref()) else {
        return Verdict::Unknown;
    };
    match process_start_marker(pid) {
        Some(current) if current == recorded => Verdict::Live,
        Some(_) => Verdict::Unknown, // pid 被复用：不是同一个进程
        None => {
            if process_alive(pid) {
                Verdict::Unknown
            } else {
                Verdict::Dead
            }
        }
    }
}

async fn settle_restart_lost(pool: &SqlitePool, task: &BackgroundTask) -> Result<bool, String> {
    let done = sqlx::query(
        "UPDATE background_tasks SET status='lost',exit_code=NULL,finished_at=?,wake_state='none'
          WHERE id=? AND status='running'",
    )
    .bind(now_millis())
    .bind(&task.id)
    .execute(pool)
    .await
    .map_err(|error| error.to_string())?;
    Ok(done.rows_affected() == 1)
}

/// D4：启动对账。幂等——重复执行只做"running → 终态"的单向转换。
pub async fn reconcile(pool: &SqlitePool) -> Result<ReconcileReport, String> {
    ensure_schema(pool).await.map_err(|error| error.to_string())?;
    let mut report = ReconcileReport::default();
    for task in running_rows(pool).await? {
        match verdict_for(&task) {
            Verdict::Live => {
                report.resumed += 1;
                tokio::spawn(watch_orphan(pool.clone(), task));
            }
            Verdict::Dead => {
                // M168/R1：输出文件不是退出收据，重启后已死进程按 lost 结算。
                if settle_restart_lost(pool, &task).await? {
                    report.lost += 1;
                }
            }
            Verdict::Unknown => {
                if settle_restart_lost(pool, &task).await? {
                    report.lost += 1;
                }
            }
        }
    }
    Ok(report)
}

/// 已确认仍在运行的孤儿：轮询到它消失或超时，然后补写终态并发唤醒。
async fn watch_orphan(pool: SqlitePool, task: BackgroundTask) {
    let Some(pid) = task.pid else {
        settle(&pool, &task.id, TaskStatus::Lost, None, true).await;
        return;
    };
    let deadline = tokio::time::Instant::now()
        + Duration::from_secs(task.timeout_sec.max(1));
    loop {
        if !process_alive(pid) {
            // After restart we can observe disappearance, not an exit receipt.
            // A log file may contain partial output from a failed/lost process.
            settle(&pool, &task.id, TaskStatus::Lost, None, true).await;
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            terminate_tree(pid).await;
            settle(&pool, &task.id, TaskStatus::TimedOut, None, true).await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

// ── 停止 / 会话回收 ──────────────────────────────────────────────────────────

/// R3：按 task_id 停止；杀整个进程树，终态 `stopped`。
pub async fn stop(pool: &SqlitePool, session_id: &str, id: &str) -> Result<BackgroundTask, String> {
    let task = get(pool, id)
        .await?
        .ok_or_else(|| format!("后台任务 {id} 不存在。"))?;
    if task.session_id != session_id {
        return Err(format!("后台任务 {id} 不属于本会话，不能从本会话停止。"));
    }
    if task.status.is_terminal() {
        return Ok(task);
    }
    // 先认领终态再杀进程树：否则监视任务会先把信号退出记成 failed，
    // 用户点"停止"的任务就永远显示成失败（真机上是可见的错误状态）。
    if !settle(pool, &task.id, TaskStatus::Stopped, None, true).await {
        return get(pool, id)
            .await?
            .ok_or_else(|| format!("后台任务 {id} 在停止后消失。"));
    }
    if let Some(pid) = task.pid {
        terminate_tree(pid).await;
    }
    get(pool, id)
        .await?
        .ok_or_else(|| format!("后台任务 {id} 在停止后消失。"))
}

/// R3 / R2：会话被停止/结案时回收全部后台任务与定时唤醒，不再发唤醒。
pub async fn reclaim_session(pool: &SqlitePool, session_id: &str) -> usize {
    if ensure_schema(pool).await.is_err() {
        return 0;
    }
    let mut reclaimed = 0;
    for task in running_rows(pool).await.unwrap_or_default() {
        if task.session_id != session_id {
            continue;
        }
        // 同上：先认领终态，再杀进程树。
        if !settle(pool, &task.id, TaskStatus::Stopped, None, false).await {
            continue;
        }
        if let Some(pid) = task.pid {
            terminate_tree(pid).await;
        }
        reclaimed += 1;
    }
    reclaimed
}

// ── R5：结束回合前的唤醒源门禁查询 ────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeSourceCover {
    pub running_tasks: usize,
    pub pending_wakeups: usize,
    /// M197/R2：系统按有界心跳（≥180s、遵守 GitHub 配额）观测的 PR/CI 事项。
    /// 它本身就是 durable 唤醒源——心跳会把它推进到「合并/检查全绿/失败」，
    /// 因此不能把「刚开完 PR 的正常等待」判成无源等待。
    pub external_observations: usize,
}

impl WakeSourceCover {
    pub fn is_covered(&self) -> bool {
        self.running_tasks + self.pending_wakeups + self.external_observations > 0
    }

    /// 缺唤醒源时给 agent 的一句可执行提示（不针对用户、不进对话）。
    pub fn missing_hint(&self) -> Option<String> {
        if self.is_covered() {
            return None;
        }
        Some(
            "请在当前回合等待交付结果；GitHub 查询间隔至少 180 秒。到达等待上限时，报告最后确认的状态，不要承诺本轮结束后自动接续。"
                .to_string(),
        )
    }
}

/// R5 / D11：本会话当前的唤醒源（运行中的后台任务 + 待触发的定时唤醒）。
pub async fn wake_source_cover(pool: &SqlitePool, session_id: &str) -> WakeSourceCover {
    let pending_wakeups = sqlx::query_scalar::<_, i64>("SELECT EXISTS(SELECT 1 FROM queued_dispatch_messages WHERE session_id=? AND client_message_id LIKE 'local-store-retry:%' AND status IN ('queued','delivering'))")
        .bind(session_id).fetch_one(pool).await.unwrap_or(0) as usize;
    let task_present: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='background_tasks')")
        .fetch_one(pool).await.unwrap_or(false);
    if !task_present {
        let external_observations = usize::from(crate::tools::delivery::pr_observation_pending(pool, session_id).await.unwrap_or(false));
        return WakeSourceCover { running_tasks: 0, pending_wakeups, external_observations };
    }
    let running_tasks: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM background_tasks WHERE session_id = ? AND status = 'running'",
    )
    .bind(session_id)
    .fetch_one(pool)
    .await
    .unwrap_or(0);
    // A receipt for another PR cannot keep a wait alive. A read-only
    // observation also needs its current objective and owner, even on a
    // machine that already has background tasks.
    let external_observations = if ensure_external_table(pool).await.is_ok() {
        let current = crate::tools::delivery::pr_observation_pending(pool,session_id).await.unwrap_or(false);
        let has_deadline:bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('thin_external_observations') WHERE name='next_check_at')"
        ).fetch_one(pool).await.unwrap_or(false);
        let legacy = if has_deadline {" AND x.next_check_at=0"} else {""};
        let covered:bool = current || sqlx::query_scalar(&format!(
            "SELECT EXISTS(SELECT 1 FROM thin_external_observations x JOIN thin_delivery_refs f
             ON x.session_id=f.session_id AND x.pr_number=f.pr_number AND x.ceiling=f.ceiling
             WHERE x.session_id=? AND x.completed_reason IS NULL{legacy})"
        )).bind(session_id).fetch_one(pool).await.unwrap_or(false);
        i64::from(covered)
    } else {0};
    WakeSourceCover {
        running_tasks: running_tasks.max(0) as usize,
        pending_wakeups,
        external_observations: external_observations.max(0) as usize,
    }
}

/// M197/R2：观测表由 thin_derive 建立；这里只读，不存在就当没有源。
async fn ensure_external_table(pool: &SqlitePool) -> sqlx::Result<()> {
    let exists: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='thin_external_observations'",
    )
    .fetch_one(pool)
    .await?;
    if exists == 0 {
        return Err(sqlx::Error::RowNotFound);
    }
    Ok(())
}

/// R5：只约束仍有外部等待的回合，不改变 objective 或交付状态。
pub async fn external_wait_completion_hint(
    pool: &SqlitePool,
    session_id: &str,
    external_wait_pending: bool,
) -> Option<String> {
    if !external_wait_pending {
        return None;
    }
    wake_source_cover(pool, session_id).await.missing_hint()
}

// ── 应用装配（非测试构建） ────────────────────────────────────────────────────

/// 后台任务输出目录：应用数据目录内，绝不写工作区。
#[cfg(not(test))]
pub fn background_dir(app: &tauri::AppHandle) -> PathBuf {
    use tauri::Manager;
    app.path()
        .app_data_dir()
        .map(|dir| dir.join("background-tasks"))
        .unwrap_or_else(|_| std::env::temp_dir().join("codefactory-background-tasks"))
}

/// 启动对账 + 唤醒投递循环。应用启动时调用一次。
#[cfg(not(test))]
pub fn start_runtime(app: tauri::AppHandle) {
    tauri::async_runtime::spawn(async move {
        use tauri::Manager;
        let pool = {
            let state = app.state::<crate::AppState>();
            let pool = state.db.read().await.clone();
            pool
        };
        if let Err(error) = ensure_schema(&pool).await {
            tracing::warn!(%error, "background task schema unavailable");
            return;
        }
        // M205：对账含进程恢复/外部观测，不能成为首次到期扫描的前置屏障。
        let reconcile_pool = pool.clone();
        tauri::async_runtime::spawn(async move {
            match reconcile(&reconcile_pool).await {
                Ok(report) => tracing::info!(resumed = report.resumed, finished = report.finished, lost = report.lost, "background task reconcile finished"),
                Err(error) => tracing::warn!(%error, "background task reconcile failed"),
            }
        });
        let queue_pool = pool.clone();
        let queue_app = app.clone();
        tauri::async_runtime::spawn(async move {
            use futures_util::{stream, StreamExt};
            if let Err(error) = crate::commands::queued_delivery::restore_interrupted_claims(&queue_pool).await {
                tracing::warn!(%error, "queued dispatch restart recovery failed");
            }
            loop {
                if let Err(error) = crate::commands::pm_runtime::retry_worker_wakeups(&queue_pool).await {
                    tracing::warn!(%error, "PM worker notification deferred");
                }
                match crate::commands::queued_delivery::sessions_with_pending(&queue_pool).await {
                    Ok(sessions) => stream::iter(sessions).for_each_concurrent(8, |session| {
                        let db = &queue_pool;
                        let app = queue_app.clone();
                        async move {
                            if let Err(error) = crate::commands::chat::deliver_queued_head(app, db, &session).await {
                                tracing::warn!(%error, %session, "queued dispatch admission deferred");
                            }
                        }
                    }).await,
                    Err(error) => tracing::warn!(%error, "queued dispatch scan failed"),
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
    });
}

/// 测试构建不装配运行时（headless 测试直接调用 reconcile/drain）。
#[cfg(test)]
pub fn start_runtime(_app: tauri::AppHandle) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex as StdMutex};

    #[test]
    fn m143_background_log_decodes_chinese_at_character_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("output.log");
        std::fs::write(&path, "prefix中文🙂").unwrap();
        assert_eq!(output_tail(&path, 4), "🙂");
        #[cfg(windows)]
        {
            std::fs::write(&path, [0xd6, 0xd0, 0xce, 0xc4]).unwrap();
            // Legacy bytes are tested deterministically independent of CI's ACP.
            assert_eq!(crate::util::command_env::decode_output_for_code_page(&std::fs::read(&path).unwrap(), 936), "中文");
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn m143_windows_background_chinese_and_legacy_parser_failure() {
        let pool = memory_pool().await;
        let dir = tempfile::tempdir().unwrap();
        let started = start(&pool, request("m143", dir.path(), "echo 中文", Some(30))).await.unwrap();
        let task = wait_terminal(&pool, &started.id, 40).await;
        assert_eq!(task.exit_code, Some(0));
        assert_eq!(output_tail(Path::new(&task.output_path), 1000).trim(), "中文");
        let inv = crate::util::command_env::windows_shell_invocation("echo first && echo second", false, true);
        let mut command = std::process::Command::new(inv.program).no_window();
        command.args(inv.args);
        let output = command.output().unwrap();
        assert!(!output.status.success());
        let text = crate::util::command_env::decode_output(&output.stderr);
        assert!(!text.contains('\u{fffd}'), "{text}");
        assert!(crate::util::command_env::shell_failure_hint("powershell.exe", &text).contains("5.1"));
    }

    async fn memory_pool() -> SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        ensure_schema(&pool).await.unwrap();
        pool
    }

    fn scratch_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cf-bg-{tag}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn request(session: &str, dir: &Path, command: &str, timeout_sec: Option<u64>) -> StartRequest {
        StartRequest {
            session_id: session.to_string(),
            root_turn_id: Some("turn-1".to_string()),
            cwd: dir.to_path_buf(),
            output_dir: dir.join("logs"),
            command: command.to_string(),
            source: TaskSource::AgentDecided,
            timeout_sec,
        }
    }

    async fn wait_terminal(pool: &SqlitePool, id: &str, secs: u64) -> BackgroundTask {
        let started = std::time::Instant::now();
        loop {
            let task = get(pool, id).await.unwrap().unwrap();
            if task.is_terminal() {
                return task;
            }
            assert!(
                started.elapsed().as_secs() < secs,
                "background task {id} never reached a terminal state"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    fn alive(pid: u32) -> bool {
        process_alive(pid)
    }

    #[tokio::test]
    async fn a_finished_task_persists_every_field_and_returns_exit_code_and_tail() {
    if crate::agent::trusted_sandbox::sandbox_application_refused() {
        eprintln!("skip: 沙箱内读不到沙箱外进程的启动标记；宿主侧仍全量执行");
        return;
    }
        let pool = memory_pool().await;
        let dir = scratch_dir("finish");
        let started = start(
            &pool,
            request("s1", &dir, "echo bg-tail-ok; echo second-line", None),
        )
        .await
        .unwrap();
        let task = wait_terminal(&pool, &started.id, 30).await;

        assert_eq!(task.status, TaskStatus::Exited);
        assert_eq!(task.exit_code, Some(0));
        assert_eq!(task.session_id, "s1");
        assert_eq!(task.command, "echo bg-tail-ok; echo second-line");
        assert_eq!(task.cwd, dir.to_string_lossy());
        assert!(task.pid.is_some());
        assert!(task.process_started_at.is_some(), "process start marker recorded");
        assert!(Path::new(&task.output_path).exists());
        assert!(task.created_at > 0);
        assert!(task.finished_at.is_some());
        assert_eq!(task.timeout_sec, DEFAULT_TASK_SECS);
        assert_eq!(task.source.as_str(), "agent_decided");

        assert_eq!(task.wake_state, "none");
        let tail = output_tail(Path::new(&task.output_path), OUTPUT_TOOL_LIMIT);
        assert!(tail.contains("bg-tail-ok"), "{tail}");
        assert!(tail.contains("second-line"), "{tail}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_failing_command_records_its_nonzero_exit_code() {
        let pool = memory_pool().await;
        let dir = scratch_dir("fail");
        let started = start(
            &pool,
            request("s1", &dir, "echo boom; exit 7", None),
        )
        .await
        .unwrap();
        let task = wait_terminal(&pool, &started.id, 30).await;
        assert_eq!(task.status, TaskStatus::Failed);
        assert_eq!(task.exit_code, Some(7));

        assert_eq!(task.wake_state, "none");
        let tail = output_tail(Path::new(&task.output_path), OUTPUT_TOOL_LIMIT);
        assert!(tail.contains("boom"), "{tail}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn start_returns_immediately_instead_of_waiting_for_the_command() {
        let pool = memory_pool().await;
        let dir = scratch_dir("nowait");
        let begin = std::time::Instant::now();
        let started = start(&pool, request("s1", &dir, "sleep 5", None))
            .await
            .unwrap();
        assert!(
            begin.elapsed() < Duration::from_secs(2),
            "background_task_start blocked for {:?}",
            begin.elapsed()
        );
        assert_eq!(
            get(&pool, &started.id).await.unwrap().unwrap().status,
            TaskStatus::Running
        );
        stop(&pool, "s1", &started.id).await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_task_past_its_timeout_is_killed_and_marked_timed_out() {
        let pool = memory_pool().await;
        let dir = scratch_dir("timeout");
        let started = start(&pool, request("s1", &dir, "sleep 60", Some(1)))
            .await
            .unwrap();
        let pid = started.pid.expect("pid recorded");
        let task = wait_terminal(&pool, &started.id, 20).await;
        assert_eq!(task.status, TaskStatus::TimedOut);
        assert!(!alive(pid), "timed out process tree must be gone");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_tail_keeps_the_end_without_splitting_a_multibyte_character() {
        let dir = scratch_dir("tail");
        let path = dir.join("out.log");
        let body: String = "汉".repeat(5_000);
        std::fs::write(&path, format!("{body}END")).unwrap();
        let tail = output_tail(&path, 101);
        assert!(tail.len() <= 101);
        assert!(tail.ends_with("END"));
        assert!(!tail.contains('\u{FFFD}'));
        assert!(tail.chars().all(|ch| ch == '汉' || ch.is_ascii()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 使用各平台真实 shell，并覆盖含空格、单引号的路径。
    fn grandchild_command(pid_file: &Path) -> String {
        let path = pid_file.to_string_lossy();
        #[cfg(unix)]
        {
            format!("sleep 60 & echo $! > '{}'; wait", path.replace('\'', "'\"'\"'"))
        }
        #[cfg(windows)]
        {
            format!(
                "$ErrorActionPreference = 'Stop'; $p = Start-Process -FilePath powershell -PassThru -ArgumentList '-NoProfile','-Command','Start-Sleep 180'; Set-Content -LiteralPath '{}' -Value $p.Id -Encoding Ascii; Wait-Process -Id $p.Id",
                path.replace('\'', "''")
            )
        }
    }

    #[tokio::test]
    async fn stop_kills_the_whole_process_tree_not_just_the_shell() {
        let pool = memory_pool().await;
        let dir = scratch_dir("tree space's");
        let child_pid_path = dir.join("child.pid");
        let started = start(
            &pool,
            request(
                "s1",
                &dir,
                &grandchild_command(&child_pid_path),
                None,
            ),
        )
        .await
        .unwrap();
        // Windows starts two PowerShell processes. Under the parallel CI suite,
        // startup can take longer than 10 s; wait for readiness, not a fixed sleep.
        let readiness_secs = if cfg!(windows) { 90 } else { 10 };
        let deadline = std::time::Instant::now() + Duration::from_secs(readiness_secs);
        let child_pid: u32 = loop {
            if let Some(pid) = std::fs::read_to_string(&child_pid_path)
                .ok().and_then(|text| text.trim().parse().ok())
            {
                break pid;
            }
            let task = get(&pool, &started.id).await.unwrap().unwrap();
            if task.is_terminal() || std::time::Instant::now() >= deadline {
                let output = output_tail(Path::new(&task.output_path), 2_000);
                let cleanup = stop(&pool, "s1", &started.id).await;
                let _ = std::fs::remove_dir_all(&dir);
                assert!(cleanup.is_ok(), "fixture cleanup failed: {cleanup:?}");
                panic!("grandchild PID never appeared: {:?}, exit {:?}, output: {output}", task.status, task.exit_code);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert!(alive(child_pid));

        let stopped = stop(&pool, "s1", &started.id).await.unwrap();
        assert_eq!(stopped.status, TaskStatus::Stopped);
        assert!(!alive(child_pid), "the grandchild must be killed with the tree");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_fourth_task_in_one_session_is_refused_with_a_readable_limit() {
        let pool = memory_pool().await;
        let dir = scratch_dir("per-session");
        let mut ids = Vec::new();
        for _ in 0..MAX_RUNNING_PER_SESSION {
            ids.push(start(&pool, request("s1", &dir, "sleep 60", None)).await.unwrap().id);
        }
        let error = start(&pool, request("s1", &dir, "sleep 60", None))
            .await
            .unwrap_err();
        assert!(error.contains("单会话上限"), "{error}");
        assert!(error.contains(&MAX_RUNNING_PER_SESSION.to_string()), "{error}");
        assert_eq!(list_session(&pool, "s1").await.unwrap().len() as i64, MAX_RUNNING_PER_SESSION);
        reclaim_session(&pool, "s1").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_global_limit_refuses_the_task_after_the_cap() {
        let pool = memory_pool().await;
        let dir = scratch_dir("global");
        for index in 0..(MAX_RUNNING_GLOBAL - 1) {
            // 每会话最多 3 个，所以按会话分散启动。
            let session = format!("g{}", index / MAX_RUNNING_PER_SESSION);
            start(&pool, request(&session, &dir, "sleep 60", None))
                .await
                .unwrap();
        }
        let last_session = format!("g{}", (MAX_RUNNING_GLOBAL - 1) / MAX_RUNNING_PER_SESSION);
        start(&pool, request(&last_session, &dir, "sleep 60", None))
            .await
            .unwrap();
        let error = start(&pool, request("overflow", &dir, "sleep 60", None))
            .await
            .unwrap_err();
        assert!(error.contains("全局上限"), "{error}");
        for index in 0..MAX_RUNNING_GLOBAL {
            let session = format!("g{}", index / MAX_RUNNING_PER_SESSION);
            reclaim_session(&pool, &session).await;
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_task_duration_cap_rejects_more_than_three_hours() {
        assert_eq!(validate_timeout(Some(MAX_TASK_SECS)).unwrap(), MAX_TASK_SECS);
        let error = validate_timeout(Some(MAX_TASK_SECS + 1)).unwrap_err();
        assert!(error.contains("3 小时"), "{error}");
        assert!(validate_timeout(Some(0)).is_err());
    }

    #[tokio::test]
    async fn a_command_the_foreground_bash_tool_refuses_is_refused_here_before_any_row_exists() {
        let pool = memory_pool().await;
        let dir = scratch_dir("denied");
        let command = "shutdown /s /t 0";
        assert!(matches!(
            crate::tools::shell_policy::classify_command(command),
            crate::tools::shell_policy::ShellCommandPolicy::Deny { .. }
        ));
        let error = start(&pool, request("s1", &dir, command, None))
            .await
            .unwrap_err();
        assert!(error.contains("被拒绝"), "{error}");
        assert!(list_session(&pool, "s1").await.unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn list_and_stop_are_scoped_to_the_owning_session() {
        let pool = memory_pool().await;
        let dir = scratch_dir("scope");
        let started = start(&pool, request("owner", &dir, "sleep 60", None))
            .await
            .unwrap();
        assert!(list_session(&pool, "intruder").await.unwrap().is_empty());
        let error = stop(&pool, "intruder", &started.id).await.unwrap_err();
        assert!(error.contains("不属于本会话"), "{error}");
        assert_eq!(list_session(&pool, "owner").await.unwrap().len(), 1);
        reclaim_session(&pool, "owner").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn reconcile_resumes_a_live_task_finishes_a_dead_one_and_marks_unknown_lost() {
    if crate::agent::trusted_sandbox::sandbox_application_refused() {
        eprintln!("skip: 沙箱内读不到沙箱外进程的启动标记；宿主侧仍全量执行");
        return;
    }
        let pool = memory_pool().await;
        let dir = scratch_dir("reconcile");

        // 1) 仍在运行：继续监视。
        let live = start(&pool, request("s1", &dir, "sleep 60", None))
            .await
            .unwrap();

        // 2) 已结束：一个真实存在过、现在已退出的进程 pid。
        let dead_pid = {
            let (program, args) = shell_invocation("exit 0");
            let mut child = std::process::Command::new(program)
                .no_window()
                .args(args)
                .spawn()
                .unwrap();
            let pid = child.id();
            child.wait().unwrap();
            pid
        };
        let dead_output = dir.join("dead.log");
        std::fs::write(&dead_output, "dead-and-gone").unwrap();
        sqlx::query(
            "INSERT INTO background_tasks
                (id, session_id, root_turn_id, command, cwd, source, status, exit_code, pid,
                 process_started_at, output_path, created_at, finished_at, timeout_sec, wake_state)
             VALUES ('bg-dead', 's1', NULL, 'echo dead', ?, 'agent_decided', 'running', NULL, ?,
                     'stale-marker', ?, 1, NULL, 1800, 'none')",
        )
        .bind(dir.to_string_lossy().to_string())
        .bind(dead_pid as i64)
        .bind(dead_output.to_string_lossy().to_string())
        .execute(&pool)
        .await
        .unwrap();

        // 3) 无法确认：没有 pid / 启动时间。
        sqlx::query(
            "INSERT INTO background_tasks
                (id, session_id, root_turn_id, command, cwd, source, status, exit_code, pid,
                 process_started_at, output_path, created_at, finished_at, timeout_sec, wake_state)
             VALUES ('bg-lost', 's2', NULL, 'echo lost', ?, 'agent_decided', 'running', NULL, NULL,
                     NULL, ?, 2, NULL, 1800, 'none')",
        )
        .bind(dir.to_string_lossy().to_string())
        .bind(dir.join("missing.log").to_string_lossy().to_string())
        .execute(&pool)
        .await
        .unwrap();

        let report = reconcile(&pool).await.unwrap();
        assert_eq!(report.resumed, 1, "live task keeps being watched");
        assert_eq!(report.finished, 0, "no exit receipt after restart");
        assert_eq!(report.lost, 2, "dead and unverifiable tasks are lost");

        assert_eq!(
            get(&pool, &live.id).await.unwrap().unwrap().status,
            TaskStatus::Running
        );
        assert_eq!(
            get(&pool, "bg-dead").await.unwrap().unwrap().status,
            TaskStatus::Lost
        );
        assert_eq!(
            get(&pool, "bg-lost").await.unwrap().unwrap().status,
            TaskStatus::Lost
        );

        let second = reconcile(&pool).await.unwrap();
        assert_eq!(second.lost, 0);
        assert_eq!(second.finished, 0);

        stop(&pool, "s1", &live.id).await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn reclaiming_a_session_stops_every_task_and_sends_no_wake() {
        let pool = memory_pool().await;
        let dir = scratch_dir("reclaim");
        let first = start(&pool, request("s1", &dir, "sleep 60", None))
            .await
            .unwrap();
        let second = start(&pool, request("s1", &dir, "sleep 60", None))
            .await
            .unwrap();
        let pids: Vec<u32> = [&first, &second]
            .iter()
            .filter_map(|started| started.pid)
            .collect();
        assert_eq!(reclaimed_count(&pool, "s1").await, 2);
        assert_eq!(list_session(&pool, "s1").await.unwrap().len(), 2);
        for task in list_session(&pool, "s1").await.unwrap() {
            assert_eq!(task.status, TaskStatus::Stopped);
            assert_eq!(task.wake_state, "none");
        }
        for pid in pids {
            assert!(!alive(pid), "reclaimed process {pid} must be gone");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn reclaimed_count(pool: &SqlitePool, session: &str) -> usize {
        reclaim_session(pool, session).await
    }
    #[tokio::test]
    async fn background_schema_preserves_mixed_unit_completion_times() {
        let pool = memory_pool().await;
        let seconds = 1_700_000_000_i64;
        let millis = seconds * 1000;
        for (id, created, finished, expected_finish) in [
            ("legacy", seconds, Some(seconds + 5), Some(millis + 5000)),
            ("mixed", seconds, Some(millis + 5000), Some(millis + 5000)),
            ("modern", millis, Some(millis + 5000), Some(millis + 5000)),
            ("mixed-reverse", millis, Some(seconds + 5), Some(millis + 5000)),
            ("running", seconds, None, None),
        ] {
            sqlx::query("INSERT INTO background_tasks(id,session_id,command,cwd,source,status,output_path,created_at,finished_at,timeout_sec) VALUES (?,'fixture','echo done','.','agent_decided','exited','output',?,?,60)")
                .bind(id).bind(created).bind(finished).execute(&pool).await.unwrap();
            for _ in 0..2 {
                ensure_schema(&pool).await.unwrap();
                let task = get(&pool, id).await.unwrap().unwrap();
                assert_eq!(task.created_at, millis, "{id}");
                assert_eq!(task.finished_at, expected_finish, "{id}");
            }
        }
    }

    #[tokio::test]
    async fn m304_background_timestamps_are_epoch_milliseconds() {
        let pool = memory_pool().await;
        let dir = scratch_dir("m304-timestamps");
        let before = chrono::Utc::now().timestamp_millis();
        let started = start(&pool, request("m304-time", &dir, "echo done", Some(30))).await.unwrap();
        let task = wait_terminal(&pool, &started.id, 30).await;
        let after = chrono::Utc::now().timestamp_millis();
        assert!((before..=after).contains(&task.created_at), "created_at={} is not epoch milliseconds", task.created_at);
        assert!((before..=after).contains(&task.finished_at.unwrap()), "finished_at is not epoch milliseconds");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn m168_restarted_live_orphan_without_receipt_is_lost() {
        let pool = memory_pool().await;
        let dir = scratch_dir("m168-live-orphan");
        let log = dir.join("output.log");
        std::fs::write(&log, "synthetic output, not an exit receipt").unwrap();
        sqlx::query("INSERT INTO background_tasks(id,session_id,command,cwd,source,status,pid,process_started_at,output_path,created_at,timeout_sec,wake_state) VALUES ('orphan','synthetic','exit 0',?,'agent_decided','running',4294967294,'dead',?,1,60,'none')")
            .bind(dir.to_string_lossy().as_ref()).bind(log.to_string_lossy().as_ref())
            .execute(&pool).await.unwrap();
        let task = get(&pool, "orphan").await.unwrap().unwrap();
        watch_orphan(pool.clone(), task).await;
        let settled = get(&pool, "orphan").await.unwrap().unwrap();
        assert_eq!(settled.status, TaskStatus::Lost);
        assert_eq!(settled.wake_state, "none");
        pool.close().await;
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[tokio::test]
    async fn both_task_sources_are_recorded_and_visible() {
        let pool = memory_pool().await;
        let dir = scratch_dir("sources");
        let user_asked = start(
            &pool,
            StartRequest {
                source: TaskSource::UserRequested,
                ..request("s1", &dir, "sleep 60", None)
            },
        )
        .await
        .unwrap();
        let agent_chose = start(&pool, request("s1", &dir, "sleep 60", None))
            .await
            .unwrap();
        let tasks = list_session(&pool, "s1").await.unwrap();
        let by_id = |id: &str| tasks.iter().find(|task| task.id == id).cloned().unwrap();
        assert_eq!(
            by_id(&user_asked.id).source,
            TaskSource::UserRequested,
            "a user-requested task records its source"
        );
        assert_eq!(by_id(&agent_chose.id).source, TaskSource::AgentDecided);

        reclaim_session(&pool, "s1").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

}

