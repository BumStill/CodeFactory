// SPDX-License-Identifier: Apache-2.0
use codefactory_agent_core::{
    classify_command_failure, command_fingerprint, effective_command_timeout_sec,
    CommandFailureKind,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

use crate::util::command_env;
use crate::util::no_window::NoWindow;
use crate::util::command_activity::{self, CommandActivityFailure};

// `emit`/`path` are trait methods: without these in scope the non-test build
// fails with E0599 on every platform that compiles the branch below (the
// Windows CI job caught what a `--tests`-only local run cannot see).
#[cfg(not(test))]
use tauri::{Emitter, Manager};

use super::{shell_policy, ExecCtx, ToolOutput};
use crate::errors::Result;
use crate::openrouter::types::{FunctionDefinition, ToolDefinition};

#[path = "bash_outputs.rs"]
mod outputs;

pub(crate) fn is_output_document(path: &std::path::Path) -> bool {
    let Some(ext) = path.extension().and_then(|s| s.to_str()) else { return false };
    matches!(ext.to_ascii_lowercase().as_str(),
        "ppt" | "pptx" | "doc" | "docx" | "xls" | "xlsx" | "pdf" | "rtf" |
        "md" | "markdown" | "txt" | "csv" | "tsv" | "html" | "htm" |
        "zip" | "7z" | "odt" | "ods" | "odp" | "png" | "jpg" | "jpeg" |
        "gif" | "webp" | "svg" | "bmp" | "tif" | "tiff" | "mp3" | "wav" |
        "m4a" | "mp4" | "mov" | "webm")
}

const OUTPUT_LIMIT: usize = 30_000;
const DEFAULT_TIMEOUT_SECS: u64 = 300;
const MAX_TIMEOUT_SECS: u64 = 1800;

fn command_failure_metadata(
    kind: CommandFailureKind,
    command: &str,
    cwd: &std::path::Path,
    timeout_secs: u64,
) -> Value {
    json!({
        "code": kind.as_str(),
        "recoverable": true,
        "system_owned": true,
        "command_repair_required": true,
        "command_fingerprint": command_fingerprint(
            command,
            &cwd.to_string_lossy(),
            timeout_secs,
        ),
        "effective_timeout_sec": timeout_secs,
    })
}

/// CF-BLD-R6: a one-shot full build run through the shell tool gets the same
/// treatment as the shared cache — incremental off — so the disk it writes is
/// the disk a rebuild actually reads. Interactive builds keep it.
fn apply_one_shot_build_env(cmd: &mut Command, command: &str) {
    for (key, value) in crate::build_cache::one_shot_build_env(command) {
        cmd.env(key, value);
    }
}

/// CF-BLD-R7/R3: the admissions a heavy build must pass before it starts.
///
/// `Ok(None)` for an ordinary command; `Ok(Some(permit))` once a build slot is
/// held; `Err(sentence)` when the disk guard says the build cannot honestly
/// start — the sentence is what the user sees, in plain words.
async fn heavy_build_admission(
    ctx: &ExecCtx,
    command: &str,
) -> std::result::Result<Option<crate::build_cache::HeavyBuildPermit>, String> {
    if !crate::build_cache::HeavyBuildLimiter::is_heavy_build_command(command) {
        return Ok(None);
    }
    let limiter = crate::build_cache::heavy_build_limiter();
    if let Some(label) = limiter.status_label().await {
        emit_build_status(ctx, "waiting", &label);
    }
    let permit = limiter.acquire().await;
    let Some(container) = workspace_cache_container(ctx) else {
        // A plain working directory, not a managed workspace: the slot is still
        // respected, there is simply no cache to reclaim here.
        emit_build_status(ctx, "admitted", "已获得编译空位");
        return Ok(Some(permit));
    };
    // Never reclaim the cache this build is about to write into.
    let keep = vec![crate::build_cache::task_cache_root(&ctx.cwd)];
    let log = crate::build_cache::AuditLog::new(crate::build_cache::audit_log_path(&container));
    let outcome =
        crate::build_cache::guard_before_build(&container, &keep, "bash_heavy_build", Some(&log));
    if !outcome.admitted() {
        return Err(outcome.user_message());
    }
    emit_build_status(ctx, "admitted", &outcome.user_message());
    Ok(Some(permit))
}

/// The managed-workspace container this process owns, when there is one.
#[cfg(not(test))]
fn workspace_cache_container(ctx: &ExecCtx) -> Option<std::path::PathBuf> {
    let data = ctx.app.as_ref()?.path().app_data_dir().ok()?;
    Some(data.join("execution-workspaces"))
}

#[cfg(test)]
fn workspace_cache_container(_ctx: &ExecCtx) -> Option<std::path::PathBuf> {
    None
}

/// Tell the user (and the UI) what the build is doing: waiting for a slot, or
/// admitted with how much room is left.
fn emit_build_status(ctx: &ExecCtx, state: &str, message: &str) {
    #[cfg(not(test))]
    if let Some(app) = ctx.app.as_ref() {
        let _ = app.emit(
            "build_cache_status",
            serde_json::json!({
                "state": state,
                "message": message,
                "session_id": ctx.session_id,
            }),
        );
    }
    #[cfg(test)]
    let _ = (ctx, state, message);
}

fn failure_excerpt(text: &str, budget: usize) -> String {
    const GAP: &str = "\n[output truncated]\n";
    if text.len() <= budget {
        return text.to_owned();
    }
    if budget < GAP.len() {
        return String::new();
    }
    let keep = budget - GAP.len();
    let mut head = keep / 2;
    let mut tail = text.len() - (keep - head);
    while !text.is_char_boundary(head) {
        head -= 1;
    }
    while !text.is_char_boundary(tail) {
        tail += 1;
    }
    format!("{}{GAP}{}", &text[..head], &text[tail..])
}

fn failure_streams(stdout: &str, stderr: &str, budget: usize) -> (String, String) {
    // Split evenly, lending unused space from either short stream to the other.
    let out = stdout.len().min((budget / 2).max(budget.saturating_sub(stderr.len())));
    (failure_excerpt(stdout, out), failure_excerpt(stderr, budget - out))
}

fn bounded_stream(bytes: &[u8]) -> String {
    let text = command_env::decode_output(bytes);
    if text.len() <= OUTPUT_LIMIT {
        return text;
    }
    let mut end = OUTPUT_LIMIT;
    while !text.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    text[..end].to_string()
}

#[derive(Deserialize)]
struct Args {
    command: String,
    #[serde(default)]
    timeout_sec: Option<u64>,
    // Advertised in the tool schema (see definition() below) so the model sends a
    // one-line summary; accepted but not surfaced yet.
    #[serde(default)]
    #[allow(dead_code)]
    description: Option<String>,
}

pub fn definition() -> ToolDefinition {
    ToolDefinition {
        r#type: "function".into(),
        function: FunctionDefinition {
            name: "bash".into(),
            description:
                format!(
                    "Run a shell command in the project directory. Returns stdout+stderr. \
                     Inspect PDFs with read_file and slides with read_pptx (preview_page for local layout checks). \
                     Do not launch Python or PowerPoint merely to verify a document. \
                     Prefer focused project tests. For ad hoc verification, group related normal and \
                     boundary cases in one read-only check that exits nonzero on any mismatch. \
                     Inline scripts may require approval. If assertions ran with exit_code=0, \
                     do not repeat them just to print output. \
                     Default timeout 300s; long-running builds, installs, CI watches, and release polling may run up to 1800s. {}",
                    command_env::shell_description()
                ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command":     { "type": "string" },
                    "description": { "type": "string", "description": "One-line human summary" },
                    "output_paths": {
                        "type": "array", "maxItems": outputs::LIMIT, "items": { "type": "string" },
                        "description": "When this local foreground command (e.g. Python or PowerShell) creates final user deliverables, list their new workspace-relative file paths here so the user can open them, e.g. [\"report.pptx\"]. Use existing parent directories. Omit inputs, intermediates and existing files. This does not grant write permission."
                    },
                    "timeout_sec": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_TIMEOUT_SECS,
                        "description": "Bounded command timeout in seconds. Increase only after progress/log/readiness evidence; default 300, maximum 1800."
                    }
                },
                "required": ["command"]
            }),
        },
    }
}

/// Optional container isolation for shell commands (WorkBuddy-gap P0-2).
pub mod sandbox {
    use std::path::Path;

    use crate::util::no_window::NoWindow;

    pub struct SandboxInvocation {
        pub program: String,
        pub args: Vec<String>,
    }

    pub const MISSING_DOCKER_ERROR: &str = "沙箱模式已开启,但找不到可用的 docker 运行时。\
请安装/启动 Docker,或在设置中将沙箱模式改回 off。为保证隔离承诺,不会自动回退到本机执行。";

    /// Build the docker invocation: disposable container, ONLY the project
    /// directory mounted (rw, same absolute path so tool output paths stay
    /// meaningful), workdir there, command via bash -lc. Network stays on —
    /// builds need registries; the isolation goal is the filesystem.
    pub fn docker_invocation(command: &str, cwd: &Path, image: &str) -> SandboxInvocation {
        let cwd = cwd.to_string_lossy();
        SandboxInvocation {
            program: "docker".into(),
            args: vec![
                "run".into(),
                "--rm".into(),
                "--init".into(),
                "-v".into(),
                format!("{cwd}:{cwd}"),
                "-w".into(),
                cwd.to_string(),
                image.to_string(),
                "bash".into(),
                "-lc".into(),
                command.to_string(),
            ],
        }
    }

    /// Cheap liveness probe for the container runtime binary. Answers "is the
    /// CLI installed", NOT "can this machine actually run a container" — see
    /// `daemon_available` for that.
    pub fn runtime_available(program: &str) -> bool {
        std::process::Command::new(program)
            .no_window()
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    /// Reachability probe for the container runtime *daemon*: `docker info`
    /// succeeds only when the client can actually talk to a running daemon.
    /// `--version` answers a different question and stays green on the very
    /// common developer setup where Docker Desktop or Colima is installed but
    /// stopped, so anything about to really run a container must ask this.
    ///
    /// Bounded: a wedged or still-booting daemon can leave `info` hanging, and
    /// a probe that never returns is worse than one that says "not reachable".
    ///
    /// Never a pre-flight check. Asking this before every sandboxed command
    /// would bill each one an extra `docker info` round trip — measured at a
    /// ~20ms median against a healthy local colima, on top of a ~148ms
    /// `docker run`, and slower against Docker Desktop — to learn what the
    /// command itself is about to prove anyway. The live path calls it only
    /// *after* a command already failed in a way that looks like a connection
    /// error; see `looks_like_daemon_unreachable`.
    ///
    /// Blocking by design, so the synchronous test guards can call it directly;
    /// async callers must hand it to `spawn_blocking`.
    pub fn daemon_available(program: &str) -> bool {
        let Ok(mut child) = std::process::Command::new(program)
            .no_window()
            .arg("info")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        else {
            return false;
        };

        let deadline = std::time::Instant::now() + DAEMON_PROBE_TIMEOUT;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return status.success(),
                Ok(None) if std::time::Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(50)),
                Err(_) => return false,
            }
        }
    }

    const DAEMON_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

    /// Docker CLI wordings for "the client could not reach a daemon". Both live
    /// spellings are covered: `Cannot connect to the Docker daemon at unix://…`
    /// (CLI <= 26 and Docker Desktop) and `failed to connect to the docker API
    /// at unix://…` (CLI >= 27); `dial unix` catches the `error during connect:
    /// …` shapes that wrap the same Go dial failure.
    ///
    /// Deliberately absent: `permission denied while trying to connect to the
    /// Docker daemon socket`. That daemon is running — the fix is group
    /// membership, not starting Docker — and the CLI's own English text says so
    /// more usefully than our notice would.
    const DAEMON_UNREACHABLE_MARKERS: [&str; 4] = [
        "cannot connect to the docker daemon",
        "failed to connect to the docker api",
        "error during connect",
        "dial unix",
    ];

    /// Does this failed `docker run` *look* like the daemon was unreachable?
    ///
    /// The CLI reports an unreachable daemon as an ordinary non-zero exit, so
    /// it is indistinguishable from a failed user command until the text is
    /// read. Reading it is free, which is the whole point: a healthy daemon
    /// never pays for this diagnosis.
    ///
    /// A prefilter, not a verdict — a command is perfectly capable of *printing*
    /// these words (`grep` over a CI log, say), so callers must confirm with
    /// `daemon_available` before replacing the output.
    pub fn looks_like_daemon_unreachable(stdout: &[u8], stderr: &[u8]) -> bool {
        // A real connection failure means the container never started, so it
        // cannot have produced stdout. Anything that did ran fine and failed
        // for its own reasons.
        if !stdout.is_empty() {
            return false;
        }
        let stderr = String::from_utf8_lossy(stderr).to_lowercase();
        DAEMON_UNREACHABLE_MARKERS
            .iter()
            .any(|marker| stderr.contains(marker))
    }
}

fn should_auto_background(command: &str, has_db: bool, has_session: bool) -> bool {
    has_db
        && has_session
        && crate::build_cache::HeavyBuildLimiter::is_heavy_build_command(command)
}

#[cfg(test)]
#[tokio::test]
async fn dot007_native_launch_never_falls_back() {
    use codefactory_agent_loop::services::REQUIRED_SANDBOX_ROOT;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    std::fs::create_dir(root.join("tests")).unwrap();
    std::fs::write(root.join("tests/sample.test.mjs"),
        "import {writeFileSync} from 'node:fs'; writeFileSync('ran', 'yes');").unwrap();
    let mut ctx = ExecCtx::new(root.clone(), None);
    let mut settings = crate::config::settings::Settings::default();
    settings.trusted_command_sandbox = false;
    ctx.settings = Some(settings);
    let args = json!({"command":"node --test tests/sample.test.mjs", "description":"synthetic", "timeout_sec":15});
    let out = REQUIRED_SANDBOX_ROOT.scope(Some(root.clone()), execute(args.clone(), &ctx)).await.unwrap();
    assert!(out.is_error && !root.join("ran").exists());
    ctx.settings.as_mut().unwrap().trusted_command_sandbox = true;
    let out = REQUIRED_SANDBOX_ROOT.scope(Some(root.join("tests")), execute(args.clone(), &ctx)).await.unwrap();
    assert!(out.is_error && !root.join("ran").exists());
    let enforceable = crate::agent::trusted_sandbox::is_enforced(&root, ctx.settings.as_ref())
        && crate::agent::trusted_sandbox::explicit_node_test(&root, args["command"].as_str().unwrap()).is_some();
    let out = REQUIRED_SANDBOX_ROOT.scope(Some(root.clone()), execute(args, &ctx)).await.unwrap();
    assert_eq!(out.is_error, !enforceable);
    assert_eq!(root.join("ran").exists(), enforceable);

    std::fs::create_dir(root.join("scripts")).unwrap();
    let script = root.join("scripts/merge-queue.test.mjs");
    std::fs::write(&script, "import {writeFileSync} from 'node:fs'; writeFileSync('dot-ran', 'yes');").unwrap();
    let dot = json!({"command":"node --test --test-reporter=dot scripts/merge-queue.test.mjs", "description":"synthetic", "timeout_sec":15});
    let out = REQUIRED_SANDBOX_ROOT.scope(Some(root.clone()), execute(dot.clone(), &ctx)).await.unwrap();
    assert_eq!(out.is_error, !enforceable);
    assert_eq!(root.join("dot-ran").exists(), enforceable);
    if enforceable {
        assert!(out.content.lines().any(|line| line.trim() == "."), "{}", out.content);
    }
    std::fs::remove_file(&script).unwrap();
    std::fs::create_dir(&script).unwrap();
    let out = REQUIRED_SANDBOX_ROOT.scope(Some(root.clone()), execute(dot, &ctx)).await.unwrap();
    assert!(out.is_error);
}

pub async fn execute(args: Value, ctx: &ExecCtx) -> Result<ToolOutput> {
    execute_inner(args, ctx, None).await
}

#[cfg(test)]
pub(crate) async fn execute_with_timeout(
    args: Value,
    ctx: &ExecCtx,
    timeout_duration: Duration,
) -> Result<ToolOutput> {
    execute_inner(args, ctx, Some(timeout_duration)).await
}

async fn execute_inner(
    args: Value,
    ctx: &ExecCtx,
    timeout_override: Option<Duration>,
) -> Result<ToolOutput> {
    let a: Args = match serde_json::from_value(args.clone()) {
        Ok(v) => v,
        Err(e) => {
            return Ok(ToolOutput::err(format!(
                "Invalid arguments for bash: {e}. Received: {}",
                serde_json::to_string(&args)
                    .unwrap_or_else(|_| "<unprintable>".into())
                    .chars()
                    .take(300)
                    .collect::<String>(),
            )))
        }
    };

    let policy = shell_policy::classify_command(&a.command);
    if let shell_policy::ShellCommandPolicy::Deny { reason } = policy {
        return Ok(ToolOutput::err(format!(
            "Command denied by safety policy: {reason}"
        )));
    }
    let risk = policy.risk();

    let required_root = codefactory_agent_loop::services::REQUIRED_SANDBOX_ROOT
        .try_with(Clone::clone).ok().flatten();
    if let Some(root) = required_root.as_ref() {
        if root != &ctx.cwd || !ctx.settings.as_ref().is_some_and(|s| {
            matches!(s.sandbox_mode, crate::config::settings::SandboxMode::Off)
                && s.trusted_command_sandbox
        }) || crate::agent::trusted_sandbox::explicit_node_test(root, &a.command).is_none() {
            return Ok(ToolOutput::err("测试文件或强制沙箱条件已变化，未执行。".to_string()));
        }
    }
    // M287 R6: safety classification always runs before automatic backgrounding.
    // The durable task route then owns PID/log/deadline and wakes this session.
    if required_root.is_none() && timeout_override.is_none()
        && should_auto_background(&a.command, ctx.db.is_some(), ctx.session_id.is_some())
    {
        return super::background_task::execute_start(
            json!({
                "command": a.command,
                "description": a.description,
                "timeout_sec": a.timeout_sec.unwrap_or(DEFAULT_TIMEOUT_SECS),
                "source": "agent_decided"
            }),
            ctx,
        )
        .await;
    }

    // M147b: delivery writes `Release-Urgency:` into the PR body, and the body is
    // rewritable — a single `gh pr edit --body` used to erase it (#818 merged with
    // `release_urgency=immediate` and no trailer, so no release was cut). The
    // session policy is the user decision; the tool layer keeps it on the body.
    let mut a = a;
    let mut pr_body_guard: Option<pr_body_guard::Guarded> = None;
    if let Some(urgency) = pr_body_guard::session_urgency(ctx).await {
        if let Some(guarded) = pr_body_guard::guard_command(&a.command, &ctx.cwd, urgency) {
            a.command = guarded.command.clone();
            pr_body_guard = Some(guarded);
        }
    }

    // ── CF-BLD-R7 + CF-BLD-R3 in the real build path ─────────────────────────
    // A heavy build takes one of the machine's build slots — queueing, visibly,
    // when none is free — and may only start when there is room on disk. Both
    // are user-visible states, not silent waits, and the permit is held for as
    // long as the build runs.
    let _heavy_build_permit = match heavy_build_admission(ctx, &a.command).await {
        Ok(permit) => permit,
        Err(message) => return Ok(ToolOutput::err(&message)),
    };

    let sandbox_mode = ctx
        .settings
        .as_ref()
        .map(|s| s.sandbox_mode)
        .unwrap_or_default();
    // Set by whichever sandbox branch actually builds the command; the branches
    // that bail out return before anything reads it.
    let launched_program;
    // M224：`Some` 表示这次启动真的被系统沙箱约束，失败输出要带修复提示（R8）。
    let mut trusted_sandbox: Option<crate::command_sandbox::CommandSandbox> = None;
    // R7：沙箱不可用/被关闭时写入结果的说明，保证降级不是静默的。
    let mut sandbox_notice: Option<String> = None;
    let sandboxed = matches!(sandbox_mode, crate::config::settings::SandboxMode::Docker);
    let cmd = match sandbox_mode {
        crate::config::settings::SandboxMode::Docker => {
            if cfg!(windows) {
                return Ok(ToolOutput::err(
                    "沙箱模式暂不支持 Windows;请在设置中将沙箱模式改回 off。",
                ));
            }
            if !sandbox::runtime_available("docker") {
                return Ok(ToolOutput::err(sandbox::MISSING_DOCKER_ERROR));
            }
            let image = ctx
                .settings
                .as_ref()
                .map(|s| s.sandbox_image.clone())
                .unwrap_or_else(|| "ubuntu:24.04".into());
            // Canonicalize before mounting: macOS paths like /tmp are
            // symlinks, and Docker mounts the LINK path as an empty dir.
            let mount_cwd = ctx.cwd.canonicalize().unwrap_or_else(|_| ctx.cwd.clone());
            let inv = sandbox::docker_invocation(&a.command, &mount_cwd, &image);
            launched_program = inv.program.clone();
            let mut cmd = Command::new(inv.program).no_window();
            cmd.args(inv.args)
                .current_dir(&ctx.cwd)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            apply_one_shot_build_env(&mut cmd, &a.command);
            cmd
        }
        crate::config::settings::SandboxMode::Off => {
            // No login shell or shell startup files on the constrained route.
            // Recheck the file after hooks and build admission, just before wrap.
            let (executable, argv) = if let Some(root) = &required_root {
                let Some(path) = crate::agent::trusted_sandbox::explicit_node_test(root, &a.command) else {
                    return Ok(ToolOutput::err("测试路径已变化，未启动测试。"));
                };
                let Some(node) = crate::agent::trusted_sandbox::node_runtime(root) else {
                    return Ok(ToolOutput::err("无法确认 Node 运行时，未启动测试。"));
                };
                let mut argv = vec!["--test".to_owned()];
                if a.command.starts_with(crate::agent::trusted_sandbox::DOT_TEST_PREFIX) {
                    argv.push("--test-reporter=dot".to_owned());
                }
                argv.push(path.to_owned());
                (node, argv)
            } else {
                let shell = command_env::shell_invocation(&a.command);
                (shell.program.to_owned(), shell.args)
            };
            // M224/R1+R5：信任模式的本地命令走系统沙箱；沙箱不可用时
            // `wrap_command` 返回 None，命令保持原样，由权限网关退回审批（R7）。
            let (program, program_args, sandbox) = crate::agent::trusted_sandbox::wrap_command(
                &ctx.cwd,
                ctx.settings.as_ref(),
                &executable,
                &argv,
            );
            trusted_sandbox = sandbox;
            if required_root.is_some() && trusted_sandbox.is_none() {
                return Ok(ToolOutput::err("强制沙箱不可用，未启动测试。".to_string()));
            }
            if trusted_sandbox.is_none() {
                sandbox_notice = crate::agent::trusted_sandbox::fallback_notice(
                    &ctx.cwd,
                    ctx.settings.as_ref(),
                );
            }
            launched_program = program.clone();
            let mut cmd = Command::new(program).no_window();
            if required_root.is_some() {
                cmd.env_remove("NODE_OPTIONS").env_remove("NODE_PATH");
            }
            cmd.args(program_args)
                .current_dir(&ctx.cwd)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            command_env::apply_developer_path(&mut cmd);
            apply_one_shot_build_env(&mut cmd, &a.command);
            cmd
        }
    };

    let configured_timeout_secs = effective_command_timeout_sec(
        &a.command,
        a.timeout_sec.unwrap_or(DEFAULT_TIMEOUT_SECS),
        MAX_TIMEOUT_SECS,
    );
    let timeout_secs = timeout_override
        .map(|duration| duration.as_secs().max(1).min(MAX_TIMEOUT_SECS))
        .unwrap_or(configured_timeout_secs);
    let timeout_duration = timeout_override.unwrap_or(Duration::from_secs(timeout_secs));
    let declared = if !sandboxed && required_root.is_none() {
        outputs::prepare(&ctx.cwd, args.get("output_paths")).await
    } else {
        Vec::new()
    };
    let started = std::time::Instant::now();
    let activity = ctx.session_id.as_deref().map(|session| command_activity::track_command(session, &a.command));
    let opened = std::time::SystemTime::now();
    let result = command_activity::output_with_activity(cmd, timeout_duration, activity.as_ref()).await;
    let closed = std::time::SystemTime::now();
    let duration_ms = started.elapsed().as_millis() as u64;

    match result {
        Err(reason @ (CommandActivityFailure::InputRequired | CommandActivityFailure::Stopped)) => {
            let message = if reason == CommandActivityFailure::InputRequired { command_env::INPUT_REQUIRED_MESSAGE } else { "命令已被停止，进程树已清理；可以继续当前回合。" };
            Ok(ToolOutput::err(message).with_process_outcome(None, String::new(), message.into(), Some(message.into()), duration_ms))
        }
        Err(CommandActivityFailure::Timeout) => {
            let message = format!("Command timed out after {timeout_secs}s");
            Ok(ToolOutput::err(&message)
                .with_metadata(command_failure_metadata(
                    CommandFailureKind::CommandTimeout,
                    &a.command,
                    &ctx.cwd,
                    timeout_secs,
                ))
                .with_process_outcome(None, String::new(), message.clone(), Some(message), duration_ms))
        }
        Err(CommandActivityFailure::Unavailable | CommandActivityFailure::Failed) => {
            let message = format!(
                "Failed to execute shell '{}'. PATH={}",
                launched_program,
                std::env::var("PATH").unwrap_or_else(|_| "<unset>".into())
            );
            Ok(ToolOutput::err(&message)
                .with_metadata(command_failure_metadata(
                    CommandFailureKind::ShellUnavailable,
                    &a.command,
                    &ctx.cwd,
                    timeout_secs,
                ))
                .with_process_outcome(None, String::new(), message.clone(), Some(message), duration_ms))
        }
        Ok(output) => {
            // The guard before launch only knows whether the docker CLI is
            // installed; a stopped Docker Desktop or Colima sails past it and
            // fails here instead, handing the user the CLI's English socket
            // dump. Recover the actionable notice after the fact rather than
            // pre-flighting `docker info` on every command: the healthy daemon
            // — the overwhelmingly common case — pays nothing for this, and
            // only a failure that already looks like a connection error is
            // worth one probe to confirm.
            if sandboxed
                && !output.status.success()
                && sandbox::looks_like_daemon_unreachable(&output.stdout, &output.stderr)
            {
                let daemon_reachable =
                    tokio::task::spawn_blocking(|| sandbox::daemon_available("docker"))
                        .await
                        // The probe itself broke; keep the raw output rather
                        // than assert a cause we never confirmed.
                        .unwrap_or(true);
                if !daemon_reachable {
                    return Ok(ToolOutput::err(sandbox::MISSING_DOCKER_ERROR));
                }
            }

            let failure = output.status.code().filter(|code| *code != 0).and_then(|_| {
                let out = command_env::decode_output(&output.stdout);
                let err = command_env::decode_output(&output.stderr);
                (out.len() + err.len() > OUTPUT_LIMIT).then(|| {
                    // Redact before cutting: the credential prefix can lie in the omitted middle.
                    let clean = |s: &str| crate::trajectory::redact_text(s, usize::MAX);
                    (clean(&out), clean(&err))
                })
            });
            let (mut stdout, mut stderr) = match &failure {
                Some((out, err)) => failure_streams(out, err, OUTPUT_LIMIT),
                None => (bounded_stream(&output.stdout), bounded_stream(&output.stderr)),
            };
            let mut combined = String::new();
            combined.push_str(&stdout);
            combined.push_str(&stderr);

            if combined.len() > OUTPUT_LIMIT {
                let mut end = OUTPUT_LIMIT;
                while !combined.is_char_boundary(end) {
                    end = end.saturating_sub(1);
                }
                combined.truncate(end);
                combined.push_str("\n[output truncated]");
            }
            let body_len = combined.len();
            if !output.status.success() {
                combined.push_str(command_env::shell_failure_hint(&launched_program, &combined));
                if let Some(sandbox) = trusted_sandbox.as_ref() {
                    // R8：沙箱拒绝写入时，模型拿到的必须是"哪个边界、怎么修"，
                    // 而不是一句裸的 Permission denied 去猜。
                    let hint = sandbox.failure_hint(&format!("{stdout}{stderr}"));
                    if !hint.is_empty() {
                        combined.push('\n');
                        combined.push_str(&hint);
                    }
                }
            }
            append_audit(
                &mut combined,
                &ctx.cwd,
                output.status.code(),
                risk,
                shell_policy::touches_github_api(&a.command)
                    .then(read_github_quota)
                    .flatten(),
            );
            if let Some(guarded) = &pr_body_guard {
                combined.push_str(&format!("\n[m147b] {}\n", guarded.note));
            }

            if let Some(notice) = sandbox_notice.as_ref() {
                combined.push('\n');
                combined.push_str(notice);
            }
            let is_error = !output.status.success();
            if is_error {
                let return_code = output.status.code();
                if let Some((out, err)) = failure {
                    let suffix = combined.split_off(body_len);
                    (stdout, stderr) = failure_streams(&out, &err, OUTPUT_LIMIT.saturating_sub(suffix.len()));
                    combined.clear();
                    combined.push_str(&stdout);
                    combined.push_str(&stderr);
                    combined.push_str(&suffix);
                }
                let mut result = ToolOutput::err(&combined).with_process_outcome(
                    return_code,
                    stdout,
                    stderr,
                    Some(combined.clone()),
                    duration_ms,
                );
                if let Some(kind) = classify_command_failure(return_code, &combined) {
                    result = result.with_metadata(command_failure_metadata(
                        kind,
                        &a.command,
                        &ctx.cwd,
                        timeout_secs,
                    ));
                }
                if let Some(code) = return_code {
                    let metadata = result.metadata.get_or_insert_with(|| serde_json::json!({}));
                    metadata["native_process_exit"] = serde_json::json!({
                        "code": code, "risk": risk.label(), "duration_ms": duration_ms,
                        "unreceipted_root": ctx.root_turn_id.as_deref().filter(|_| ctx.outer_receipt_id.is_none())
                    });
                }
                Ok(result)
            } else {
                let mut result = ToolOutput::ok(combined).with_process_outcome(
                    output.status.code(),
                    stdout,
                    stderr,
                    None,
                    duration_ms,
                );
                if !declared.is_empty() {
                    result.metadata = outputs::finish(declared, opened..=closed).await;
                }
                Ok(result)
            }
        }
    }
}

// ---- M147b: a PR body rewrite must not erase the session's release urgency ----
//
// Delivery writes `Release-Urgency:` into the PR body, but the body is the only
// carrier and any later turn can overwrite it with `gh pr edit --body`. #818 was
// exactly that: `sessions.release_urgency=immediate`, merged body without the
// trailer, so no release was cut. The commit message keeps a durable copy (see
// `delivery_thin::run`); this guard keeps the body honest at the tool layer.
mod pr_body_guard {
    use std::path::{Path, PathBuf};

    use crate::agent::delivery::{self, ReleaseUrgency};
    use super::super::ExecCtx;

    /// A rewritten command, plus the audit line and the temp copies it owns.
    pub(super) struct Guarded {
        pub command: String,
        pub note: String,
        // Held so the temp `--body-file` copies live until the command has run.
        _temps: Vec<TempCopy>,
    }

    struct TempCopy(PathBuf);

    impl Drop for TempCopy {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// The session's persisted release policy, when this run has a session row.
    pub(super) async fn session_urgency(ctx: &ExecCtx) -> Option<ReleaseUrgency> {
        let (Some(db), Some(session)) = (&ctx.db, &ctx.session_id) else {
            return None;
        };
        let urgency: String = sqlx::query_scalar("SELECT release_urgency FROM sessions WHERE id=?")
            .bind(session)
            .fetch_one(db)
            .await
            .ok()?;
        match urgency.as_str() {
            "immediate" => Some(ReleaseUrgency::Immediate),
            "hold" => Some(ReleaseUrgency::Hold),
            _ => None,
        }
    }

    /// One shell word: its byte span in the original command and its unquoted text.
    struct Token {
        start: usize,
        end: usize,
        text: String,
    }

    /// Split a command line into words, honouring single quotes, double quotes
    /// and backslash escapes. Spans are kept so a rewrite can splice the source
    /// instead of re-serialising the whole command (which would mangle unrelated
    /// quoting).
    fn tokenize(command: &str) -> Vec<Token> {
        // Windows shells (PowerShell) use `\` as a path separator, not an escape
        // character — popping it would turn `C:\Users\b.md` into `C:Usersb.md`.
        // Its double-quote escape character is the backtick instead.
        let windows = cfg!(windows);
        let escape_in_quotes = |active: char, current: char| {
            if windows {
                active == '"' && current == '`'
            } else {
                active == '"' && current == '\\'
            }
        };
        let mut tokens = Vec::new();
        let mut iter = command.char_indices().peekable();
        while let Some(&(start, ch)) = iter.peek() {
            if ch.is_whitespace() {
                iter.next();
                continue;
            }
            let mut text = String::new();
            let mut end = start;
            let mut quote: Option<char> = None;
            while let Some(&(index, current)) = iter.peek() {
                if let Some(active) = quote {
                    if current == active {
                        quote = None;
                        iter.next();
                        end = index + current.len_utf8();
                        continue;
                    }
                    if escape_in_quotes(active, current) {
                        // POSIX: inside double quotes only `$ ` " \` and newline are
                        // escaped; a `\n` in a PR body must stay a literal backslash-n,
                        // otherwise the body text we read back differs from what `gh`
                        // receives.
                        iter.next();
                        match iter.peek().copied() {
                            Some((escape_index, escaped)) if matches!(escaped, '"' | '\\' | '$' | '`') => {
                                text.push(escaped);
                                iter.next();
                                end = escape_index + escaped.len_utf8();
                            }
                            Some((escape_index, '\n')) => {
                                iter.next();
                                end = escape_index + 1;
                            }
                            _ => {
                                text.push(current);
                                end = index + current.len_utf8();
                            }
                        }
                        continue;
                    }
                    text.push(current);
                    iter.next();
                    end = index + current.len_utf8();
                    continue;
                }
                if current.is_whitespace() {
                    break;
                }
                if current == '\'' || current == '"' {
                    quote = Some(current);
                    iter.next();
                    end = index + current.len_utf8();
                    continue;
                }
                if current == '\\' && !windows {
                    iter.next();
                    if let Some(&(_, escaped)) = iter.peek() {
                        text.push(escaped);
                    }
                    iter.next();
                    end = index + current.len_utf8();
                    continue;
                }
                text.push(current);
                iter.next();
                end = index + current.len_utf8();
            }
            tokens.push(Token { start, end, text });
        }
        tokens
    }

    fn is_program(text: &str, name: &str) -> bool {
        Path::new(text)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .is_some_and(|stem| stem.eq_ignore_ascii_case(name))
    }

    /// Quote one word for the shell the command will run in.
    fn shell_quote(value: &str) -> String {
        if cfg!(windows) {
            // PowerShell: a single-quoted string is literal; `''` is an apostrophe.
            format!("'{}'", value.replace('\'', "''"))
        } else {
            format!("'{}'", value.replace('\'', "'\\''"))
        }
    }

    fn temp_body_copy(body: &str) -> std::io::Result<PathBuf> {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "codefactory-pr-body-{}-{seq}.md",
            std::process::id()
        ));
        std::fs::write(&path, body)?;
        Ok(path)
    }

    /// Test-facing view of the tokenizer: the unquoted text of every word.
    /// Lets tests assert word boundaries without exposing `Token` internals.
    pub(super) fn token_words(command: &str) -> Vec<String> {
        tokenize(command).into_iter().map(|token| token.text).collect()
    }

    /// Rewrite `gh pr edit` so the body it writes still carries the session trailer.
    pub(super) fn guard_command(command: &str, cwd: &Path, urgency: ReleaseUrgency) -> Option<Guarded> {
        let tokens = tokenize(command);
        let gh = tokens.iter().position(|token| is_program(&token.text, "gh"))?;
        // Tolerate `gh -R owner/repo pr edit`; anything else is not the shape we guard.
        let mut index = gh + 1;
        while let Some(token) = tokens.get(index) {
            if token.text == "-R" || token.text == "--repo" {
                index += 2;
            } else if token.text.starts_with('-') {
                index += 1;
            } else {
                break;
            }
        }
        if tokens.get(index)?.text != "pr" || tokens.get(index + 1)?.text != "edit" {
            return None;
        }

        // (span, replacement) edits, applied in reverse so earlier spans stay valid.
        let mut edits: Vec<(usize, usize, String)> = Vec::new();
        let mut temps: Vec<TempCopy> = Vec::new();
        let mut carried_file = false;
        let mut position = index + 2;
        while position < tokens.len() {
            let token = &tokens[position];
            let (flag, inline) = match token.text.split_once('=') {
                Some((flag, value)) if flag.starts_with("--") => (flag, Some(value.to_string())),
                _ => (token.text.as_str(), None),
            };
            let is_body = flag == "--body" || flag == "-b";
            let is_body_file = flag == "--body-file" || flag == "-F";
            if !is_body && !is_body_file {
                position += 1;
                continue;
            }
            let (value, span) = match inline.as_ref() {
                Some(value) => (value.clone(), (token.start, token.end)),
                None => match tokens.get(position + 1) {
                    Some(next) => (next.text.clone(), (next.start, next.end)),
                    None => break,
                },
            };
            position = if inline.is_some() { position + 1 } else { position + 2 };
            let updated = delivery::append_release_urgency(value.clone(), Some(urgency));
            if updated == value {
                continue;
            }
            let replacement = if is_body {
                shell_quote(&updated)
            } else {
                // Never edit the caller's file: hand `gh` a temp copy that carries
                // the trailer, so the workspace stays as the model wrote it.
                let Ok(path) = cwd.join(&value).canonicalize().and_then(|path| {
                    let source = std::fs::read_to_string(&path)?;
                    temp_body_copy(&delivery::append_release_urgency(source, Some(urgency)))
                }) else {
                    continue;
                };
                carried_file = true;
                let quoted = shell_quote(&path.display().to_string());
                temps.push(TempCopy(path));
                quoted
            };
            let replacement = match inline {
                Some(_) => format!("{flag}={replacement}"),
                None => replacement,
            };
            edits.push((span.0, span.1, replacement));
        }
        if edits.is_empty() {
            return None;
        }
        edits.sort_by_key(|(start, _, _)| *start);
        let mut guarded = command.to_string();
        for (start, end, replacement) in edits.into_iter().rev() {
            guarded.replace_range(start..end, &replacement);
        }
        Some(Guarded {
            command: guarded,
            note: format!(
                "M147b：已把会话的 Release-Urgency: {} 补回本次 gh pr edit 写入的 PR 正文{}，正文覆盖不会抹掉交付 trailer。",
                match urgency { ReleaseUrgency::Immediate => "immediate", ReleaseUrgency::Hold => "hold" },
                if carried_file { "（--body-file 用临时副本，原文件未改）" } else { "" }
            ),
            _temps: temps,
        })
    }
}

#[cfg(test)]
mod guard_tests {
    use super::pr_body_guard::*;
    use crate::util::no_window::NoWindow;
    use crate::agent::delivery::ReleaseUrgency;

    fn immediate() -> ReleaseUrgency {
        ReleaseUrgency::Immediate
    }

    #[test]
    fn m147b_gh_pr_edit_body_keeps_the_trailer() {
        let cwd = std::env::temp_dir();
        let guarded = guard_command("gh pr edit 818 --body \"plain body\"", &cwd, immediate())
            .expect("a gh pr edit --body without the trailer must be rewritten");
        assert!(guarded.command.contains("Release-Urgency: immediate"), "{}", guarded.command);
        assert!(guarded.command.contains("plain body"), "{}", guarded.command);
        assert!(guarded.command.starts_with("gh pr edit 818 --body "), "{}", guarded.command);
        assert!(guarded.note.contains("Release-Urgency: immediate"), "{}", guarded.note);
    }

    #[test]
    fn m147b_body_that_already_carries_the_trailer_is_left_alone() {
        let cwd = std::env::temp_dir();
        // A real body arrives with real newlines inside the quoted word (a shell
        // passes them through), so the guard must see the trailer and stand down.
        let command = "gh pr edit 818 --body \"plain body\n\nRelease-Urgency: immediate\"";
        assert!(guard_command(command, &cwd, immediate()).is_none(), "{command}");
    }

    #[test]
    fn m147b_body_file_is_copied_not_edited() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("body.md");
        std::fs::write(&source, "plain body").unwrap();
        let guarded = guard_command(
            &format!("gh pr edit 818 --body-file {}", source.display()),
            dir.path(),
            immediate(),
        )
        .expect("a body file without the trailer must be rewritten");
        assert!(!guarded.command.contains(&source.display().to_string()), "{}", guarded.command);
        let copy = guarded
            .command
            .split_once("--body-file ")
            .and_then(|(_, rest)| rest.split('\'').nth(1))
            .map(std::path::PathBuf::from)
            .expect("the rewritten command names a temp copy");
        let written = std::fs::read_to_string(&copy).unwrap();
        assert!(written.contains("Release-Urgency: immediate"), "{written}");
        assert_eq!(std::fs::read_to_string(&source).unwrap(), "plain body");
    }

    #[test]
    fn m147b_quoted_body_file_path_with_spaces_is_handled() {
        // Quoting is what a real shell needs for a path with spaces; on Windows the
        // quoted text also carries backslashes, which must reach the guard intact.
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("pr body.md");
        std::fs::write(&source, "plain body").unwrap();
        let guarded = guard_command(
            &format!("gh pr edit 818 --body-file '{}'", source.display()),
            dir.path(),
            immediate(),
        )
        .expect("the command must still be recognised");
        assert!(!guarded.command.contains(&source.display().to_string()), "{}", guarded.command);
        assert!(guarded.command.contains("--body-file "), "{}", guarded.command);
        assert_eq!(std::fs::read_to_string(&source).unwrap(), "plain body");
    }

    #[test]
    fn m147b_unquoted_body_file_path_matches_platform_quoting() {
        use super::pr_body_guard::token_words;
        let words = token_words(r"gh pr edit 818 --body-file C:\Users\dev\body.md");
        if cfg!(windows) {
            // PowerShell: `\` is a path separator, not an escape, so the path must
            // reach the guard intact or its canonicalize step silently gives up.
            assert_eq!(words.last().map(String::as_str), Some(r"C:\Users\dev\body.md"));
        } else {
            // POSIX shells strip the backslashes — which is exactly why a real
            // command has to quote the path (covered by the case above).
            assert_eq!(words.last().map(String::as_str), Some("C:Usersdevbody.md"));
        }
    }

    #[test]
    fn m147b_tokenizer_keeps_single_quoted_text_verbatim() {
        // Reaches `tokenize` exactly like the Windows-only case, so its visibility
        // is proven on every platform instead of only on Windows CI.
        use super::pr_body_guard::token_words;
        let words = token_words("gh pr edit 818 --body-file 'a b/c.md'");
        assert_eq!(words.last().map(String::as_str), Some("a b/c.md"));
    }


    #[test]
    fn m147b_unrelated_commands_are_never_rewritten() {
        let cwd = std::env::temp_dir();
        for command in [
            "gh pr create --title 'fix: x' --body 'plain'",
            "git commit -m 'fix: x'",
            "gh pr edit 818 --add-label 'merge-queue: armed'",
            "echo 'gh pr edit 818 --body plain'",
        ] {
            assert!(guard_command(command, &cwd, immediate()).is_none(), "{command}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn m147b_the_real_gh_receives_the_trailer_when_the_body_is_rewritten() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let args_file = dir.path().join("args.txt");
        let fake = dir.path().join("gh");
        std::fs::write(
            &fake,
            format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\n", args_file.display()),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let guarded = guard_command("gh pr edit 818 --body 'plain body'", dir.path(), immediate())
            .expect("the command must be rewritten");
        let status = std::process::Command::new("/bin/sh")
            .no_window()
            .arg("-c")
            .arg(&guarded.command)
            .env(
                "PATH",
                format!("{}:{}", dir.path().display(), std::env::var("PATH").unwrap_or_default()),
            )
            .current_dir(dir.path())
            .status()
            .unwrap();
        assert!(status.success());
        let received = std::fs::read_to_string(&args_file).unwrap();
        assert!(received.contains("plain body"), "{received}");
        assert!(received.contains("Release-Urgency: immediate"), "{received}");
    }
}

fn append_audit(
    output: &mut String,
    cwd: &std::path::Path,
    exit_code: Option<i32>,
    risk: shell_policy::ShellRisk,
    quota: Option<shell_policy::GithubQuota>,
) {
    if !output.ends_with('\n') && !output.is_empty() {
        output.push('\n');
    }
    output.push_str(&shell_policy::audit_footer_with_quota(
        cwd, exit_code, risk, quota,
    ));
}

/// Read the observer's last quota snapshot without spawning a process.
fn read_github_quota() -> Option<shell_policy::GithubQuota> {
    crate::util::github_cli::cached_quota()
        .map(|(remaining, limit)| shell_policy::GithubQuota { remaining, limit })
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn dot049l_receipt_matches_new_declared_script_files_only() {
        use sha2::{Digest, Sha256};
        let root = tempfile::tempdir().unwrap();
        let ctx = crate::tools::ExecCtx::new(root.path().to_owned(), None);
        std::fs::create_dir(root.path().join("reports")).unwrap();
        std::fs::write(root.path().join("existing.txt"), "existing").unwrap();
        #[cfg(unix)]
        let cmd = r#"python3 -c "from pathlib import Path; Path('reports/汇报 (1).md').write_bytes(b'result'); Path('debug.txt').write_bytes(b'tmp'); print('absent.pptx')""#;
        #[cfg(windows)]
        let cmd = "Set-Content -LiteralPath 'reports/汇报 (1).md' -Value result -NoNewline -Encoding ascii; Set-Content debug.txt tmp; echo absent.pptx";
        let args = serde_json::json!({"command":cmd,"output_paths":[
            "reports/汇报 (1).md","absent.pptx","existing.txt","reports/汇报 (1).md"
        ]});
        let out = super::execute(args, &ctx).await.unwrap();
        assert!(!out.is_error, "{}", out.content);
        let path = root.path().join("reports/汇报 (1).md").canonicalize().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"result");
        let hash = |bytes: &[u8]| format!("sha256:{:x}", Sha256::digest(bytes));
        let metadata = out.metadata.unwrap_or_default();
        assert_eq!(metadata["native_outputs"], serde_json::json!([{
            "path":"reports/汇报 (1).md", "target":hash(path.as_os_str().as_encoded_bytes()),
            "expected":hash(b"result")
        }]));
        assert!(metadata.get("native_file").is_none());
        assert!(!out.content.contains("sha256:"));
    }

    #[tokio::test]
    async fn dot049l_never_credit_failed_or_undeclared_output() {
        let root = tempfile::tempdir().unwrap();
        let ctx = crate::tools::ExecCtx::new(root.path().to_owned(), None);
        for args in [
            serde_json::json!({"command":"echo text > not_declared.txt"}),
            serde_json::json!({"command":"echo text > failed.txt; exit 1","output_paths":["failed.txt"]}),
            serde_json::json!({"command":"echo absent.pptx","output_paths":["absent.pptx"]}),
        ] {
            let out = super::execute(args, &ctx).await.unwrap();
            assert!(out.metadata.unwrap_or_default().get("native_outputs").is_none());
        }
        assert!(root.path().join("not_declared.txt").is_file());
        assert!(root.path().join("failed.txt").is_file());
    }

    #[test]
    fn dot049l_output_declaration_is_optional_and_bounded() {
        let params = super::definition().function.parameters;
        assert_eq!(params["required"], serde_json::json!(["command"]));
        let output = &params["properties"]["output_paths"];
        assert_eq!(output["type"], "array");
        assert_eq!(output["maxItems"], 8);
    }

    #[test]
    fn m287_heavy_builds_auto_background_only_with_durable_session_context() {
        assert!(super::should_auto_background(
            "cargo test --workspace",
            true,
            true
        ));
        assert!(!super::should_auto_background("git status", true, true));
        assert!(!super::should_auto_background(
            "cargo test --workspace",
            false,
            true
        ));
        assert!(!super::should_auto_background(
            "cargo test --workspace",
            true,
            false
        ));
    }
    #[cfg(windows)]
    #[tokio::test]
    async fn m143_windows_foreground_outputs_chinese_and_chains() {
        let cwd = tempfile::tempdir().unwrap();
        let ctx = crate::tools::ExecCtx::new(cwd.path().to_path_buf(), None);
        let out = super::execute(serde_json::json!({"command": "echo 中文"}), &ctx).await.unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(out.stdout.trim(), "中文");
        let out = super::execute(serde_json::json!({"command": "echo first && echo second"}), &ctx).await.unwrap();
        if crate::util::command_env::shell_invocation("").program == "pwsh.exe" {
            assert!(!out.is_error, "{}", out.content);
            assert!(out.content.contains("first") && out.content.contains("second"));
        } else {
            assert!(out.is_error);
            assert!(out.content.contains("5.1") && out.content.contains("if ($?)"));
        }
    }

    #[test]
    fn dot048_shell_explains_how_to_verify_related_cases_in_one_request() {
        for vision in [true, false] {
            let tools = crate::tools::definitions_for_capability(vision);
            let shell = tools.iter().find(|t| t.function.name == "bash").unwrap();
            let wire = serde_json::to_value(shell).unwrap();
            let help = wire["function"]["description"].as_str().unwrap();
            for concept in ["project tests", "one read-only check", "boundary cases",
                "nonzero", "exit_code=0", "approval"] {
                assert!(help.contains(concept), "missing verification guidance: {concept}");
            }
            assert_eq!(wire["function"]["parameters"]["required"], serde_json::json!(["command"]));
        }
    }

    #[tokio::test]
    async fn dot048_grouped_python_flags_use_the_same_foreground_execution() {
        use crate::tools::shell_policy::{classify_command, ShellCommandPolicy};
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::tools::ExecCtx::new(dir.path().to_owned(), None);
        std::fs::create_dir(dir.path().join("tools")).unwrap();
        std::fs::write(dir.path().join("tools/check.py"),
            "import sys\nassert sys.flags.isolated and sys.dont_write_bytecode\nprint(sys.argv[1])\n").unwrap();
        let python = if cfg!(windows) { "python" } else { "python3" };
        let baseline = classify_command(&format!("{python} -I -B tools/check.py normal"));
        assert!(matches!(baseline, ShellCommandPolicy::Allow { .. }), "{baseline:?}");
        for flags in ["-IB", "-BI", "-I -B"] {
            let command = format!("{python} {flags} tools/check.py normal");
            assert_eq!(classify_command(&command), baseline);
            let out = super::execute(serde_json::json!({"command": command}), &ctx).await.unwrap();
            assert!(!out.is_error, "{}", out.content);
            assert_eq!(out.stdout.trim(), "normal");
        }
        assert!(matches!(classify_command(&format!("{python} -IB -c 'assert 1'")), ShellCommandPolicy::Ask { .. }));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dot048_quiet_grouped_checks_keep_approval_and_report_the_failing_case() {
        use crate::tools::shell_policy::{classify_command, ShellCommandPolicy};
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::tools::ExecCtx::new(dir.path().to_owned(), None);
        let path = dir.path().join("sample.py");
        let command = "python3 -I -B -c 'import runpy; f=runpy.run_path(\"sample.py\")[\"clamp\"]; assert f(2)==2; assert f(-1)==0'";
        assert!(matches!(classify_command(command), ShellCommandPolicy::Ask { .. }));
        // Run the synthetic fixture at the executor boundary, just as for an approved call.
        for (expr, fails) in [("max(n, 0)", false), ("n", true)] {
            std::fs::write(&path, format!("def clamp(n): return {expr}\n")).unwrap();
            let out = super::execute(serde_json::json!({"command": command}), &ctx).await.unwrap();
            assert_eq!(out.is_error, fails, "{}", out.content);
            if fails {
                assert!(out.content.contains("AssertionError"));
                assert!(out.content.contains("exit_code=1"));
            } else {
                assert!(out.stdout.is_empty());
                assert!(out.content.contains("exit_code=0"));
            }
        }
    }

    #[test]
    fn bash_definition_exposes_bounded_timeout_control() {
        let definition = super::definition();
        let timeout = &definition.function.parameters["properties"]["timeout_sec"];
        assert_eq!(timeout["type"], "integer");
        assert_eq!(timeout["minimum"], 1);
        assert_eq!(timeout["maximum"], super::MAX_TIMEOUT_SECS);
    }

    #[test]
    fn bounded_stream_truncates_multibyte_output_on_a_character_boundary() {
        let input = "界".repeat(super::OUTPUT_LIMIT);
        let bounded = super::bounded_stream(input.as_bytes());
        assert!(bounded.len() <= super::OUTPUT_LIMIT);
        assert!(std::str::from_utf8(bounded.as_bytes()).is_ok());
        assert!(bounded.ends_with('界'));
    }

    #[test]
    fn docker_invocation_mounts_only_the_project_directory() {
        // WorkBuddy-gap P0-2: optional container isolation. The wrapper must
        // mount ONLY the project dir (rw, same absolute path), set it as the
        // workdir, and run the exact command via bash -lc. No home dir, no
        // extra host mounts.
        let inv = super::sandbox::docker_invocation(
            "cargo test && printf done",
            std::path::Path::new("/Users/leo/Projects/Demo"),
            "ubuntu:24.04",
        );
        assert_eq!(inv.program, "docker");
        let args = inv.args.join(" ");
        assert!(args.starts_with("run --rm --init"));
        assert!(args.contains("-v /Users/leo/Projects/Demo:/Users/leo/Projects/Demo"));
        assert!(args.contains("-w /Users/leo/Projects/Demo"));
        assert!(args.ends_with("ubuntu:24.04 bash -lc cargo test && printf done"));
        // Exactly one volume mount.
        assert_eq!(inv.args.iter().filter(|a| *a == "-v").count(), 1);
    }

    #[test]
    fn sandbox_defaults_are_off_with_a_stock_image() {
        let settings = crate::config::settings::Settings::default();
        assert_eq!(
            settings.sandbox_mode,
            crate::config::settings::SandboxMode::Off
        );
        assert_eq!(settings.sandbox_image, "ubuntu:24.04");
    }

    /// Real-runtime smoke: only meaningful on a machine that can actually run
    /// a container; everywhere else it skips. Runs a trivial command through
    /// the ACTUAL docker wrapper and checks the output and that host paths
    /// don't leak beyond the mounted project dir. Unix-only: Windows CI
    /// runners DO ship docker, but sandbox mode itself reports unsupported
    /// there and $HOME does not exist.
    ///
    /// The guard checks daemon *reachability*, not just that the CLI is
    /// installed: on a dev box with Docker Desktop or Colima installed but
    /// stopped, a presence-only guard let this smoke through and it panicked
    /// on the connection error instead of skipping.
    #[cfg(unix)]
    #[tokio::test]
    async fn docker_sandbox_executes_a_real_command_when_docker_is_present() {
        if !super::sandbox::runtime_available("docker") {
            eprintln!("skipping docker sandbox smoke: docker CLI not on PATH");
            return;
        }
        if !super::sandbox::daemon_available("docker") {
            eprintln!(
                "skipping docker sandbox smoke: docker CLI is installed but the daemon is not \
                 reachable — start it (Docker Desktop, or `colima start`) to really run this test"
            );
            return;
        }
        // Under $HOME so the path sits inside Docker Desktop's default
        // file-sharing scope (paths outside it mount as EMPTY dirs — a
        // documented limitation surfaced by this smoke's first version).
        let home = std::env::var("HOME").expect("HOME set on unix");
        let cwd = std::path::PathBuf::from(home)
            .join(".cache")
            .join(format!("cf-sandbox-smoke-{}", std::process::id()));
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(cwd.join("probe.txt"), "sandboxed").unwrap();

        let mut settings = crate::config::settings::Settings::default();
        settings.sandbox_mode = crate::config::settings::SandboxMode::Docker;
        let mut ctx = crate::tools::ExecCtx::new(cwd.clone(), None);
        ctx.settings = Some(settings);

        let host_home = std::env::var("HOME").expect("HOME set on unix");
        let out = super::execute(
            serde_json::json!({
                "command": format!("cat probe.txt && ls {host_home} 2>/dev/null; true")
            }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("sandboxed"));
        // Only the mount chain is visible in the container's view of the
        // host home — real host content (e.g. the Projects tree) must not
        // leak in.
        assert!(
            !out.content.contains("Projects"),
            "host home content leaked into sandbox: {}",
            out.content
        );
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// The other half of the recovery, proved against a live daemon: a command
    /// that fails while *printing* the daemon error must keep its own output.
    ///
    /// This is what the `daemon_available` confirmation buys. The text
    /// prefilter alone says "unreachable" here — same wording, same empty
    /// stdout, same non-zero exit as the real thing — and mislabelling it would
    /// throw away the output the user asked for and blame their Docker install
    /// for a failure that had nothing to do with it.
    ///
    /// Runs only where a container can really start; skips elsewhere.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_live_daemon_keeps_command_output_that_looks_like_a_connection_error() {
        if !super::sandbox::runtime_available("docker")
            || !super::sandbox::daemon_available("docker")
        {
            eprintln!("skipping live-daemon false-positive test: no reachable docker daemon");
            return;
        }

        let home = std::env::var("HOME").expect("HOME set on unix");
        let cwd = std::path::PathBuf::from(home)
            .join(".cache")
            .join(format!("cf-sandbox-falsepos-{}", std::process::id()));
        std::fs::create_dir_all(&cwd).expect("create cwd");

        let mut settings = crate::config::settings::Settings::default();
        settings.sandbox_mode = crate::config::settings::SandboxMode::Docker;
        let mut ctx = crate::tools::ExecCtx::new(cwd.clone(), None);
        ctx.settings = Some(settings);

        // Verbatim docker wording, on stderr, no stdout, non-zero exit: every
        // signal the prefilter keys on, produced by a container that ran fine.
        let echoed = "Cannot connect to the Docker daemon at unix:///var/run/docker.sock";
        let out = super::execute(
            serde_json::json!({ "command": format!("echo '{echoed}' >&2; exit 7") }),
            &ctx,
        )
        .await
        .expect("tool returns output");
        let _ = std::fs::remove_dir_all(&cwd);

        assert!(out.is_error, "exit 7 is still a failure");
        assert_ne!(
            out.content,
            super::sandbox::MISSING_DOCKER_ERROR,
            "a reachable daemon must never be reported as missing"
        );
        assert!(
            out.content.contains("Cannot connect to the Docker daemon"),
            "the command's own output must survive: {}",
            out.content
        );
        assert!(
            out.content.contains("exit_code=7"),
            "the real exit code must survive: {}",
            out.content
        );
    }

    /// The regression the smoke guard above depends on: "the CLI is installed"
    /// and "the daemon is reachable" are different questions, and a guard that
    /// asks the first one panics on every machine where Docker Desktop or
    /// Colima is installed but not started. `rustc` is a deterministic stand-in
    /// for exactly that shape — it answers `--version` but has no `info`
    /// subcommand — and is always present wherever this suite runs.
    #[test]
    fn daemon_probe_rejects_a_cli_that_answers_version_but_cannot_be_reached() {
        assert!(
            super::sandbox::runtime_available("rustc"),
            "rustc must be present wherever cargo test runs"
        );
        assert!(
            !super::sandbox::daemon_available("rustc"),
            "presence of the binary must not be read as a reachable daemon"
        );
        // A missing binary is "not reachable", never a panic.
        assert!(!super::sandbox::daemon_available(
            "definitely-not-a-real-binary-xyz"
        ));
    }

    /// Both docker CLI generations must be recognized. The first string is the
    /// verbatim stderr of `docker run` against a stopped Colima on CLI 29.6.1;
    /// the second is the wording CLI <= 26 and Docker Desktop still emit.
    #[test]
    fn daemon_unreachable_is_recognized_across_docker_cli_wordings() {
        let modern = b"failed to connect to the docker API at unix:///var/run/docker.sock; \
check if the path is correct and if the daemon is running: dial unix \
/var/run/docker.sock: connect: no such file or directory\n";
        let classic = b"Cannot connect to the Docker daemon at unix:///var/run/docker.sock. \
Is the docker daemon running?\n";
        let wrapped = b"error during connect: Get \"http://%2Fvar%2Frun%2Fdocker.sock/v1.47/\
containers/create\": dial unix /var/run/docker.sock: connect: connection refused\n";

        for stderr in [modern.as_slice(), classic.as_slice(), wrapped.as_slice()] {
            assert!(
                super::sandbox::looks_like_daemon_unreachable(b"", stderr),
                "unrecognized daemon failure: {}",
                String::from_utf8_lossy(stderr)
            );
        }
    }

    /// Why the live path confirms with a probe instead of trusting the text: a
    /// sandboxed command can legitimately *print* these words — grepping a CI
    /// log, replaying a captured build failure — and misreading that as "your
    /// Docker isn't running" would throw away the output the user asked for and
    /// blame the wrong thing entirely.
    #[test]
    fn a_command_that_merely_prints_the_daemon_error_is_not_mistaken_for_one() {
        let echoed = b"Cannot connect to the Docker daemon at unix:///var/run/docker.sock\n";
        // Produced stdout, so the container plainly ran: not a connect failure.
        assert!(!super::sandbox::looks_like_daemon_unreachable(
            echoed,
            b"grep: matched 1 line\n"
        ));
        // On stderr with no stdout the text alone is genuinely ambiguous, so
        // the prefilter forwards it — and `daemon_available` settles it.
        assert!(super::sandbox::looks_like_daemon_unreachable(b"", echoed));
    }

    #[test]
    fn ordinary_command_failures_are_left_alone() {
        assert!(!super::sandbox::looks_like_daemon_unreachable(
            b"",
            b"error[E0308]: mismatched types\n --> src/main.rs:4:9\n"
        ));
        assert!(!super::sandbox::looks_like_daemon_unreachable(
            b"",
            b"bash: line 1: cargo: command not found\n"
        ));
        // Socket permission trouble is a different fix (group membership), so
        // it must keep the CLI's own wording rather than "please start Docker".
        assert!(!super::sandbox::looks_like_daemon_unreachable(
            b"",
            b"permission denied while trying to connect to the Docker daemon socket at \
unix:///var/run/docker.sock\n"
        ));
        assert!(!super::sandbox::looks_like_daemon_unreachable(b"", b""));
    }

    /// The user-visible gap: the pre-flight guard only asks whether the docker
    /// CLI is installed, so on the very common "Docker Desktop/Colima installed
    /// but never started" box a sandboxed command sails past it, `docker run`
    /// fails on the socket, and the user is handed the CLI's raw English dump
    /// instead of the actionable notice this repo already wrote for exactly
    /// this situation.
    ///
    /// Runs only where the bug actually bites — CLI present, daemon down —
    /// and skips elsewhere rather than pretending to cover it. Stop the daemon
    /// (`colima stop`, or quit Docker Desktop) to really exercise this.
    #[cfg(unix)]
    #[tokio::test]
    async fn stopped_daemon_reports_the_actionable_notice_not_a_raw_socket_error() {
        if !super::sandbox::runtime_available("docker") {
            eprintln!("skipping stopped-daemon test: docker CLI not on PATH");
            return;
        }
        if super::sandbox::daemon_available("docker") {
            eprintln!(
                "skipping stopped-daemon test: the docker daemon is reachable — stop it \
                 (`colima stop`, or quit Docker Desktop) to really run this test"
            );
            return;
        }

        let cwd = std::env::temp_dir().join(format!("cf-sandbox-daemon-down-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).expect("create cwd");

        let mut settings = crate::config::settings::Settings::default();
        settings.sandbox_mode = crate::config::settings::SandboxMode::Docker;
        let mut ctx = crate::tools::ExecCtx::new(cwd.clone(), None);
        ctx.settings = Some(settings);

        let out = super::execute(serde_json::json!({ "command": "echo hi" }), &ctx)
            .await
            .expect("tool returns output");
        let _ = std::fs::remove_dir_all(&cwd);

        assert!(out.is_error, "a stopped daemon must not read as success");
        assert_eq!(
            out.content,
            super::sandbox::MISSING_DOCKER_ERROR,
            "stopped daemon must surface the actionable notice, not the raw docker error"
        );
    }

    /// The same recovery, but entered the way the running app enters it: the
    /// `"sandbox_mode": "docker"` string the Settings page persists, read back
    /// through `Settings` deserialization, carried in `ExecCtx` exactly as
    /// `agent::tool_backend` builds it, and dispatched by name through
    /// `tools::dispatch`. Covers the plumbing the direct-`execute` test above
    /// stubs — everything from the persisted toggle down, short of the window.
    ///
    /// (`ToolBackend` itself stays out of reach here: it owns a Tauri
    /// `AppHandle`, and constructing that inside the test EXE is what triggered
    /// the Windows `STATUS_ENTRYPOINT_NOT_FOUND` loader abort in hotfix #166.)
    #[cfg(unix)]
    #[tokio::test]
    async fn persisted_docker_sandbox_setting_reaches_the_tool_and_reports_the_notice() {
        if !super::sandbox::runtime_available("docker") {
            eprintln!("skipping persisted-setting test: docker CLI not on PATH");
            return;
        }
        if super::sandbox::daemon_available("docker") {
            eprintln!("skipping persisted-setting test: the docker daemon is reachable");
            return;
        }

        // Round-trip through JSON so the persisted spelling is what is tested,
        // not a hand-built enum a rename could silently desync from.
        let mut persisted = serde_json::to_value(crate::config::settings::Settings::default())
            .expect("settings serialize");
        persisted["sandbox_mode"] = serde_json::json!("docker");
        let settings: crate::config::settings::Settings =
            serde_json::from_value(persisted).expect("settings round-trip");
        assert_eq!(
            settings.sandbox_mode,
            crate::config::settings::SandboxMode::Docker,
            "the Settings page writes \"docker\"; the tool must read it as Docker"
        );

        let cwd = std::env::temp_dir().join(format!("cf-sandbox-dispatch-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).expect("create cwd");
        let mut ctx = crate::tools::ExecCtx::new(cwd.clone(), None);
        ctx.settings = Some(settings);

        let out = crate::tools::dispatch("bash", serde_json::json!({ "command": "echo hi" }), &ctx)
            .await
            .expect("dispatch returns output");
        let _ = std::fs::remove_dir_all(&cwd);

        assert!(out.is_error);
        assert_eq!(out.content, super::sandbox::MISSING_DOCKER_ERROR);
    }

    #[test]
    fn missing_docker_is_a_hard_actionable_error_never_a_silent_host_fallback() {
        // Falling back to the host would silently void the isolation the
        // user opted into — the error must name the fix instead.
        assert!(super::sandbox::MISSING_DOCKER_ERROR.contains("docker"));
        assert!(super::sandbox::MISSING_DOCKER_ERROR.contains("沙箱"));
        assert!(!super::sandbox::runtime_available(
            "definitely-not-a-real-binary-xyz"
        ));
    }

    use super::*;
    use uuid::Uuid;

    #[tokio::test]
    async fn full_access_still_honors_built_in_deny_list() {
        let cwd = std::env::temp_dir().join(format!("codefactory-bash-deny-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).expect("create cwd");

        let output = execute(
            json!({
                "command": "Write-Output 'shutdown'",
            }),
            &ExecCtx::new(cwd.clone(), None),
        )
        .await
        .expect("tool returns output");

        let _ = std::fs::remove_dir_all(cwd);

        assert!(output.is_error);
        assert!(output.content.contains("Command denied by safety policy"));
    }

    #[tokio::test]
    async fn successful_command_output_includes_shell_audit_metadata() {
        if std::process::Command::new("powershell")
            .no_window()
            .args([
                "-NonInteractive",
                "-NoProfile",
                "-Command",
                "$PSVersionTable.PSVersion",
            ])
            .output()
            .is_err()
        {
            eprintln!("skipping powershell audit test: powershell executable not found");
            return;
        }

        let cwd = std::env::temp_dir().join(format!("codefactory-bash-audit-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).expect("create cwd");

        let output = execute(
            json!({
                "command": "Write-Output 'ok'",
            }),
            &ExecCtx::new(cwd.clone(), None),
        )
        .await
        .expect("tool returns output");

        let _ = std::fs::remove_dir_all(cwd);

        assert!(!output.is_error);
        assert!(output.content.contains("ok"));
        assert!(output.content.contains("[shell-audit]"));
        assert!(output.content.contains("risk=low"));
        assert!(output.content.contains("exit_code=0"));
        assert!(output.content.contains("cwd="));
    }

    /// The model writes POSIX/bash-flavoured shell — every prompt, doc and
    /// example in this project assumes it. Running that under zsh silently
    /// changes what it means.
    ///
    /// Field evidence, 2026-07: `zsh: read-only variable: status` killed eight
    /// agent-written CI polling scripts in one session, because `status` is a
    /// read-only special in zsh (an alias for `$?`) and is also the most
    /// natural name for the variable those scripts need. `emulate sh` does not
    /// lift it.
    ///
    /// These assert the DIALECT the tool runs, not which binary provides it.
    #[cfg(unix)]
    #[tokio::test]
    async fn shell_runs_posix_dialect_not_zsh_specials() {
        let cwd = std::env::temp_dir().join(format!("codefactory-dialect-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).expect("create cwd");

        // 1. `status` must be an ordinary variable.
        let assigned = execute(
            json!({ "command": "status=ok; printf 'got:%s' \"$status\"" }),
            &ExecCtx::new(cwd.clone(), None),
        )
        .await
        .expect("tool returns output");
        assert!(
            !assigned.is_error && assigned.content.contains("got:ok"),
            "status= must not be read-only: {}",
            assigned.content,
        );

        // 2. Unquoted expansion word-splits. zsh returns 1 here and says
        //    nothing about it — the failure mode is a wrong answer, not an
        //    error.
        let split = execute(
            json!({ "command": "f='a b'; set -- $f; printf 'count:%s' \"$#\"" }),
            &ExecCtx::new(cwd.clone(), None),
        )
        .await
        .expect("tool returns output");
        assert!(
            split.content.contains("count:2"),
            "unquoted expansion must word-split: {}",
            split.content,
        );

        // 3. A glob that matches nothing passes through instead of aborting
        //    the whole command, so a later step still runs.
        let glob = execute(
            json!({ "command": "ls *.codefactory-no-such-suffix 2>/dev/null; printf 'reached'" }),
            &ExecCtx::new(cwd.clone(), None),
        )
        .await
        .expect("tool returns output");
        assert!(
            glob.content.contains("reached"),
            "an unmatched glob must not abort the command: {}",
            glob.content,
        );

        let _ = std::fs::remove_dir_all(cwd);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_command_uses_available_platform_shell() {
        let cwd = std::env::temp_dir().join(format!("codefactory-bash-unix-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).expect("create cwd");

        let output = execute(
            json!({
                "command": "printf codefactory-shell-ok",
            }),
            &ExecCtx::new(cwd.clone(), None),
        )
        .await
        .expect("tool returns output");

        let _ = std::fs::remove_dir_all(cwd);

        assert!(
            !output.is_error,
            "expected platform shell success, got: {}",
            output.content
        );
        assert!(output.content.contains("codefactory-shell-ok"));
        assert!(output.content.contains("[shell-audit]"));
        assert!(output.content.contains("exit_code=0"));
    }

    /// Polls until the backgrounded descendant has recorded its pid, or
    /// `deadline` passes. Commands run through a LOGIN shell (`zsh -lc`), so
    /// profile startup plus two forks sit between the spawn and that write —
    /// ~30ms on an idle machine but ~250ms under load.
    #[cfg(unix)]
    async fn wait_for_recorded_pid(pid_path: &std::path::Path, deadline: Duration) -> Option<i32> {
        let start = std::time::Instant::now();
        loop {
            // A torn read of a half-written file parses as a different, live
            // pid, so only accept a line `echo` has already terminated.
            if let Some(pid) = std::fs::read_to_string(pid_path)
                .ok()
                .filter(|raw| raw.ends_with('\n'))
                .and_then(|raw| raw.trim().parse::<i32>().ok())
            {
                return Some(pid);
            }
            if start.elapsed() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Waits for `pid` to leave the process table, reporting whether it did so
    /// inside `deadline`. `kill(pid, 0)` still answers 0 for a process that has
    /// been SIGKILLed but not yet torn down — on macOS it shows as `E`/exiting,
    /// already reparented to pid 1 — and that teardown window is microseconds
    /// wide, so a single sample lands inside it under load. A descendant that
    /// genuinely survived stays alive for its whole `sleep 30`, so waiting for
    /// the exit proves the same thing without racing teardown.
    #[cfg(unix)]
    async fn wait_for_process_exit(pid: i32, deadline: Duration) -> bool {
        let start = std::time::Instant::now();
        loop {
            if unsafe { libc::kill(pid, 0) } != 0 {
                return true;
            }
            if start.elapsed() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Reports whether a background service is still up, by requiring it to
    /// stay up rather than sampling once.
    ///
    /// The same teardown window `wait_for_process_exit` exists for also breaks
    /// the opposite question, and there it FALSE-PASSES: a service that the
    /// tool has just SIGKILLed still answers `kill(pid, 0)` with 0 until it
    /// leaves the process table, so a single sample reads it as alive.
    /// Mutating `output_with_timeout` to group-kill on its success path —
    /// capturing the pgid before the wait, since `Child::id()` is None once
    /// the child is reaped — left the survival assertions GREEN. Every service
    /// in these tests is a `sleep 30`, so one that really survived is still
    /// there after the settle and one that was killed is long gone.
    #[cfg(unix)]
    async fn service_stayed_up(pid: i32) -> bool {
        !wait_for_process_exit(pid, Duration::from_millis(500)).await
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn timeout_terminates_descendants_in_the_shell_process_group() {
        // Two separate races used to make this flake under a loaded parallel
        // run, neither of which says anything about group termination:
        //
        //   1. The descendant raced the timeout. If the kill fired before `sh`
        //      was spawned into the process group, it survived and wrote its
        //      pid afterwards. #213 widened the budget to 2s for this; the
        //      window here stays comfortably clear of `sleep 30`, and the pid
        //      is now waited for rather than assumed.
        //   2. The liveness probe raced teardown — see wait_for_process_exit.
        //      This one outlived #213: at 2s the test still failed 7/8 under
        //      load, every time with "survived", because a killed descendant
        //      still answers kill(pid, 0) for a few microseconds.
        //
        // Both are now waited out instead of assumed, so the timeout path
        // under test is unchanged and the assertions below mean what they say.
        //
        // #216 then set this to 3s, which still loses race 1 under heavier
        // fork/exec load — 3 runs in 5, every one of them "descendant never
        // recorded its pid". The budget is only the window the descendant has
        // to reach `echo $$`, and it pays TWO shell startups to get there
        // (`zsh -lc` then `sh -c`), the login one costing 250ms+ under load.
        // 5s matches the SHELL_START_BUDGET its sibling tests settled on and
        // stays as far from `sleep 30` as 3s did; the tool still times out
        // here, since `& wait` blocks until the kill, so the path under test
        // is unchanged. This test's runtime equals this budget, so it buys
        // headroom at 1s per second — enough for the load that broke 3s, not
        // a guarantee at any load.
        const RUN_TIMEOUT: Duration = Duration::from_secs(5);

        let cwd = std::env::temp_dir().join(format!("codefactory-bash-timeout-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).expect("create cwd");
        let pid_path = cwd.join("descendant.pid");
        let command = format!("sh -c 'echo $$ > {}; sleep 30' & wait", pid_path.display());

        let recorded_pid = tokio::spawn({
            let pid_path = pid_path.clone();
            async move { wait_for_recorded_pid(&pid_path, RUN_TIMEOUT).await }
        });

        let output = execute_with_timeout(
            json!({"command": command}),
            &ExecCtx::new(cwd.clone(), None),
            RUN_TIMEOUT,
        )
        .await
        .expect("tool returns timeout output");

        let pid = recorded_pid
            .await
            .expect("pid watcher task")
            .expect("descendant never recorded its pid inside the run window");
        let exited = wait_for_process_exit(pid, Duration::from_secs(2)).await;
        let _ = std::fs::remove_dir_all(cwd);

        assert!(output.is_error);
        assert!(output.content.contains("Command timed out"));
        assert_eq!(
            output
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("code"))
                .and_then(Value::as_str),
            Some("command_timeout")
        );
        assert_eq!(
            output
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("command_repair_required"))
                .and_then(Value::as_bool),
            Some(true)
        );
        assert!(exited, "timed-out descendant process {pid} survived");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn foreground_failure_redacts_before_cutting() {
        let cwd = tempfile::tempdir().unwrap();
        let result = execute(
            json!({"command": "awk 'BEGIN { print \"START\"; printf \"Authorization: Bearer \"; for(i=0;i<4000;i++) printf \"SyntheticOnly\"; print \"\\nEND\" }' >&2; exit 9"}),
            &ExecCtx::new(cwd.path().into(), None),
        )
        .await
        .unwrap();
        assert_eq!(result.return_code, Some(9));
        for text in [&result.stderr, &result.content] {
            assert!(text.contains("END"));
            assert!(text.contains("<redacted>"));
            assert!(!text.contains("SyntheticOnly"));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn foreground_failure_retains_both_ends_once() {
        for extra in ["", "echo ERR_END >&2", "noise >&2; echo ERR_END >&2"] {
            let cwd = tempfile::tempdir().unwrap();
            let command = format!(
                "echo run >> runs; noise() {{ awk 'BEGIN {{ for(i=0;i<12001;i++) printf \"界🙂\" }}'; }}; echo OUT_START; noise; echo OUT_END; {extra}\nexit 23"
            );
            let result = execute(json!({"command": command}), &ExecCtx::new(cwd.path().into(), None))
                .await
                .unwrap();
            assert_eq!(std::fs::read_to_string(cwd.path().join("runs")).unwrap(), "run\n");
            assert_eq!(result.return_code, Some(23));
            assert!(result.is_error);
            assert!(result.stdout.contains("OUT_END"));
            assert!(result.content.contains("OUT_START"));
            assert!(result.content.contains("OUT_END"));
            assert!(result.content.contains("truncated"));
            assert!(result.content.contains("[shell-audit]"));
            assert!(!result.content.contains('�'));
            assert!(result.content.len() <= super::OUTPUT_LIMIT);
            if !extra.is_empty() {
                assert!(result.stderr.contains("ERR_END"));
                assert!(result.content.contains("ERR_END"));
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn command_not_found_preserves_typed_error_and_shell_fields() {
        let cwd = tempfile::tempdir().unwrap();
        let output = execute(
            json!({"command": "codefactory-command-that-does-not-exist"}),
            &ExecCtx::new(cwd.path().to_path_buf(), None),
        )
        .await
        .expect("ordinary shell failure is model-visible");

        assert!(output.is_error);
        assert_eq!(output.return_code, Some(127));
        assert!(output.stderr.contains("command not found"));
        assert_eq!(
            output
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("code"))
                .and_then(Value::as_str),
            Some("command_not_found")
        );
        assert_eq!(
            output
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("system_owned"))
                .and_then(Value::as_bool),
            Some(true)
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn background_service_survives_after_the_shell_tool_returns() {
        const SHELL_START_BUDGET: Duration = Duration::from_secs(5);
        let cwd = std::env::temp_dir().join(format!("codefactory-bash-service-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).expect("create cwd");

        let output = execute_with_timeout(
            json!({
                "command": "sleep 30 > service.log 2>&1 & echo $! > service.pid"
            }),
            &ExecCtx::new(cwd.clone(), None),
            SHELL_START_BUDGET,
        )
        .await
        .expect("tool returns output");
        assert!(!output.is_error, "service start failed: {}", output.content);

        let pid = wait_for_recorded_pid(&cwd.join("service.pid"), Duration::from_secs(2))
            .await
            .expect("service pid written");
        let survived = service_stayed_up(pid).await;
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
        let _ = std::fs::remove_dir_all(cwd);

        assert!(survived, "background service {pid} did not survive");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn background_service_without_redirect_cannot_hold_output_pipes_forever() {
        const SHELL_START_BUDGET: Duration = Duration::from_secs(5);
        let cwd =
            std::env::temp_dir().join(format!("codefactory-bash-service-pipes-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).expect("create cwd");

        let result = tokio::time::timeout(
            Duration::from_secs(8),
            execute_with_timeout(
                json!({"command": "sleep 30 & echo $! > service.pid"}),
                &ExecCtx::new(cwd.clone(), None),
                SHELL_START_BUDGET,
            ),
        )
        .await;

        let output = result
            .expect("background process held output pipes past the tool timeout")
            .expect("tool returns output");
        assert!(!output.is_error, "service start failed: {}", output.content);
        let pid = wait_for_recorded_pid(&cwd.join("service.pid"), Duration::from_secs(2))
            .await
            .expect("service pid written");
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
        let _ = std::fs::remove_dir_all(cwd);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn background_service_holding_only_stderr_preserves_completed_stdout() {
        const SHELL_START_BUDGET: Duration = Duration::from_secs(5);
        let cwd = std::env::temp_dir().join(format!(
            "codefactory-bash-service-one-pipe-{}",
            Uuid::new_v4()
        ));
        std::fs::create_dir_all(&cwd).expect("create cwd");

        let result = tokio::time::timeout(
            Duration::from_secs(8),
            execute_with_timeout(
                json!({
                    "command": "echo ready; sleep 30 >/dev/null & echo $! > service.pid"
                }),
                &ExecCtx::new(cwd.clone(), None),
                SHELL_START_BUDGET,
            ),
        )
        .await;

        let output = result
            .expect("single inherited pipe held the shell tool forever")
            .expect("tool returns output");
        assert!(!output.is_error, "service start failed: {}", output.content);
        let pid = wait_for_recorded_pid(&cwd.join("service.pid"), Duration::from_secs(2))
            .await
            .expect("service pid written");
        let survived = service_stayed_up(pid).await;
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
        let _ = std::fs::remove_dir_all(cwd);
        assert!(
            output.content.contains("ready"),
            "stdout was discarded: {}",
            output.content
        );
        assert!(survived, "background service {pid} did not survive");
    }
}
