// SPDX-License-Identifier: Apache-2.0
pub mod unattended_smoke_cli;

/// U34: the local-only headless dispatch entry (CF-HDE-*). Public so both the
/// GUI process and the CLI client share exactly one implementation of the
/// protocol and its security checks.
pub mod headless_dispatch;

/// Platform-neutral wrapper for the dispatch CLI client entry. On platforms
/// without a private per-user socket implementation this is a no-op, so the GUI
/// still starts normally.
pub fn run_headless_dispatch_cli(identifier: &str) -> bool {
    #[cfg(not(test))]
    if std::env::args().nth(1).as_deref() == Some("--measure-first-request-latency") {
        // Windows gives the main thread a 1 MiB stack, which the AgentLoop future
        // overflows in debug builds. Use the same 8 MiB the other headless entries use.
        let outcome = std::thread::Builder::new()
            .stack_size(8 * 1024 * 1024)
            .spawn(|| {
                let runtime = tokio::runtime::Builder::new_multi_thread().thread_stack_size(8 * 1024 * 1024).enable_all().build().expect("latency runtime");
                runtime.block_on(agent::first_request_latency::measure())
            })
            .expect("latency thread")
            .join()
            .expect("latency measurement thread panicked");
        match outcome {
            Ok(receipt) => println!("{}", serde_json::to_string_pretty(&receipt).expect("latency receipt")),
            Err(error) => { eprintln!("first request measurement failed: {error:#}"); std::process::exit(1); }
        }
        return true;
    }
    #[cfg(unix)]
    {
        headless_dispatch::run_client_cli(identifier)
    }
    #[cfg(not(unix))]
    {
        let _ = identifier;
        false
    }
}

mod agent;
mod ai_text;
mod browser;
mod runtime_manifest;
mod build_cache;
mod codex_auth;
mod commands;
#[doc(hidden)]
pub mod liveness_test_support {
    pub use crate::commands::liveness::{
        evaluate_session_liveness, normalize_wake_at, LivenessEvaluation, LivenessOwner,
        LivenessOwnerKind, LivenessViolation, SessionLivenessSnapshot,
    };
    pub use crate::commands::liveness_store::{claim_owner, metrics, record_event, LivenessEventInput};
}
mod config;
mod credential_broker;
mod desktop_context;
mod errors;
mod git_remote;
mod http_util;
mod mcp;
mod menu;
mod clipboard_attachments;
mod command_sandbox;
mod menu_spec;
mod notify;
mod openrouter;
mod panic_log;
mod startup_recovery;
/// Keep a dead stdout/stderr pipe from aborting the process.
///
/// 2026-11-10, v1.114.0: two crash records landed in the same second —
/// `panic-20261110-142456.853.log` on `tokio-rt-worker` and `.854.log` on
/// `main` — and both say `failed printing to stderr: Broken pipe (os error 32)`.
/// That is not a logging bug, it is a killed process: `print!`/`eprintln!`
/// **panic** on a failed write, `[profile.release]` builds with `panic =
/// "abort"`, and the panic hook's own stderr copy fails the same way, so the
/// real cause is overwritten by "failed printing to stderr" and lost.
///
/// Whoever launched us may stop reading — the app's own child entry points, a
/// driver script that timed out, a closed terminal tab — and that lifetime is
/// not ours to trust. So at load time we check whether fd 1 / fd 2 still have a
/// reader and, when they do not, repoint them at the null device. Healthy
/// streams are untouched: terminal runs, `tracing` and CLI stdout contracts are
/// unchanged.
///
/// Boundaries (deliberate, not oversights):
/// - Only a reader that is *already gone* at startup is repaired. A pipe that
///   dies later still reaches the panicking macros; preventing that needs a
///   writer that cannot fail, which the std macros do not allow.
/// - Unix only. Windows console/pipe handles need a different repair and are
///   not claimed.
/// - Regular files and ttys are never touched: those writes are the diagnostics
///   worth keeping.
///
/// Installed from a load-time hook rather than from each entry point: the two
/// earliest entry points (`main.rs`, `unattended_smoke_cli.rs`) are frozen
/// trust-root files an ordinary pull request may not edit, and a load-time hook
/// covers every entry point — including future binaries — before any line of
/// Rust can print, which is exactly the window this defect lives in. The two
/// section spellings below are the mechanism the `ctor` crate wraps; owning the
/// four lines keeps a startup-critical hook free of a new dependency.
mod std_stream_guard {
    /// Repair whatever can be repaired, once. Cheap and idempotent.
    pub fn install() {
        #[cfg(unix)]
        unix::install();
    }

    #[cfg(all(unix, not(test)))]
    mod load_time {
        extern "C" fn install_before_main() {
            super::install();
        }

        #[used]
        #[cfg_attr(target_os = "linux", unsafe(link_section = ".init_array"))]
        #[cfg_attr(target_os = "macos", unsafe(link_section = "__DATA,__mod_init_func"))]
        static INSTALL_BEFORE_MAIN: extern "C" fn() = install_before_main;
    }

    #[cfg(unix)]
    mod unix {
        use std::os::fd::RawFd;

        pub fn install() {
            for fd in [libc::STDOUT_FILENO, libc::STDERR_FILENO] {
                detach_if_broken(fd);
            }
        }

        /// True when `fd` is the write end of a pipe whose reader has gone away.
        ///
        /// `fstat` filters to pipes first: `poll` reports `POLLERR` on a socket
        /// or a tty in situations that are not fatal, and a regular file's owner
        /// closing it has no effect on us at all. Only a `S_IFIFO` write end with
        /// a dead reader means the next write is guaranteed to fail.
        pub fn reader_is_gone(fd: RawFd) -> bool {
            if fd < 0 {
                return false;
            }
            let mut stat: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstat(fd, &mut stat) } != 0 {
                return false;
            }
            let kind = (stat.st_mode as u32) & (libc::S_IFMT as u32);
            if kind != libc::S_IFIFO as u32 {
                return false;
            }
            let mut polled = libc::pollfd { fd, events: libc::POLLOUT, revents: 0 };
            let ready = unsafe { libc::poll(&mut polled, 1, 0) };
            if ready <= 0 {
                return false;
            }
            polled.revents & (libc::POLLERR | libc::POLLHUP) != 0
        }

        /// Repoint `fd` at the null device when its reader is gone.
        ///
        /// Returns whether the descriptor was repaired. Failure is not fatal: an
        /// unrepaired stream behaves exactly as it did before this module existed.
        pub fn detach_if_broken(fd: RawFd) -> bool {
            if !reader_is_gone(fd) {
                return false;
            }
            let null_fd = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_WRONLY) };
            if null_fd < 0 {
                return false;
            }
            let rc = unsafe { libc::dup2(null_fd, fd) };
            unsafe { libc::close(null_fd) };
            rc >= 0
        }
    }

    #[cfg(all(test, unix))]
    mod tests {
        use super::unix::{detach_if_broken, reader_is_gone};

        /// A pipe nobody reads any more, returned as its write end.
        fn pipe_with_dead_reader() -> libc::c_int {
            let mut fds = [0 as libc::c_int; 2];
            assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0, "pipe() failed");
            unsafe { libc::close(fds[0]) };
            fds[1]
        }

        #[test]
        fn a_live_pipe_is_not_reported_broken() {
            // The guard must be inert on a healthy stream, or every CLI whose
            // stdout a driver parses would be silently repointed at /dev/null.
            let mut fds = [0 as libc::c_int; 2];
            assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
            assert!(!reader_is_gone(fds[1]), "a pipe with a reader must stay untouched");
            assert!(!detach_if_broken(fds[1]), "and must not be repaired");
            unsafe {
                libc::close(fds[0]);
                libc::close(fds[1]);
            }
        }

        #[test]
        fn a_pipe_whose_reader_closed_is_detected() {
            let write_fd = pipe_with_dead_reader();
            assert!(reader_is_gone(write_fd), "a closed read end must be detected");
            unsafe { libc::close(write_fd) };
        }

        #[test]
        fn a_regular_descriptor_is_never_repaired() {
            // /dev/null is not a pipe: the tty/file paths must be left alone.
            let null_fd = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_WRONLY) };
            assert!(null_fd >= 0);
            assert!(!reader_is_gone(null_fd));
            assert!(!detach_if_broken(null_fd));
            unsafe { libc::close(null_fd) };
        }

        /// The defect itself: before the repair this write returns `EPIPE`,
        /// which is what makes `eprintln!` panic and the release build abort.
        #[test]
        fn a_repaired_stream_accepts_writes_again() {
            let write_fd = pipe_with_dead_reader();

            let payload = b"still alive\n";
            let refused = unsafe {
                libc::write(write_fd, payload.as_ptr() as *const libc::c_void, payload.len())
            };
            assert_eq!(refused, -1, "a dead pipe must refuse the write (this is the crash)");
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EPIPE),
                "and must refuse it with EPIPE, the error the std macros turn into a panic"
            );

            assert!(detach_if_broken(write_fd), "the guard must repair it");
            let written = unsafe {
                libc::write(write_fd, payload.as_ptr() as *const libc::c_void, payload.len())
            };
            assert_eq!(
                written,
                payload.len() as isize,
                "after the repair a write must succeed instead of panicking the process"
            );
            unsafe { libc::close(write_fd) };
        }
    }
}
mod secrets;
mod session_title;
mod storage;
mod tools;
mod trajectory;
mod util;
pub mod vision;
pub mod window_state;

use sqlx::SqlitePool;
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use tauri::Manager;
use tokio::sync::{oneshot, Mutex, RwLock};
use util::no_window::NoWindow;

/// M265: one user decision on a pending permission request.
///
/// The note is the sentence the user attached to the decision ("don't hard
/// reset, keep the stash"). It travels on the same channel as `allow` so the
/// model reads one decision with its reason, instead of a bare denial followed
/// by a separate steer. It is commentary only: nothing in the permission
/// policy reads it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PermissionDecision {
    pub allow: bool,
    pub note: Option<String>,
}

pub type PendingPermissionMap = Arc<Mutex<HashMap<String, oneshot::Sender<PermissionDecision>>>>;

/// M30: process-local stop flags keyed by `run_instance_id`.
///
/// The cooperative stop signal for a chat run lives in an `Arc<AtomicBool>`
/// owned by the command that started it, so only that command could raise it.
/// A background actor (the incident controller, convergence, the delivery
/// supervisor) holds nothing but the durable identity, and that is exactly the
/// gap M30 names: it could write `chat_run_controls.status='completed'` and the
/// closing statement while the flag stayed `false` and the loop kept running.
///
/// The registry is the missing handle. It is keyed by the same opaque
/// `run_instance_id` the durable row uses, so a background settlement can raise
/// the flag the running `AgentLoop` and its in-flight tool actually observe.
/// Weak references on purpose: a finished run drops its control and leaves
/// nothing behind, and a dead entry also tells us the run is over.
static CHAT_RUN_STOP_FLAGS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, std::sync::Weak<AtomicBool>>>,
> = std::sync::OnceLock::new();

fn chat_run_stop_flags()
-> &'static std::sync::Mutex<std::collections::HashMap<String, std::sync::Weak<AtomicBool>>> {
    CHAT_RUN_STOP_FLAGS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn lock_chat_run_stop_flags()
-> std::sync::MutexGuard<'static, std::collections::HashMap<String, std::sync::Weak<AtomicBool>>> {
    // A poisoned registry must not turn recovery into a panic: the flags are a
    // best-effort cooperative signal and the durable `cancel_requested_at` is
    // the authority. Recover the guard and keep going.
    chat_run_stop_flags()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Publish a run's stop flag so a background settlement can reach it.
pub fn register_chat_run_stop_flag(run_instance_id: &str, cancel: &Arc<AtomicBool>) {
    let mut flags = lock_chat_run_stop_flags();
    // Drop dead entries while we hold the lock; the registry must not grow
    // without bound across a long-lived desktop session.
    flags.retain(|_, weak| weak.strong_count() > 0);
    flags.insert(run_instance_id.to_string(), Arc::downgrade(cancel));
    // M99: provenance may not outlive the flag it describes.
    lock_chat_run_internal_stops().retain(|id| {
        flags.get(id).is_some_and(|weak| weak.strong_count() > 0) || id == run_instance_id
    });
}

/// M99: *who* raised a run's cooperative stop flag.
///
/// `chat_session_cancel_intents` is the durable statement "the user stopped
/// this". Raising the flag is not that statement: background settlement
/// (incident controller, convergence, the delivery supervisor) stops a live run
/// so nothing keeps writing after the closing statement. Without provenance the
/// setup-convergence path could only observe "the flag is up" and turned a
/// system stop into a user stop intent, so an internal settlement ended up
/// recorded with `cancellation_provenance=explicit_cancel` (2026-10-17,
/// session a1ce7c0b).
static CHAT_RUN_INTERNAL_STOPS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashSet<String>>,
> = std::sync::OnceLock::new();

fn chat_run_internal_stops()
-> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    CHAT_RUN_INTERNAL_STOPS.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
}

fn lock_chat_run_internal_stops()
-> std::sync::MutexGuard<'static, std::collections::HashSet<String>> {
    chat_run_internal_stops()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Raise the cooperative stop flag for `run_instance_id`.
///
/// Returns `true` only when a live flag in THIS process was actually raised —
/// i.e. the run really is still here and is now being told to stop. A `false`
/// means the process-local half is already gone (the run finished, or another
/// process owns it), which callers treat as "nothing to wait for".
pub fn request_chat_run_stop(run_instance_id: &str) -> bool {
    raise_chat_run_stop_flag(run_instance_id)
}

type SessionExecutor = (String, std::sync::Weak<AtomicBool>, std::sync::Weak<std::sync::Mutex<agent::turn_view::TurnView>>, std::sync::Weak<std::sync::Mutex<Vec<agent::persistence::FailedWrite>>>);
static CHAT_SESSION_EXECUTORS: std::sync::OnceLock<
    std::sync::Mutex<HashMap<String, SessionExecutor>>,
> = std::sync::OnceLock::new();

fn session_executors() -> &'static std::sync::Mutex<HashMap<String, SessionExecutor>> {
    CHAT_SESSION_EXECUTORS.get_or_init(Default::default)
}

pub(crate) fn register_session_executor(session: &str, control: &ChatRunControl) {
    let mut live = session_executors().lock().unwrap_or_else(|error| error.into_inner());
    live.retain(|_, (_, flag, _, _)| flag.strong_count() > 0);
    live.insert(session.into(), (control.run_instance_id.clone(), Arc::downgrade(&control.cancel), Arc::downgrade(&control.view), Arc::downgrade(&control.failed_writes)));
    drop(live);
    agent::turn_view::changed(session);
}

pub(crate) fn session_executor_run(session: &str) -> Option<String> {
    session_executors().lock().ok()?.get(session).map(|entry| entry.0.clone())
}

pub(crate) fn session_executor_view(session: &str) -> Option<Arc<std::sync::Mutex<agent::turn_view::TurnView>>> {
    session_executors().lock().ok()?.get(session)?.2.upgrade()
}

pub(crate) fn unregister_session_executor(session: &str, control: &ChatRunControl) {
    let mut live = session_executors().lock().unwrap_or_else(|error| error.into_inner());
    if live.get(session).is_some_and(|(id, _, _, _)| id == &control.run_instance_id) {
        live.remove(session);
        drop(live);
        control.released.send_replace(true);
        agent::turn_view::changed(session);
    }
}

/// None means the registry cannot be observed reliably: recovery must not act.
pub(crate) fn session_executor_alive(session: &str) -> Option<bool> {
    let live = session_executors().lock().ok()?;
    Some(live.get(session).is_some_and(|(_, flag, _, _)| flag.strong_count() > 0))
}

pub(crate) fn chat_run_executor_alive(run_instance_id: &str) -> bool {
    lock_chat_run_stop_flags().get(run_instance_id)
        .and_then(std::sync::Weak::upgrade)
        .is_some_and(|flag| !flag.load(std::sync::atomic::Ordering::SeqCst))
}

fn raise_chat_run_stop_flag(run_instance_id: &str) -> bool {
    let flags = lock_chat_run_stop_flags();
    let Some(weak) = flags.get(run_instance_id) else {
        return false;
    };
    let Some(cancel) = weak.upgrade() else {
        return false;
    };
    cancel.store(true, std::sync::atomic::Ordering::SeqCst);
    true
}

/// Raise the cooperative stop flag from an *internal* actor: settlement,
/// reconciliation, a fencing stop. The run must still stop, but the stop is not
/// a user statement and no durable user-cancel intent may be derived from it.
pub fn request_chat_run_stop_internal(run_instance_id: &str) -> bool {
    if !raise_chat_run_stop_flag(run_instance_id) {
        return false;
    }
    let mut internal = lock_chat_run_internal_stops();
    internal.insert(run_instance_id.to_string());
    true
}

/// Was this run's currently raised stop flag placed by an internal actor?
///
/// Only a process that actually saw the internal raise can answer `true`; a
/// restarted process has no provenance and must rely on the durable rows, which
/// are exactly the ones an internal stop never writes as a user intent.
pub fn chat_run_stop_is_internal(run_instance_id: &str) -> bool {
    lock_chat_run_internal_stops().contains(run_instance_id)
}

/// Drop stop provenance for a run that is no longer live, so a recycled id can
/// never inherit an earlier internal classification.
pub fn forget_chat_run_stop_provenance(run_instance_id: &str) {
    lock_chat_run_internal_stops().remove(run_instance_id);
}

/// Is a live stop flag still registered for this run in this process? A live
/// flag is how a caller tells "the run is still unwinding" from "it is done".
pub fn chat_run_is_live(run_instance_id: &str) -> bool {
    let flags = lock_chat_run_stop_flags();
    flags
        .get(run_instance_id)
        .is_some_and(|weak| weak.upgrade().is_some())
}

/// Process-local handle for one chat runner. The flag remains the cooperative
/// AgentLoop stop signal; SQLite owns the exact root/opaque-Objective identity.
#[derive(Debug)]
pub struct ChatRunControl {
    pub run_instance_id: String,
    pub cancel: Arc<AtomicBool>,
    pub durable: bool,
    pub(crate) failed_writes: Arc<std::sync::Mutex<Vec<agent::persistence::FailedWrite>>>,
    pub(crate) view: Arc<std::sync::Mutex<agent::turn_view::TurnView>>,
    // One sticky release per run. Late subscribers cannot miss the handoff.
    released: tokio::sync::watch::Sender<bool>,
}

impl ChatRunControl {
    pub fn pending() -> Self {
        Self::with_durability(true)
    }

    pub fn ephemeral() -> Self {
        Self::with_durability(false)
    }

    fn with_durability(durable: bool) -> Self {
        let run_instance_id = uuid::Uuid::new_v4().to_string();
        let cancel = Arc::new(AtomicBool::new(false));
        // M30: every chat run is reachable from its durable `run_instance_id`,
        // so a background settlement can stop it without holding the command's
        // handle.
        register_chat_run_stop_flag(&run_instance_id, &cancel);
        Self {
            run_instance_id,
            cancel,
            durable,
            failed_writes: Default::default(),
            released: tokio::sync::watch::channel(false).0,
            view: Arc::new(std::sync::Mutex::new(agent::turn_view::TurnView::running("正在准备模型请求"))),
        }
    }
}

/// Per-chat-session run controls. Entirely separate from the task scheduler's
/// cancellation handles — stopping a chat turn never cancels delegated tasks.
pub type ChatCancelMap = Arc<Mutex<HashMap<String, Arc<ChatRunControl>>>>;

/// Run an isolated extension fixture before desktop initialization.
#[cfg(not(test))]
pub fn run_browser_extension_lifecycle_smoke_cli() -> bool {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) != Some("--browser-extension-lifecycle-smoke") {
        return false;
    }
    desktop_context::reject_world_request_for_cli();
    if args.len() != 3 {
        eprintln!("usage: CodeFactory --browser-extension-lifecycle-smoke <receipt.json>");
        std::process::exit(2);
    }
    let result = tokio::runtime::Builder::new_multi_thread().enable_all().build()
        .map_err(|_| ())
        .and_then(|runtime| {
            if std::env::var_os("CODEFACTORY_LIFECYCLE_SMOKE_FAIL").is_some() {
                return Err(());
            }
            runtime.block_on(browser::extension::lifecycle_smoke::run()).map_err(|_| ())
        });
    let receipt = result.as_ref().cloned().unwrap_or_else(|_| serde_json::json!({
        "ok": false, "scenario_id": "E2E-008", "failure_code": "lifecycle_probe_failed"
    }));
    // Transport errors may contain tokens or paths. Only serialize fixed codes.
    let rendered = serde_json::to_vec_pretty(&receipt).expect("receipt JSON");
    if std::fs::write(&args[2], rendered).is_err() || result.is_err() {
        std::process::exit(1);
    }
    true
}

/// Execute historical-session continuation and durable-stop restart oracles
/// before Tauri initializes. Parent and workers are the exact same executable.
#[cfg(not(test))]
pub fn run_history_session_smoke_cli() -> bool {
    let args = std::env::args().collect::<Vec<_>>();
    let Some(flag) = args.get(1).map(String::as_str) else {
        return false;
    };
    if !matches!(flag, "--history-session-smoke" | "--history-session-worker") {
        return false;
    }
    desktop_context::reject_world_request_for_cli();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|error| {
            eprintln!("Historical session smoke could not start: {error}");
            std::process::exit(1);
        });
    match flag {
        "--history-session-smoke" => {
            if args.len() != 3 {
                eprintln!("usage: CodeFactory --history-session-smoke <receipt.json>");
                std::process::exit(2);
            }
            let output = std::path::PathBuf::from(&args[2]);
            match runtime.block_on(agent::history_session_smoke::run_parent()) {
                Ok(receipt) => {
                    let rendered = serde_json::to_string_pretty(&receipt).unwrap_or_default();
                    if let Err(error) = std::fs::write(&output, rendered.as_bytes()) {
                        eprintln!(
                            "Historical session smoke could not write {}: {error}",
                            output.display()
                        );
                        std::process::exit(1);
                    }
                    println!("{rendered}");
                    true
                }
                Err(error) => {
                    let receipt = serde_json::json!({
                        "ok": false,
                        "scenario_ids": ["E2E-002", "E2E-003"],
                        "error": error.to_string(),
                    });
                    let rendered = serde_json::to_string_pretty(&receipt).unwrap_or_default();
                    let _ = std::fs::write(&output, rendered.as_bytes());
                    eprintln!("Historical session smoke failed: {error}");
                    std::process::exit(1);
                }
            }
        }
        "--history-session-worker" => {
            if args.len() != 4 {
                eprintln!("usage: CodeFactory --history-session-worker <state-dir> <phase>");
                std::process::exit(2);
            }
            let state_dir = std::path::PathBuf::from(&args[2]);
            if let Err(error) = runtime.block_on(agent::history_session_smoke::run_worker(
                &state_dir, &args[3],
            )) {
                eprintln!("Historical session worker failed: {error}");
                std::process::exit(1);
            }
            true
        }
        _ => unreachable!(),
    }
}

/// Execute the real Git/SQLite DeliveryRun crash-recovery contract before
/// Tauri initializes. Parent and workers are the exact same executable.
#[cfg(not(test))]
pub fn run_delivery_recovery_smoke_cli() -> bool {
    let args = std::env::args().collect::<Vec<_>>();
    let Some(flag) = args.get(1).map(String::as_str) else {
        return false;
    };
    if !matches!(
        flag,
        "--delivery-recovery-smoke" | "--delivery-recovery-worker"
    ) {
        return false;
    }
    desktop_context::reject_world_request_for_cli();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        // The recovery path intentionally drives the full production DeliveryRun
        // state machine. Windows executables have a much smaller main-thread
        // stack than our Unix CI hosts, so poll that future on a Tokio worker
        // with an explicit stack instead of directly inside `block_on`.
        .thread_stack_size(8 * 1024 * 1024)
        .enable_all()
        .build()
        .unwrap_or_else(|error| {
            eprintln!("Delivery recovery smoke could not start: {error}");
            std::process::exit(1);
        });
    match flag {
        "--delivery-recovery-smoke" => {
            if args.len() != 3 {
                eprintln!("usage: CodeFactory --delivery-recovery-smoke <receipt.json>");
                std::process::exit(2);
            }
            let output = std::path::PathBuf::from(&args[2]);
            let result = runtime.block_on(async {
                tokio::spawn(agent::delivery_recovery_smoke::run_parent())
                    .await
                    .map_err(|error| anyhow::anyhow!("delivery recovery parent task failed: {error}"))?
            });
            match result {
                Ok(receipt) => {
                    let rendered = serde_json::to_string_pretty(&receipt).unwrap_or_default();
                    if let Err(error) = std::fs::write(&output, rendered.as_bytes()) {
                        eprintln!(
                            "Delivery recovery smoke could not write {}: {error}",
                            output.display()
                        );
                        std::process::exit(1);
                    }
                    println!("{rendered}");
                    true
                }
                Err(error) => {
                    let receipt = serde_json::json!({
                        "ok": false,
                        "scenario_id": "E2E-011",
                        "error": error.to_string(),
                    });
                    let rendered = serde_json::to_string_pretty(&receipt).unwrap_or_default();
                    let _ = std::fs::write(&output, rendered.as_bytes());
                    eprintln!("Delivery recovery smoke failed: {error}");
                    std::process::exit(1);
                }
            }
        }
        "--delivery-recovery-worker" => {
            if args.len() != 4 {
                eprintln!(
                    "usage: CodeFactory --delivery-recovery-worker <state-dir> <seed|rebind|push|recover>"
                );
                std::process::exit(2);
            }
            let state_dir = std::path::PathBuf::from(&args[2]);
            let phase = args[3].clone();
            let result = runtime.block_on(async move {
                tokio::spawn(async move {
                    agent::delivery_recovery_smoke::run_worker(&state_dir, &phase).await
                })
                .await
                .map_err(|error| anyhow::anyhow!("delivery recovery worker task failed: {error}"))?
            });
            if let Err(error) = result {
                eprintln!("Delivery recovery worker failed: {error}");
                std::process::exit(1);
            }
            true
        }
        _ => unreachable!(),
    }
}

/// Execute the synthetic real Git + SQLite managed-workspace closeout contract
/// before Tauri initializes. This never opens the installed user's database.
#[cfg(not(test))]
pub fn run_managed_workspace_cleanup_smoke_cli() -> bool {
    let args = std::env::args().collect::<Vec<_>>();
    if args.get(1).map(String::as_str) != Some("--managed-workspace-cleanup-smoke") {
        return false;
    }
    desktop_context::reject_world_request_for_cli();
    if args.len() != 3 {
        eprintln!("usage: CodeFactory --managed-workspace-cleanup-smoke <receipt.json>");
        std::process::exit(2);
    }
    let output = std::path::PathBuf::from(&args[2]);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .thread_stack_size(8 * 1024 * 1024)
        .enable_all()
        .build()
        .unwrap_or_else(|error| {
            eprintln!("Managed workspace cleanup smoke could not start: {error}");
            std::process::exit(1);
        });
    match runtime.block_on(agent::execution_workspace::run_cleanup_smoke()) {
        Ok(receipt) => {
            let rendered = serde_json::to_string_pretty(&receipt).unwrap_or_default();
            if let Err(error) = std::fs::write(&output, rendered.as_bytes()) {
                eprintln!(
                    "Managed workspace cleanup smoke could not write {}: {error}",
                    output.display()
                );
                std::process::exit(1);
            }
            println!("{rendered}");
            true
        }
        Err(error) => {
            let receipt = serde_json::json!({
                "scenario_id": "E2E-009",
                "status": "failed",
                "evidence_level": "exact_binary_real_git_sqlite",
                "error": error.to_string(),
            });
            let rendered = serde_json::to_string_pretty(&receipt).unwrap_or_default();
            let _ = std::fs::write(&output, rendered.as_bytes());
            eprintln!("Managed workspace cleanup smoke failed: {error}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
pub fn run_managed_workspace_cleanup_smoke_cli() -> bool {
    false
}

const MIN_BACKUP_FREE_SPACE_BYTES: u64 = 10 * 1024 * 1024 * 1024;
const MAX_DAILY_BACKUPS: usize = 2;
const DELETE_RETRY_ATTEMPTS: usize = 4;

fn is_daily_backup(name: &str) -> bool {
    name.strip_prefix("codefactory.db.backup-")
        .is_some_and(|date| {
            date.len() == 8
                && chrono::NaiveDate::parse_from_str(date, "%Y%m%d").is_ok()
        })
}

fn is_migration_backup(name: &str) -> bool {
    name.strip_prefix("codefactory.db.pre-migration-")
        .is_some_and(|date| {
            date.len() == 8
                && chrono::NaiveDate::parse_from_str(date, "%Y%m%d").is_ok()
        })
}

fn remove_backup_file(path: &std::path::Path) -> std::io::Result<()> {
    let mut last_error = None;
    for attempt in 0..DELETE_RETRY_ATTEMPTS {
        match std::fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                let retryable = cfg!(windows) && error.raw_os_error() == Some(32);
                tracing::warn!(
                    "db backup prune failed for {} (attempt {}/{}): {}",
                    path.display(),
                    attempt + 1,
                    DELETE_RETRY_ATTEMPTS,
                    error
                );
                last_error = Some(error);
                if !retryable || attempt + 1 == DELETE_RETRY_ATTEMPTS {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(25 * (attempt as u64 + 1)));
            }
        }
    }
    Err(last_error.unwrap_or_else(|| std::io::Error::other("backup prune failed")))
}

fn collect_backup_files(data_dir: &std::path::Path) -> std::io::Result<Vec<std::path::PathBuf>> {
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(data_dir)? {
        match entry {
            Ok(entry) => {
                let name = entry.file_name().to_string_lossy().into_owned();
                if is_daily_backup(&name) || is_migration_backup(&name) {
                    paths.push(entry.path());
                } else if let Some(base_name) = name
                    .strip_suffix("-wal")
                    .or_else(|| name.strip_suffix("-shm"))
                    .filter(|base| base.starts_with("codefactory.db.backup-"))
                {
                    if data_dir.join(base_name).exists() {
                        continue;
                    }
                    if let Err(error) = remove_backup_file(&entry.path()) {
                        tracing::warn!(
                            "db backup sidecar cleanup will retry next startup for {}: {}",
                            entry.path().display(),
                            error
                        );
                    }
                }
            }
            Err(error) => tracing::warn!("db backup directory entry unreadable: {error}"),
        }
    }
    Ok(paths)
}

fn prune_backup_files(
    data_dir: &std::path::Path,
    db_size: u64,
    today: chrono::NaiveDate,
) -> std::io::Result<()> {
    let mut paths = collect_backup_files(data_dir)?;
    paths.sort_by_key(|path| path.file_name().map(|name| name.to_os_string()));

    let mut daily = paths
        .iter()
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(is_daily_backup)
        })
        .cloned()
        .collect::<Vec<_>>();
    daily.sort();
    while daily.len() > MAX_DAILY_BACKUPS {
        let oldest = daily.remove(0);
        if let Err(error) = remove_backup_file(&oldest) {
            tracing::warn!(
                "db backup prune will retry next startup for {}: {}",
                oldest.display(),
                error
            );
        }
    }

    let mut migrations = paths
        .iter()
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(is_migration_backup)
        })
        .cloned()
        .collect::<Vec<_>>();
    migrations.sort();
    while migrations.len() > 1 {
        let oldest = migrations.remove(0);
        if let Err(error) = remove_backup_file(&oldest) {
            tracing::warn!(
                "old migration backup cleanup will retry next startup for {}: {}",
                oldest.display(),
                error
            );
        }
    }
    if let Some(path) = migrations.first() {
        let old_enough = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("codefactory.db.pre-migration-"))
            .and_then(|date| chrono::NaiveDate::parse_from_str(date, "%Y%m%d").ok())
            .is_some_and(|date| date < today);
        if old_enough {
            if let Err(error) = remove_backup_file(path) {
                tracing::warn!(
                    "expired migration backup cleanup will retry next startup for {}: {}",
                    path.display(),
                    error
                );
            }
        }
    }

    let mut remaining = collect_backup_files(data_dir)?;
    remaining.sort();
    let limit = db_size.saturating_mul(3);
    let mut total = remaining.iter().fold(0_u64, |sum, path| {
        sum.saturating_add(path.metadata().map(|metadata| metadata.len()).unwrap_or(0))
    });
    for path in remaining {
        if total <= limit {
            break;
        }
        let size = path.metadata().map(|metadata| metadata.len()).unwrap_or(0);
        match remove_backup_file(&path) {
            Ok(()) => total = total.saturating_sub(size),
            Err(error) => tracing::warn!(
                "db backup size-cap cleanup will retry next startup for {}: {}",
                path.display(),
                error
            ),
        }
    }
    Ok(())
}

async fn write_online_backup(
    db_path: &std::path::Path,
    backup_path: &std::path::Path,
) -> std::io::Result<()> {
    let temp_path = backup_path.with_extension("partial");
    let _ = std::fs::remove_file(&temp_path);
    let source_url = format!("sqlite:{}?mode=ro", db_path.display());
    let mut source = <sqlx::sqlite::SqliteConnection as sqlx::Connection>::connect(&source_url)
        .await
        .map_err(std::io::Error::other)?;
    let escaped = temp_path.to_string_lossy().replace('\'', "''");
    sqlx::query(&format!("VACUUM INTO '{escaped}'"))
        .execute(&mut source)
        .await
        .map_err(std::io::Error::other)?;
    std::fs::rename(&temp_path, backup_path)?;
    Ok(())
}

const BACKUP_VERSION_MARKER: &str = "codefactory.db.backup-version";

fn backup_version_marker(data_dir: &std::path::Path) -> std::io::Result<Option<String>> {
    let path = data_dir.join(BACKUP_VERSION_MARKER);
    match std::fs::read_to_string(path) {
        Ok(version) => Ok(Some(version.trim().to_owned())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn record_successful_backup_version(
    data_dir: &std::path::Path,
    app_version: &str,
) -> std::io::Result<()> {
    let marker = data_dir.join(BACKUP_VERSION_MARKER);
    let temporary = data_dir.join(format!("{BACKUP_VERSION_MARKER}.partial"));
    std::fs::write(&temporary, app_version.as_bytes())?;
    std::fs::rename(temporary, marker)
}

async fn backup_before_migrations_at_version(
    data_dir: &std::path::Path,
    db_path: &std::path::Path,
    today: chrono::NaiveDate,
    free_space: u64,
    app_version: &str,
) -> std::io::Result<()> {
    if !db_path.exists() || free_space < MIN_BACKUP_FREE_SPACE_BYTES {
        return Ok(());
    }
    let Some(previous_version) = backup_version_marker(data_dir)? else {
        return Ok(());
    };
    if previous_version == app_version {
        return Ok(());
    }
    let migration_path = data_dir.join(format!(
        "codefactory.db.pre-migration-{}",
        today.format("%Y%m%d")
    ));
    if !migration_path.exists() {
        write_online_backup(db_path, &migration_path).await?;
        tracing::info!("db pre-migration backup written: {}", migration_path.display());
    }
    Ok(())
}

// M313c: the pre-upgrade snapshot is evidence of the original terminal reason.
// Never reconstruct it from an assistant reply or overwrite subsequent work.
async fn restore_m313c_ended_sessions(
    pool: &sqlx::SqlitePool,
    data_dir: &std::path::Path,
) -> anyhow::Result<u64> {
    let backup = data_dir.join("codefactory.db.bak-1.163.0");
    if !backup.try_exists()? {
        return Ok(0);
    }
    let mut uri = url::Url::from_file_path(&backup)
        .map_err(|()| anyhow::anyhow!("invalid pre-1.163 backup path"))?;
    uri.set_query(Some("mode=ro&immutable=1"));
    let mut conn = pool.acquire().await?;
    // Do not return a connection with an attached snapshot to the pool, even
    // if the repair fails or is interrupted.
    conn.close_on_drop();
    sqlx::query("ATTACH DATABASE ? AS m313c_before")
        .bind(uri.as_str())
        .execute(&mut *conn)
        .await?;
    Ok(sqlx::query("UPDATE main.thin_session_state AS current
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
          AND NOT EXISTS (SELECT 1 FROM main.background_tasks b WHERE b.session_id = current.session_id AND (b.status = 'running' OR (b.wake_state = 'pending' AND NOT EXISTS (SELECT 1 FROM m313c_before.background_tasks old_task WHERE old_task.id = b.id AND old_task.wake_state = 'pending'))))")
        .execute(&mut *conn)
        .await?
        .rows_affected())
}

async fn backup_db_daily_at_version(
    data_dir: &std::path::Path,
    db_path: &std::path::Path,
    today: chrono::NaiveDate,
    free_space: u64,
    _app_version: &str,
) -> std::io::Result<()> {
    if !db_path.exists() {
        return Ok(());
    }
    let db_size = [
        db_path.to_path_buf(),
        std::path::PathBuf::from(format!("{}-wal", db_path.display())),
        std::path::PathBuf::from(format!("{}-shm", db_path.display())),
    ]
    .iter()
    .fold(0_u64, |sum, path| {
        sum.saturating_add(path.metadata().map(|metadata| metadata.len()).unwrap_or(0))
    });
    if free_space < MIN_BACKUP_FREE_SPACE_BYTES {
        tracing::warn!(
            "db backup skipped: available space {} bytes is below {} bytes",
            free_space,
            MIN_BACKUP_FREE_SPACE_BYTES
        );
        return prune_backup_files(data_dir, db_size, today);
    }

    let backup_path = data_dir.join(format!(
        "codefactory.db.backup-{}",
        today.format("%Y%m%d")
    ));
    if !backup_path.exists() {
        write_online_backup(db_path, &backup_path).await?;
        tracing::info!("db online backup written: {}", backup_path.display());
    }
    prune_backup_files(data_dir, db_size, today)
}

/// Make a compact, consistent once-per-day SQLite snapshot. Startup remains
/// best-effort, but every skipped backup and failed prune is logged.
async fn backup_db_daily(
    data_dir: &std::path::Path,
    db_path: &std::path::Path,
) -> std::io::Result<()> {
    let free_space = available_space(data_dir)?;
    backup_db_daily_at_version(
        data_dir,
        db_path,
        chrono::Local::now().date_naive(),
        free_space,
        env!("CARGO_PKG_VERSION"),
    )
    .await
}

#[cfg(unix)]
fn available_space(path: &std::path::Path) -> std::io::Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains NUL"))?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    let result = unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) };
    if result != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let stats = unsafe { stats.assume_init() };
    Ok((stats.f_bavail as u64).saturating_mul(stats.f_frsize as u64))
}

#[cfg(windows)]
fn available_space(path: &std::path::Path) -> std::io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    let mut wide = path.as_os_str().encode_wide().collect::<Vec<_>>();
    wide.push(0);
    let mut available = 0_u64;
    let result = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if result == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(available)
}

#[cfg(test)]
mod db_backup_tests {
    use super::{
        backup_before_migrations_at_version, backup_db_daily_at_version,
        record_successful_backup_version,
    };
    use chrono::NaiveDate;
    use sqlx::Row;

    async fn wal_database(dir: &std::path::Path) -> (std::path::PathBuf, sqlx::SqlitePool) {
        let path = dir.join("codefactory.db");
        let url = format!("sqlite:{}?mode=rwc", path.display());
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .unwrap();
        sqlx::query("PRAGMA journal_mode=WAL")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("PRAGMA wal_autocheckpoint=0")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE messages (body TEXT NOT NULL)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE _sqlx_migrations (version BIGINT PRIMARY KEY, success BOOLEAN NOT NULL)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let target = sqlx::migrate!("./migrations")
            .iter()
            .map(|migration| migration.version)
            .max()
            .unwrap_or(0);
        sqlx::query("INSERT INTO _sqlx_migrations(version, success) VALUES (?, 1)")
            .bind(target)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO messages(body) VALUES ('latest-uncheckpointed-write')")
            .execute(&pool)
            .await
            .unwrap();
        (path, pool)
    }

    #[tokio::test]
    async fn online_backup_contains_uncheckpointed_wal_write() {
        let dir = tempfile::tempdir().unwrap();
        let (db_path, source) = wal_database(dir.path()).await;

        backup_db_daily_at_version(
            dir.path(),
            &db_path,
            NaiveDate::from_ymd_opt(2026, 12, 2).unwrap(),
            20 * 1024 * 1024 * 1024,
            "1.152.0",
        )
        .await
        .unwrap();

        let backup_url = format!(
            "sqlite:{}?mode=ro",
            dir.path().join("codefactory.db.backup-20261202").display()
        );
        let backup = sqlx::SqlitePool::connect(&backup_url).await.unwrap();
        let body: String = sqlx::query("SELECT body FROM messages")
            .fetch_one(&backup)
            .await
            .unwrap()
            .get(0);
        assert_eq!(body, "latest-uncheckpointed-write");
        assert!(sqlx::query("SELECT 1").fetch_optional(&source).await.is_ok());
    }

    #[tokio::test]
    async fn ten_daily_starts_keep_only_two_daily_backups() {
        let dir = tempfile::tempdir().unwrap();
        let (db_path, _source) = wal_database(dir.path()).await;
        for day in 1..=10 {
            sqlx::query("INSERT INTO messages(body) VALUES (?)")
                .bind(format!("day-{day}-padding-{}", "x".repeat(4096)))
                .execute(&_source)
                .await
                .unwrap();
            backup_db_daily_at_version(
                dir.path(),
                &db_path,
                NaiveDate::from_ymd_opt(2026, 11, day).unwrap(),
                20 * 1024 * 1024 * 1024,
                "1.152.0",
            )
            .await
            .unwrap();
        }

        let mut names = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("codefactory.db.backup-"))
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(
            names,
            vec![
                "codefactory.db.backup-20261109".to_string(),
                "codefactory.db.backup-20261110".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn stale_migration_ledger_uses_successful_version_marker_once() {
        let dir = tempfile::tempdir().unwrap();
        let (db_path, source) = wal_database(dir.path()).await;
        sqlx::query("DELETE FROM _sqlx_migrations")
            .execute(&source)
            .await
            .unwrap();
        sqlx::query("INSERT INTO _sqlx_migrations(version, success) VALUES (5, 1)")
            .execute(&source)
            .await
            .unwrap();
        std::fs::write(dir.path().join("codefactory.db.backup-version"), "1.152.0").unwrap();

        for day in 1..=5 {
            backup_before_migrations_at_version(
                dir.path(),
                &db_path,
                NaiveDate::from_ymd_opt(2026, 12, day).unwrap(),
                20 * 1024 * 1024 * 1024,
                "1.152.0",
            )
            .await
            .unwrap();
            backup_db_daily_at_version(
                dir.path(),
                &db_path,
                NaiveDate::from_ymd_opt(2026, 12, day).unwrap(),
                20 * 1024 * 1024 * 1024,
                "1.152.0",
            )
            .await
            .unwrap();
            record_successful_backup_version(dir.path(), "1.152.0").unwrap();
        }
        assert_eq!(migration_backups(dir.path()), 0);

        backup_before_migrations_at_version(
            dir.path(),
            &db_path,
            NaiveDate::from_ymd_opt(2026, 12, 6).unwrap(),
            20 * 1024 * 1024 * 1024,
            "1.153.0",
        )
        .await
        .unwrap();
        backup_db_daily_at_version(
            dir.path(),
            &db_path,
            NaiveDate::from_ymd_opt(2026, 12, 6).unwrap(),
            20 * 1024 * 1024 * 1024,
            "1.153.0",
        )
        .await
        .unwrap();
        record_successful_backup_version(dir.path(), "1.153.0").unwrap();
        assert_eq!(migration_backups(dir.path()), 1);
    }

    fn migration_backups(dir: &std::path::Path) -> usize {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("codefactory.db.pre-migration-")
            })
            .count()
    }

    #[tokio::test]
    async fn orphan_sidecars_are_removed_regardless_of_size() {
        let dir = tempfile::tempdir().unwrap();
        let (db_path, _source) = wal_database(dir.path()).await;
        let wal = dir.path().join("codefactory.db.backup-20260810-wal");
        let shm = dir.path().join("codefactory.db.backup-20260810-shm");
        std::fs::write(&wal, vec![1_u8; 4096]).unwrap();
        std::fs::write(&shm, vec![2_u8; 32 * 1024]).unwrap();

        backup_db_daily_at_version(
            dir.path(),
            &db_path,
            NaiveDate::from_ymd_opt(2026, 12, 2).unwrap(),
            9 * 1024 * 1024 * 1024,
            "1.152.0",
        )
        .await
        .unwrap();

        assert!(!wal.exists());
        assert!(!shm.exists());
    }

    #[tokio::test]
    async fn low_free_space_skips_new_backup_but_still_prunes_legacy_files() {
        let dir = tempfile::tempdir().unwrap();
        let (db_path, _source) = wal_database(dir.path()).await;
        std::fs::write(dir.path().join("codefactory.db.backup-20260101"), b"legacy").unwrap();
        std::fs::write(dir.path().join("codefactory.db.backup-20260102"), b"legacy").unwrap();
        std::fs::write(dir.path().join("codefactory.db.backup-20260103"), b"legacy").unwrap();
        std::fs::write(
            dir.path().join("codefactory.db.backup-20260101-wal"),
            b"",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("codefactory.db.backup-20260101-shm"),
            b"",
        )
        .unwrap();

        backup_db_daily_at_version(
            dir.path(),
            &db_path,
            NaiveDate::from_ymd_opt(2026, 12, 2).unwrap(),
            9 * 1024 * 1024 * 1024,
            "1.152.0",
        )
        .await
        .unwrap();

        assert!(!dir.path().join("codefactory.db.backup-20261202").exists());
        assert!(!dir.path().join("codefactory.db.backup-20260101").exists());
        assert!(!dir.path().join("codefactory.db.backup-20260101-wal").exists());
        assert!(!dir.path().join("codefactory.db.backup-20260101-shm").exists());
    }
}

pub struct AppState {
    pub db: Arc<RwLock<SqlitePool>>,
    pub settings: Arc<RwLock<config::Settings>>,
    pub pending_permissions: PendingPermissionMap,
    pub chat_cancels: ChatCancelMap,
    pub interjections: commands::interjections::InterjectionQueue,
    /// Admission barrier set only after every live-work owner reports idle.
    /// New work must not enter between updater safety admission and relaunch.
    pub update_restart_reserved: Arc<AtomicBool>,
    pub(crate) update_download: Mutex<agent::update_recovery::DownloadSlot>,
    pub(crate) update_consent: Mutex<commands::update_safety::ForceConsent>,
    /// Serializes updater restart admission with Objective remediation claims.
    /// The Objective supervisor has no entry in the chat/task runtime maps, so
    /// the atomic flag alone cannot close its snapshot-to-claim race.
    pub update_restart_admission: Arc<tokio::sync::Mutex<()>>,
}

/// Handle the release-only Evolution smoke mode before Tauri initializes.
/// Returns `false` for ordinary app startup and exits non-zero on smoke failure.
pub fn run_evolution_smoke_cli() -> bool {
    let mut args = std::env::args();
    let _program = args.next();
    let Some(flag) = args.next() else {
        return false;
    };
    if flag != "--evolution-smoke" {
        return false;
    }
    desktop_context::reject_world_request_for_cli();
    let Some(output) = args.next() else {
        eprintln!("usage: CodeFactory --evolution-smoke <receipt.json>");
        std::process::exit(2);
    };
    if args.next().is_some() {
        eprintln!("usage: CodeFactory --evolution-smoke <receipt.json>");
        std::process::exit(2);
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|error| {
            eprintln!("Evolution release smoke could not start: {error}");
            std::process::exit(1);
        });
    match runtime.block_on(commands::evolution::run_release_smoke(
        std::path::Path::new(&output),
    )) {
        Ok(receipt) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&receipt).unwrap_or_default()
            );
            true
        }
        Err(error) => {
            eprintln!("Evolution release smoke failed: {error}");
            std::process::exit(1);
        }
    }
}

/// Release/runtime smoke for the native browser-session manager. It exercises
/// the production dispatch path against a real page, injects an action failure,
/// and proves the lease is reclaimed before the process exits.
#[cfg(not(test))]
pub fn run_browser_session_smoke_cli() -> bool {
    let mut args = std::env::args();
    let _program = args.next();
    let Some(flag) = args.next() else {
        return false;
    };
    if flag != "--browser-session-smoke" {
        return false;
    }
    desktop_context::reject_world_request_for_cli();
    let Some(output) = args.next() else {
        eprintln!("usage: CodeFactory --browser-session-smoke <receipt.json>");
        std::process::exit(2);
    };
    if args.next().is_some() {
        eprintln!("usage: CodeFactory --browser-session-smoke <receipt.json>");
        std::process::exit(2);
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|error| {
            eprintln!("Browser-session smoke could not start: {error}");
            std::process::exit(1);
        });
    let output_path = std::path::PathBuf::from(output);

    // Both arms carry a receipt, because every exit from here has to leave one
    // behind. Writing one only on the happy path is what left a red CI step
    // saying nothing but "exited 1" — the reason went to stderr and the
    // evidence file never existed.
    let result: std::result::Result<serde_json::Value, serde_json::Value> =
        runtime.block_on(async {
            let cwd = output_path
                .parent()
                .unwrap_or_else(|| std::path::Path::new("."))
                .to_path_buf();
            let owner_session_id = format!("browser-smoke-{}", uuid::Uuid::new_v4());
            let ctx = tools::ExecCtx {
                cwd,
                app: None,
                db: None,
                session_id: Some(owner_session_id.clone()),
                root_turn_id: None,
                task_id: None,
                outer_receipt_id: None,
                mutation_permit: None,
                knowledge_library_ids: None,
                settings: None,
            };

            // Whatever happens after a browser exists must not leave one
            // running: that is the leak this whole smoke is here to catch.
            macro_rules! give_up {
                ($stage:expr, $error:expr, $attempts:expr) => {{
                    tools::browser_session::close_for_session(&owner_session_id).await;
                    return Err(browser::smoke::failure_receipt($stage, $error, $attempts));
                }};
            }

            let objective_pool = match sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(5)
                .connect("sqlite::memory:")
                .await
            {
                Ok(pool) => pool,
                Err(error) => give_up!("objective_setup", &error.to_string(), 0),
            };
            if let Err(error) = agent::objective::ensure_schema(&objective_pool).await {
                give_up!("objective_schema", &error.to_string(), 0);
            }
            let objective_store = agent::objective::ObjectiveStore::new(objective_pool.clone());
            let objective_id = format!("browser-objective-{}", uuid::Uuid::new_v4());
            let objective = match objective_store
                .create(agent::objective::CreateObjective {
                    id: objective_id.clone(),
                    kind: agent::objective::ObjectiveKind::Informational,
                    session_id: Some(owner_session_id.clone()),
                    root_turn_id: None,
                    domain: agent::objective::RecoveryDomain::Browser,
                    requested_acceptance: "informational_answer".into(),
                    created_surface: "browser_session_smoke".into(),
                })
                .await
            {
                Ok(objective) => objective,
                Err(error) => give_up!("objective_create", &error.to_string(), 0),
            };
            if let Err(error) = sqlx::query("UPDATE objectives SET task_id=? WHERE id=?")
                .bind(format!("browser-task-{}", uuid::Uuid::new_v4()))
                .bind(&objective_id)
                .execute(&objective_pool)
                .await
            {
                give_up!("objective_task_binding", &error.to_string(), 0);
            }

            // Retried, and only here: a runner too busy to start Chrome inside
            // the launch budget is the environment failing, not this project.
            // Everything below the loop is asserted exactly once.
            let mut attempts = 0_u32;
            let opened = loop {
                attempts += 1;
                let opened = match tools::browser_session::execute(
                    serde_json::json!({"action":"open","url":"https://example.com"}),
                    &ctx,
                )
                .await
                {
                    Ok(opened) => opened,
                    Err(error) => give_up!("open", &error.to_string(), attempts),
                };
                if !opened.is_error {
                    break opened;
                }
                if !browser::smoke::should_retry_open(&opened.content, attempts) {
                    give_up!("open", &opened.content, attempts);
                }
                eprintln!(
                    "Browser-session smoke: attempt {attempts} of {} could not start a browser, \
                     retrying — {}",
                    browser::smoke::MAX_LAUNCH_ATTEMPTS,
                    opened.content
                );
                tokio::time::sleep(browser::smoke::retry_backoff(attempts)).await;
            };

            let Some(session_id) = opened
                .content
                .lines()
                .find_map(|line| line.strip_prefix("Managed browser session: "))
                .map(str::to_owned)
            else {
                give_up!("session_id", "open did not report a session id", attempts);
            };

            let snapshot = match tools::browser_session::execute(
                serde_json::json!({"action":"snapshot","session_id":session_id}),
                &ctx,
            )
            .await
            {
                Ok(snapshot) => snapshot,
                Err(error) => give_up!("snapshot", &error.to_string(), attempts),
            };
            let failed_action = match tools::browser_session::execute(
                serde_json::json!({
                    "action":"click",
                    "session_id":session_id,
                    "target":"e999999"
                }),
                &ctx,
            )
            .await
            {
                Ok(failed_action) => failed_action,
                Err(error) => give_up!("injected_failure", &error.to_string(), attempts),
            };
            // Read before the owner-wide cleanup below, or reclamation by the
            // manager and reclamation by our own teardown are indistinguishable.
            let lease_gone = !tools::browser_session::list_managed_sessions()
                .iter()
                .any(|session| session.session_id == session_id);

            let now = chrono::Utc::now().timestamp_millis();
            let binding_id = format!("browser-binding-{}", uuid::Uuid::new_v4());
            if let Err(error) = sqlx::query(
                "INSERT INTO objective_bindings
                 (id, objective_id, domain, resource_kind, resource_id,
                  resource_generation, identity_digest, created_at, updated_at)
                 VALUES (?, ?, 'browser', 'browser_session', ?, 1,
                         'sha256:browser-session-smoke', ?, ?)",
            )
            .bind(&binding_id)
            .bind(&objective_id)
            .bind(&session_id)
            .bind(now)
            .bind(now)
            .execute(&objective_pool)
            .await
            {
                give_up!("objective_browser_binding", &error.to_string(), attempts);
            }
            let waiting = match agent::objective::DecisionRouter::route(
                &objective,
                agent::objective::RouteSignal::TechnicalFailure {
                    domain: agent::objective::RecoveryDomain::Browser,
                    failure_code: "browser_logical_action_failed".into(),
                    failure_signature: "sha256:browser-session-smoke-failure".into(),
                    next_observation_at: now - 1,
                    resume_cursor: Some(session_id.clone()),
                },
            ) {
                Ok(waiting) => waiting,
                Err(error) => give_up!("objective_route", &error.to_string(), attempts),
            };
            let waiting = match objective_store
                .apply_decision(objective.revision, waiting)
                .await
            {
                Ok(waiting) => waiting,
                Err(error) => give_up!("objective_wait", &error.to_string(), attempts),
            };
            if let Err(error) = sqlx::query(
                "UPDATE objective_remediations SET binding_id=?
                 WHERE objective_id=? AND id=?",
            )
            .bind(&binding_id)
            .bind(&objective_id)
            .bind(waiting.remediation_id.as_deref().unwrap_or_default())
            .execute(&objective_pool)
            .await
            {
                give_up!("objective_remediation_binding", &error.to_string(), attempts);
            }

            let mut first_claims = match objective_store
                .claim_due_remediations("browser-smoke-crashed-owner", 1, 30_000)
                .await
            {
                Ok(claims) => claims,
                Err(error) => give_up!("objective_first_claim", &error.to_string(), attempts),
            };
            let Some(first_claim) = first_claims.pop() else {
                give_up!(
                    "objective_first_claim",
                    "browser recovery did not claim exactly once",
                    attempts
                );
            };
            if let Err(error) = sqlx::query(
                "UPDATE objective_remediations SET lease_expires_at=? WHERE id=?",
            )
            .bind(now - 1)
            .bind(&first_claim.remediation_id)
            .execute(&objective_pool)
            .await
            {
                give_up!("objective_expire_remediation", &error.to_string(), attempts);
            }
            if let Err(error) =
                sqlx::query("UPDATE objectives SET lease_expires_at=? WHERE id=?")
                    .bind(now - 1)
                    .bind(&objective_id)
                    .execute(&objective_pool)
                    .await
            {
                give_up!("objective_expire_lease", &error.to_string(), attempts);
            }
            let mut replacement_claims = match objective_store
                .claim_due_remediations("browser-smoke-replacement-owner", 1, 30_000)
                .await
            {
                Ok(claims) => claims,
                Err(error) => give_up!("objective_reclaim", &error.to_string(), attempts),
            };
            let Some(replacement_claim) = replacement_claims.pop() else {
                give_up!(
                    "objective_reclaim",
                    "replacement owner did not reclaim browser recovery",
                    attempts
                );
            };
            let stale_permit = codefactory_agent_loop::tool::MutationPermit {
                objective_id: first_claim.objective.id.clone(),
                remediation_id: first_claim.remediation_id.clone(),
                owner: "browser-smoke-crashed-owner".into(),
                claim_epoch: first_claim.claim_epoch,
                binding_id: first_claim.binding_id.clone(),
                resource_generation: first_claim.resource_generation,
            };
            let recovery_lease_reclaimed = replacement_claim.claim_epoch > first_claim.claim_epoch
                && matches!(objective_store.claim_is_current(&stale_permit).await, Ok(false));
            let attempts_before_execute: i64 = match sqlx::query_scalar(
                "SELECT execution_attempt_index FROM objective_remediations WHERE id=?",
            )
            .bind(&replacement_claim.remediation_id)
            .fetch_one(&objective_pool)
            .await
            {
                Ok(value) => value,
                Err(error) => give_up!("objective_budget_read", &error.to_string(), attempts),
            };

            let replacement_opened = match tools::browser_session::execute(
                serde_json::json!({"action":"open","url":"https://example.com"}),
                &ctx,
            )
            .await
            {
                Ok(opened) if !opened.is_error => opened,
                Ok(opened) => give_up!("replacement_open", &opened.content, attempts),
                Err(error) => give_up!("replacement_open", &error.to_string(), attempts),
            };
            let Some(replacement_session_id) = replacement_opened
                .content
                .lines()
                .find_map(|line| line.strip_prefix("Managed browser session: "))
                .map(str::to_owned)
            else {
                give_up!(
                    "replacement_session_id",
                    "replacement open did not report a session id",
                    attempts
                );
            };
            let replacement_snapshot = match tools::browser_session::execute(
                serde_json::json!({"action":"snapshot","session_id":replacement_session_id}),
                &ctx,
            )
            .await
            {
                Ok(snapshot) => snapshot,
                Err(error) => give_up!("replacement_snapshot", &error.to_string(), attempts),
            };
            let replacement_session_is_new = replacement_session_id != session_id
                && !replacement_snapshot.is_error;

            let permit = codefactory_agent_loop::tool::MutationPermit {
                objective_id: replacement_claim.objective.id.clone(),
                remediation_id: replacement_claim.remediation_id.clone(),
                owner: "browser-smoke-replacement-owner".into(),
                claim_epoch: replacement_claim.claim_epoch,
                binding_id: replacement_claim.binding_id.clone(),
                resource_generation: replacement_claim.resource_generation,
            };
            let charged = match objective_store
                .charge_claimed_remediation_attempt(
                    &replacement_claim.objective.id,
                    &replacement_claim.remediation_id,
                    &permit.owner,
                    permit.claim_epoch,
                )
                .await
            {
                Ok(charged) => charged,
                Err(error) => give_up!("objective_budget_charge", &error.to_string(), attempts),
            };
            if !charged {
                give_up!(
                    "objective_budget_charge",
                    "replacement owner lost its exact execution permit",
                    attempts
                );
            }
            let recovery_budget_attempts: i64 = match sqlx::query_scalar(
                "SELECT execution_attempt_index FROM objective_remediations WHERE id=?",
            )
            .bind(&replacement_claim.remediation_id)
            .fetch_one(&objective_pool)
            .await
            {
                Ok(value) => value,
                Err(error) => give_up!("objective_budget_verify", &error.to_string(), attempts),
            };
            let completion = match agent::objective::CompletionArbiter::decide(
                &replacement_claim.objective,
                &[agent::objective::ObjectiveEvidence {
                    id: format!("browser-evidence-{}", uuid::Uuid::new_v4()),
                    kind: agent::objective::EvidenceKind::InformationalAnswer,
                    scope: replacement_session_id.clone(),
                    digest: "sha256:browser-safe-continuation".into(),
                    evidence_ref: "smoke:browser-safe-continuation".into(),
                    observed_at: chrono::Utc::now().timestamp_millis(),
                    reached_acceptance: "informational_answer".into(),
                }],
            ) {
                Ok(completion) => completion,
                Err(error) => give_up!("objective_completion", &error.to_string(), attempts),
            };
            let completed = match objective_store
                .apply_claimed_decision(
                    replacement_claim.objective.revision,
                    completion,
                    &permit,
                )
                .await
            {
                Ok(completed) => completed,
                Err(error) => give_up!("objective_settle", &error.to_string(), attempts),
            };
            let replacement_closed = match tools::browser_session::execute(
                serde_json::json!({"action":"close","session_id":replacement_session_id}),
                &ctx,
            )
            .await
            {
                Ok(closed) => closed,
                Err(error) => give_up!("replacement_close", &error.to_string(), attempts),
            };
            let replacement_session_reclaimed = !replacement_closed.is_error
                && !tools::browser_session::list_managed_sessions()
                    .iter()
                    .any(|session| session.session_id == replacement_session_id);

            let continuation = browser::smoke::ContinuationEvidence {
                objective_id: &objective_id,
                replacement_session_id: &replacement_session_id,
                same_objective: completed.id == objective_id,
                replacement_session_is_new,
                replacement_session_reclaimed,
                recovery_lease_reclaimed,
                recovery_budget_attempts: if attempts_before_execute == 0 {
                    recovery_budget_attempts
                } else {
                    -1
                },
                objective_completed: completed.status
                    == agent::objective::ObjectiveStatus::Completed,
            };

            let receipt = browser::smoke::receipt(
                &session_id,
                !snapshot.is_error,
                failed_action.is_error,
                lease_gone,
                attempts,
                &continuation,
            );
            tools::browser_session::close_for_session(&owner_session_id).await;
            if receipt["status"] == "passed" {
                Ok(receipt)
            } else {
                Err(receipt)
            }
        });

    let (receipt, passed) = match &result {
        Ok(receipt) => (receipt, true),
        Err(receipt) => (receipt, false),
    };
    let rendered = serde_json::to_string_pretty(receipt).unwrap_or_default();
    if let Err(error) = std::fs::write(&output_path, rendered.as_bytes()) {
        eprintln!(
            "Browser-session smoke could not write {}: {error}",
            output_path.display()
        );
        std::process::exit(1);
    }
    if passed {
        println!("{rendered}");
        true
    } else {
        eprintln!("Browser-session smoke failed: {rendered}");
        std::process::exit(1);
    }
}

/// Exact-release executable gate for a previous-to-current updater restart.
/// The previous identity is supplied from the prior public `latest.json`; the
/// current identity is compiled into this candidate binary.
#[cfg(not(test))]
pub fn run_update_upgrade_smoke_cli() -> bool {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) != Some("--update-upgrade-smoke") {
        return false;
    }
    desktop_context::reject_world_request_for_cli();
    if args.len() != 5 {
        eprintln!(
            "usage: CodeFactory --update-upgrade-smoke <receipt.json> <previous-version> <previous-build-sha>"
        );
        std::process::exit(2);
    }
    let output = std::path::PathBuf::from(&args[2]);
    let state_path = output.with_extension("sqlite");
    let current_build = option_env!("CODEFACTORY_BUILD_GIT_SHA").unwrap_or_default();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|error| {
            eprintln!("Update upgrade smoke could not start: {error}");
            std::process::exit(1);
        });
    match runtime.block_on(commands::update_safety::run_update_upgrade_smoke_fixture(
        &state_path,
        &args[3],
        &args[4],
        env!("CARGO_PKG_VERSION"),
        current_build,
    )) {
        Ok(receipt) => {
            let rendered = serde_json::to_string_pretty(&receipt).unwrap_or_default();
            if let Err(error) = std::fs::write(&output, rendered.as_bytes()) {
                eprintln!("Update upgrade smoke could not write receipt: {error}");
                std::process::exit(1);
            }
            let _ = std::fs::remove_file(&state_path);
            if receipt.get("status").and_then(serde_json::Value::as_str) != Some("pass") {
                eprintln!("Update upgrade smoke receipt did not pass: {rendered}");
                std::process::exit(1);
            }
            println!("{rendered}");
            true
        }
        Err(error) => {
            let receipt = serde_json::json!({
                "scenario_id": "E2E-006",
                "status": "fail",
                "error": error.to_string(),
            });
            let rendered = serde_json::to_string_pretty(&receipt).unwrap_or_default();
            let _ = std::fs::write(&output, rendered.as_bytes());
            let _ = std::fs::remove_file(&state_path);
            eprintln!("Update upgrade smoke failed: {error}");
            std::process::exit(1);
        }
    }
}

/// Release/runtime smoke for the existing-Chrome attachment path. It exercises
/// the native tool (never a naked Playwright process), verifies signed-in
/// Chrome can be observed, and proves cleanup detaches without closing Chrome.
#[cfg(not(test))]
async fn load_chrome_attachment_fixture_extension(
    profile_dir: &std::path::Path,
    extension_dir: &std::path::Path,
) -> errors::Result<()> {
    use futures::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

    let active_port_file = profile_dir.join("DevToolsActivePort");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let (port, websocket_url) = loop {
        if let Ok(contents) = tokio::fs::read_to_string(&active_port_file).await {
            let mut lines = contents.lines();
            if let (Some(port), Some(path)) = (
                lines.next().and_then(|line| line.parse::<u16>().ok()),
                lines
                    .next()
                    .filter(|path| path.starts_with("/devtools/browser/")),
            ) {
                break (port, format!("ws://127.0.0.1:{port}{path}"));
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(errors::AppError::Other(
                "Chrome fixture did not publish its DevTools endpoint within 10 seconds".into(),
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    };

    let stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|error| {
            errors::AppError::Other(format!(
                "could not connect to the Chrome fixture DevTools endpoint: {error}"
            ))
        })?;
    let request = websocket_url.into_client_request().map_err(|error| {
        errors::AppError::Other(format!(
            "could not create the Chrome fixture DevTools request: {error}"
        ))
    })?;
    let (mut socket, _) = tokio_tungstenite::client_async(request, stream)
        .await
        .map_err(|error| {
            errors::AppError::Other(format!(
                "could not connect to the Chrome fixture DevTools endpoint: {error}"
            ))
        })?;
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::json!({
                "id": 1,
                "method": "Extensions.loadUnpacked",
                "params": {"path": extension_dir.canonicalize()?},
            })
            .to_string()
            .into(),
        ))
        .await
        .map_err(|error| {
            errors::AppError::Other(format!("could not request extension installation: {error}"))
        })?;

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let message = tokio::time::timeout(remaining, socket.next())
            .await
            .map_err(|_| {
                errors::AppError::Other("Chrome fixture extension installation timed out".into())
            })?
            .ok_or_else(|| {
                errors::AppError::Other(
                    "Chrome fixture closed DevTools during extension installation".into(),
                )
            })?
            .map_err(|error| {
                errors::AppError::Other(format!(
                    "Chrome fixture DevTools failed during extension installation: {error}"
                ))
            })?;
        let tokio_tungstenite::tungstenite::Message::Text(text) = message else {
            continue;
        };
        let response: serde_json::Value = serde_json::from_str(&text)?;
        if response.get("id").and_then(serde_json::Value::as_u64) != Some(1) {
            continue;
        }
        if let Some(error) = response.get("error") {
            return Err(errors::AppError::Other(format!(
                "Chrome fixture could not install the extension: {error}"
            )));
        }
        if response
            .pointer("/result/id")
            .and_then(serde_json::Value::as_str)
            .is_none()
        {
            return Err(errors::AppError::Other(
                "Chrome fixture did not return the installed extension id".into(),
            ));
        }
        return Ok(());
    }
}

#[cfg(not(test))]
pub fn run_browser_chrome_attach_smoke_cli() -> bool {
    // The runtime proves native bridge behavior, not where its executable came
    // from. Only the external artifact verifier can attest release provenance.
    const EVIDENCE_LEVEL: &str = "native_runtime_smoke";

    let mut args = std::env::args();
    let _program = args.next();
    let Some(flag) = args.next() else {
        return false;
    };
    if flag != "--browser-chrome-attach-smoke" {
        return false;
    }
    desktop_context::reject_world_request_for_cli();
    let Some(output) = args.next() else {
        eprintln!("usage: CodeFactory --browser-chrome-attach-smoke <receipt.json>");
        std::process::exit(2);
    };
    if args.next().is_some() {
        eprintln!("usage: CodeFactory --browser-chrome-attach-smoke <receipt.json>");
        std::process::exit(2);
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|error| {
            eprintln!("Chrome-attachment smoke could not start: {error}");
            std::process::exit(1);
        });
    let output_path = std::path::PathBuf::from(output);
    let result = runtime.block_on(async {
        let cwd = output_path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .to_path_buf();
        let browser_fixture = std::env::var_os("CODEFACTORY_BROWSER_CHROME_FIXTURE")
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                errors::AppError::Other(
                    "CODEFACTORY_BROWSER_CHROME_FIXTURE must be 'managed' or name the Chrome for Testing executable used by the runtime smoke"
                        .into(),
                )
            })?;
        let browser_binary = if browser_fixture == std::ffi::OsStr::new("managed") {
            browser::download::ensure_installed(&|_| {}).await?.binary
        } else {
            std::path::PathBuf::from(browser_fixture)
        };
        if !browser_binary.is_file() {
            return Err(errors::AppError::Other(format!(
                "Chrome fixture executable does not exist: {}",
                browser_binary.display()
            )));
        }
        let browser_version = tokio::process::Command::new(&browser_binary)
            .no_window()
            .arg("--version")
            .output()
            .await?;
        if !browser_version.status.success() {
            return Err(errors::AppError::Other(
                "Chrome fixture did not report a version".into(),
            ));
        }
        let browser_fixture_version =
            String::from_utf8_lossy(&browser_version.stdout).trim().to_string();
        if !browser_fixture_version.starts_with("Google Chrome for Testing ") {
            return Err(errors::AppError::Other(format!(
                "browser fixture must be Chrome for Testing, got {browser_fixture_version}"
            )));
        }
        let bridge = std::sync::Arc::clone(&tools::browser_session::BRIDGE);
        let pairing = bridge.start().await?;
        let extension_fixture = tempfile::Builder::new()
            .prefix("browser-extension-fixture-")
            .tempdir_in(&cwd)?;
        browser::extension_package::materialize(extension_fixture.path())
            .map_err(errors::AppError::Other)?;
        browser::extension_package::write_pairing(
            extension_fixture.path(),
            pairing.port,
            &pairing.token,
        )
        .map_err(errors::AppError::Other)?;
        let extension_dir = extension_fixture.path();
        let browser_profile = tempfile::Builder::new()
            .prefix("browser-chrome-attach-profile-")
            .tempdir_in(&cwd)?;
        let fixture_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let fixture_port = fixture_listener.local_addr()?.port();
        let fixture_server = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt as _;
            while let Ok((mut stream, _)) = fixture_listener.accept().await {
                let body = b"<!doctype html><title>CodeFactory attachment fixture</title><h1>Attachment fixture</h1>";
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.write_all(body).await;
            }
        });
        let mut browser_process = tokio::process::Command::new(&browser_binary).no_window();
        browser_process
            .arg(format!(
                "--user-data-dir={}",
                browser_profile.path().display()
            ))
            .arg("--enable-unsafe-extension-debugging")
            .arg("--remote-debugging-address=127.0.0.1")
            .arg("--remote-debugging-port=0")
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--no-sandbox")
            // This fixture owns a disposable profile and must never consult
            // the developer or runner login Keychain. Without the same
            // credential isolation Chromium automation libraries use, macOS
            // opens a blocking "Chromium keychain not found" dialog even
            // though no test assertion needs stored passwords.
            .arg("--password-store=basic")
            .arg("--use-mock-keychain")
            .arg("--disable-background-networking")
            .arg("--disable-component-update")
            .arg("--disable-sync")
            .arg("--window-position=-10000,-10000")
            .arg("--window-size=800,600")
            .arg(format!("http://127.0.0.1:{fixture_port}/"))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        let mut browser_process = browser_process.spawn().map_err(|error| {
            errors::AppError::Other(format!("could not start the Chrome fixture: {error}"))
        })?;
        load_chrome_attachment_fixture_extension(browser_profile.path(), extension_dir).await?;
        if !bridge
            .wait_until_connected(std::time::Duration::from_secs(40))
            .await
        {
            return Err(errors::AppError::Other(
                "Chrome fixture did not connect to the native extension bridge within 40 seconds"
                    .into(),
            ));
        }
        let owner_session_id = format!("browser-attach-smoke-{}", uuid::Uuid::new_v4());
        let ctx = tools::ExecCtx {
            cwd,
            app: None,
            db: None,
            session_id: Some(owner_session_id.clone()),
            root_turn_id: None,
            task_id: None,
            outer_receipt_id: None,
            mutation_permit: None,
            knowledge_library_ids: None,
            settings: None,
        };

        let attached =
            tools::browser_session::execute(serde_json::json!({"action":"attach"}), &ctx).await?;
        if attached.status != tools::ToolExecutionStatus::Done {
            return Err(errors::AppError::Other(attached.content));
        }
        let session_id = attached
            .content
            .lines()
            .find_map(|line| {
                line.strip_prefix("Attached user Chrome session: ")
                    .and_then(|value| value.split('.').next())
            })
            .ok_or_else(|| {
                errors::AppError::Other("attach smoke did not receive a session id".into())
            })?
            .to_string();
        let attached_kind = tools::browser_session::list_managed_sessions()
            .iter()
            .find(|session| session.session_id == session_id)
            .map(|session| session.kind.as_str())
            == Some("attached_chrome");
        let tabs_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        let tab_observation_ok = loop {
            let tabs = tools::browser_session::execute(
                serde_json::json!({"action":"tabs","session_id":session_id}),
                &ctx,
            )
            .await?;
            let observed = !tabs.is_error
                && tabs.status == tools::ToolExecutionStatus::Done
                && !tabs.content.contains("No readable tabs are open");
            if observed || tokio::time::Instant::now() >= tabs_deadline {
                break observed;
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        };
        let closed = tools::browser_session::execute(
            serde_json::json!({"action":"close","session_id":session_id}),
            &ctx,
        )
        .await?;
        let lease_gone = !tools::browser_session::list_managed_sessions()
            .iter()
            .any(|session| session.session_id == session_id);
        let browser_process_alive_after_detach = browser_process.try_wait()?.is_none();
        let receipt = serde_json::json!({
            "scenario_id": "RTE-003",
            "status": if attached_kind
                && tab_observation_ok
                && !closed.is_error
                && lease_gone
                && browser_process_alive_after_detach
            {
                "passed"
            } else {
                "failed"
            },
            "evidence_level": EVIDENCE_LEVEL,
            "native_tool": "browser_session",
            "connection_kind": "attached_chrome",
            "browser_fixture_version": browser_fixture_version,
            "extension_installation_fixture": "cdp_unpacked",
            "tab_observation_ok": tab_observation_ok,
            "detached_without_managed_close": closed.content.contains("Chrome was left open"),
            "lease_reclaimed_after_detach": lease_gone,
            "browser_process_alive_after_detach": browser_process_alive_after_detach,
        });
        std::fs::write(
            &output_path,
            serde_json::to_vec_pretty(&receipt).unwrap_or_default(),
        )?;
        tools::browser_session::close_for_session(&owner_session_id).await;
        let _ = browser_process.start_kill();
        let _ = browser_process.wait().await;
        fixture_server.abort();
        if receipt["status"] == "passed"
            && receipt["detached_without_managed_close"] == true
            && receipt["browser_process_alive_after_detach"] == true
        {
            Ok(receipt)
        } else {
            Err(errors::AppError::Other(receipt.to_string()))
        }
    });

    match result {
        Ok(receipt) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&receipt).unwrap_or_default()
            );
            true
        }
        Err(error) => {
            let receipt = serde_json::json!({
                "scenario_id": "RTE-003",
                "status": "failed",
                "evidence_level": EVIDENCE_LEVEL,
                "error": error.to_string(),
            });
            let _ = std::fs::write(
                &output_path,
                serde_json::to_vec_pretty(&receipt).unwrap_or_default(),
            );
            eprintln!("Chrome-attachment smoke failed: {error}");
            std::process::exit(1);
        }
    }
}

/// Handle the release-only headless-construction smoke before Tauri
/// initializes (keystone slice 3). Returns `false` for ordinary app startup
/// and exits non-zero on smoke failure. Proves the packaged binary can build
/// the real `AgentLoop` with no `AppHandle` — the Windows loader path #166
/// made fragile — as a `not(test)` binary rather than the unit-test EXE.
///
/// `#[cfg(not(test))]`: as a crate-public root it would otherwise force
/// `AgentLoop` construction (and its Tauri `AppHandle` machinery) into the
/// unit-test EXE, whose Windows loader aborts with `STATUS_ENTRYPOINT_NOT_FOUND`
/// (#166). The bin (`main.rs`) links the non-test lib, so it still sees this.
#[cfg(not(test))]
pub fn run_headless_smoke_cli() -> bool {
    let mut args = std::env::args();
    let _program = args.next();
    let Some(flag) = args.next() else {
        return false;
    };
    if flag != "--headless-smoke" && flag != "--thin-executor-liveness-smoke" {
        return false;
    }
    desktop_context::reject_world_request_for_cli();
    let Some(output) = args.next() else {
        eprintln!("usage: CodeFactory --headless-smoke <receipt.json>");
        std::process::exit(2);
    };
    if args.next().is_some() {
        eprintln!("usage: CodeFactory --headless-smoke <receipt.json>");
        std::process::exit(2);
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|error| {
            eprintln!("Headless smoke could not start: {error}");
            std::process::exit(1);
        });
    if flag == "--thin-executor-liveness-smoke" {
        match runtime.block_on(commands::chat::thin_executor_liveness_smoke()) {
            Ok(receipt) => {
                std::fs::write(&output, serde_json::to_vec_pretty(&receipt).expect("receipt JSON"))
                    .expect("write liveness receipt");
                println!("{receipt}");
                return true;
            }
            Err(error) => {
                eprintln!("Thin executor liveness smoke failed: {error}");
                std::process::exit(1);
            }
        }
    }
    match runtime.block_on(agent::AgentLoop::run_headless_smoke(std::path::Path::new(
        &output,
    ))) {
        Ok(receipt) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&receipt).unwrap_or_default()
            );
            true
        }
        Err(error) => {
            eprintln!("Headless smoke failed: {error}");
            std::process::exit(1);
        }
    }
}

const DATABASE_UPGRADE_FAILED: &str = "Database upgrade failed. CodeFactory did not start. You can still use your previous version of CodeFactory.";

// The release gate enters the real desktop setup but must never read or write
// the user's app data. Require a pre-seeded database below the OS temp root.
fn startup_migration_smoke_dir() -> std::io::Result<Option<std::path::PathBuf>> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new("--startup-migration-smoke")) {
        return Ok(None);
    }
    let invalid = || std::io::Error::new(std::io::ErrorKind::InvalidInput, "expected an isolated temporary database fixture");
    let requested = std::path::PathBuf::from(args.next().ok_or_else(invalid)?);
    let dir = std::fs::canonicalize(&requested)?;
    let temp = std::fs::canonicalize(std::env::temp_dir())?;
    let db = dir.join("codefactory.db");
    if args.next().is_some() || dir == temp || !dir.starts_with(&temp)
        || !std::fs::symlink_metadata(db)?.file_type().is_file()
    {
        return Err(invalid());
    }
    Ok(Some(requested))
}

pub fn run() {
    let context = tauri::generate_context!();
    // A dead stdout/stderr pipe must not take the whole process with it; repair
    // both streams before the first log line and before any GUI work starts.
    // See `std_stream_guard` for the v1.114.0 crash. This stays after the
    // context line on purpose: `tests/test_desktop_isolation_contract.py`
    // requires the context macro call to open `run()`.
    crate::std_stream_guard::install();
    // U34: the local-only dispatch client entry. `src-tauri/src/main.rs` is the
    // E2E-001 trust root and an ordinary PR must keep it byte-identical, so the
    // client is resolved here — the entry the frozen main falls through to —
    // after the context is fixed (desktop isolation contract)
    // and before any Tauri/GUI work starts. It never re-implements behaviour: the
    // request goes to the same code path the GUI uses (`src/lib/desktopDispatch.ts`).
    if run_headless_dispatch_cli(&context.config().identifier) {
        return;
    }
    match desktop_context::initialize(&context) {
        Ok(desktop_context::DesktopContext::Normal) => {}
        Ok(desktop_context::DesktopContext::Synthetic(synthetic)) => {
            if let Err(error) = desktop_context::run_synthetic(context, synthetic) {
                eprintln!("Synthetic desktop rejected: {error}");
                std::process::exit(1);
            }
            return;
        }
        Ok(desktop_context::DesktopContext::Rejected) | Err(_) => {
            eprintln!("Desktop isolation validation rejected startup");
            std::process::exit(1);
        }
    }
    let mut context = context;
    let smoke_dir = startup_migration_smoke_dir().unwrap_or_else(|error| {
        eprintln!("Startup migration smoke rejected: {error}");
        std::process::exit(2);
    });
    if smoke_dir.is_some() {
        // Do not create a WebView or enter normal runtime initialization with a fixture.
        context.config_mut().app.windows.clear();
    }
    // CF-DOT-009: keep the guard through the whole event loop. A contender
    // exits before plugins, windows, migrations or recovery can run. Synthetic
    // startup fixtures never claim a production directory.
    #[cfg(target_os = "macos")]
    let _instance = if smoke_dir.is_none() {
        match headless_dispatch::instance::enter(&context.config().identifier) {
            Ok(Some(owner)) => Some(owner),
            Ok(None) => return,
            Err(error) => {
                eprintln!("CodeFactory startup refused: {}", error.message);
                std::process::exit(1);
            }
        }
    } else {
        None
    };
    let exit_dir = smoke_dir.clone();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    tauri::Builder::default()
        .plugin(
            tauri::plugin::Builder::<tauri::Wry, ()>::new("exit-observer")
                .on_event(move |app, event| {
                    if exit_dir.is_some() {
                        return;
                    }
                    match event {
                    tauri::RunEvent::ExitRequested { code, .. } => {
                        if let Ok(dir) = app.path().app_data_dir() {
                            startup_recovery::record_exit(
                                &dir,
                                &startup_recovery::exit_reason(*code),
                            );
                        }
                    }
                    tauri::RunEvent::Exit => {
                        if let Ok(dir) = app.path().app_data_dir() {
                            startup_recovery::record_exit(&dir, "exit");
                        }
                    }
                    _ => {}
                    }
                })
                .build(),
        )
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        // 菜单栏点击统一在这里翻译成前端事件:原生侧只发信封,具体行为由前端
        // 走和界面按钮完全相同的那条代码路径。
        .on_menu_event(|app, event| {
            crate::menu::handle_menu_event(app, event.id().as_ref());
        })
        .setup(move |app| {
            let setup_started = std::time::Instant::now();
            let data_dir = match &smoke_dir {
                Some(dir) => dir.clone(),
                None => app.path().app_data_dir()?,
            };
            std::fs::create_dir_all(&data_dir)?;
            // M267/R3：额度判定逐行落到应用数据目录，事后能直接查“当时按什么
            // 数据判成了什么”，不必再靠复现那一小时的调用。
            crate::agent::quota_cap::shared_quota_ledger()
                .install_audit_log(data_dir.join("quota-decisions.jsonl"));
            startup_recovery::record(&data_dir, "setup", "started", std::time::Duration::ZERO);
            // Before anything else can panic: a stripped release binary with
            // `panic = "abort"` leaves a crash report that names no symbols and
            // a message on a stderr nobody reads (v1.78.6, 2026-08-10).
            crate::panic_log::install(&data_dir);

            // A version change snapshot must finish before connect_startup can
            // begin migrations. The marker is advanced only after startup
            // schema repair succeeds, so a failed startup retries safely.
            let db_path = data_dir.join("codefactory.db");
            let app_version = app.package_info().version.to_string();
            if db_path.exists() {
                let free_space = available_space(&data_dir)?;
                tauri::async_runtime::block_on(backup_before_migrations_at_version(
                    &data_dir,
                    &db_path,
                    chrono::Local::now().date_naive(),
                    free_space,
                    &app_version,
                ))?;
            }

            let db_url = format!("sqlite:{}", db_path.display());
            let db_started = std::time::Instant::now();
            startup_recovery::record(&data_dir, "database", "started", std::time::Duration::ZERO);
            let pool = match tauri::async_runtime::block_on(storage::db::connect_startup(&db_url)) {
                Ok(pool) => pool,
                Err(error) => {
                    use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
                    tracing::error!(%error, "{DATABASE_UPGRADE_FAILED}");
                    startup_recovery::record(&data_dir, "database", "failed", db_started.elapsed());
                    if let Some(window) = app.get_webview_window("main") {
                        let _ = window.hide();
                    }
                    app.dialog().message(DATABASE_UPGRADE_FAILED)
                        .title("CodeFactory — Database upgrade failed")
                        .kind(MessageDialogKind::Error)
                        .show(|_| std::process::exit(1));
                    return Ok(());
                }
            };
            match tauri::async_runtime::block_on(restore_m313c_ended_sessions(&pool, &data_dir)) {
                Ok(restored) if restored > 0 => tracing::info!(restored, "M313c: restored ended session projections"),
                Err(error) => tracing::warn!(%error, "M313c: session restore deferred to next startup"),
                _ => {}
            }
            tauri::async_runtime::block_on(storage::db::retire_legacy_framework_questions(&pool))?;
            record_successful_backup_version(&data_dir, &app_version)?;
            startup_recovery::record(&data_dir, "database", "completed", db_started.elapsed());
            if smoke_dir.is_some() {
                tauri::async_runtime::block_on(pool.close());
                std::process::exit(0);
            }

            crate::window_state::restore_and_track_main_window(app)?;
            if let Err(error) = crate::menu::install(app.handle()) {
                tracing::warn!("session menu unavailable: {error}");
            }
            // 仅隐藏 Windows 主窗口的菜单行，保留已安装的加速键和会话同步句柄。
            #[cfg(target_os = "windows")]
            if let Some(window) = app.get_webview_window("main") {
                if let Err(error) = window.hide_menu() {
                    tracing::warn!("failed to hide main window menu: {error}");
                }
            }
            // U34: publish the local dispatch bridge only after startup migration.
            #[cfg(unix)]
            match crate::headless_dispatch::bridge::start(app.handle()) {
                Ok(bridge) => { app.manage(bridge); }
                Err(error) => tracing::warn!("local task entry unavailable: {}", error.message),
            }
            let settings = config::settings::load();
            // CF-WINDOW-R6：把持久化的会话豁免读回内存，重启后依然有效。
            agent::usage_windows::hydrate_session_overrides();

            // The ordinary daily snapshot runs only after migrations and schema
            // repair completed. Pruning occurs after any new snapshot is written.
            let backup_dir = data_dir.clone();
            let backup_path = db_path.clone();
            tauri::async_runtime::spawn(async move {
                let started = std::time::Instant::now();
                let status = if backup_db_daily(&backup_dir, &backup_path).await.is_ok() { "completed" } else { "failed" };
                startup_recovery::record(&backup_dir, "daily-backup", status, started.elapsed());
            });
            agent::daily_spend_live::install_database(pool.clone());

            // Continuously claim expired identity-complete delivery runs, then
            // resume only already-authorized work. This also recovers a lost
            // in-process tool future; startup is merely the first poll.
            let process_instance = format!(
                "{}:{}",
                std::process::id(),
                storage::db::current_process_start_token()
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
            );
            let delivery_settings = settings.clone();
            let process_identity = agent::delivery_run::ProcessIdentity::new(
                process_instance.clone(),
                &app_version,
                option_env!("CODEFACTORY_BUILD_NUMBER").unwrap_or(&app_version),
            );
            // Create a single McpManager and wrap in Arc so it can be shared with
            // the startup task and also managed by Tauri.
            let mcp_manager = Arc::new(mcp::McpManager::new());

            // Auto-start enabled MCP servers in background
            let enabled_servers: Vec<_> = settings
                .mcp_servers
                .iter()
                .filter(|s| s.enabled)
                .cloned()
                .collect();
            {
                let mcp_clone = Arc::clone(&mcp_manager);
                tauri::async_runtime::spawn(async move {
                    for cfg in enabled_servers {
                        if let Err(e) = mcp_clone.start_server(cfg.clone()).await {
                            tracing::warn!("Failed to start MCP server '{}': {e}", cfg.id);
                        }
                    }
                });
            }

            let objective_pool = pool.clone();
            // M191: knowledge libraries maintain themselves — the clone keeps a
            // handle for the watcher/reconciler before the pool moves into state.
            app.manage(AppState {
                db: Arc::new(RwLock::new(pool)),
                settings: Arc::new(RwLock::new(settings)),
                pending_permissions: Arc::new(Mutex::new(HashMap::new())),
                chat_cancels: Arc::new(Mutex::new(HashMap::new())),
                interjections: Arc::new(Mutex::new(HashMap::new())),
                update_restart_reserved: Arc::new(AtomicBool::new(false)),
                update_download: Default::default(),
                update_consent: Default::default(),
                update_restart_admission: Arc::new(tokio::sync::Mutex::new(())),
            });
            // Manage the Arc so all commands share the same McpManager instance.
            app.manage(mcp_manager);
            // Recovery adapters can run as soon as the first supervisor poll
            // fires, so every process-local dependency must already be
            // managed before stale Objectives are made due.
            let scheduler_handles: commands::tasks::SchedulerHandles =
                Arc::new(Mutex::new(HashMap::new()));
            app.manage(scheduler_handles);
            app.manage(commands::terminal::TerminalState::new());
            let app = app.handle().clone();
            codex_auth::start_catalog_refresh(app.clone());
            agent::turn_view::install(app.clone());
            let recovery_log_dir = data_dir.clone();
            startup_recovery::spawn(data_dir.clone(), move || {
            let stage_started = std::time::Instant::now();
            startup_recovery::record(&data_dir, "spend-rebuild", "started", std::time::Duration::ZERO);
            // Preserve quota restoration before any automatic recovery admission.
            tauri::async_runtime::block_on(agent::daily_spend_live::rebuild(
                &objective_pool, &delivery_settings, agent::quota_cap::daily_spend::ledger(), chrono::Utc::now().timestamp_millis(),
            ))?;
            startup_recovery::record(&data_dir, "spend-rebuild", "completed", stage_started.elapsed());
            let spend_settings = delivery_settings.clone();
            tauri::async_runtime::spawn(async move { agent::daily_spend_live::refresh(&spend_settings, true).await; });
            tauri::async_runtime::block_on(agent::journal::recover_orphaned_tasks(
                &objective_pool, agent::journal::OrphanScope::All,
            ))?;
            let objective_store = agent::objective::ObjectiveStore::new(objective_pool.clone());
            let cancelled_sessions = tauri::async_runtime::block_on(
                objective_store.consume_pending_chat_session_cancellations(),
            )?;
            if cancelled_sessions > 0 {
                tracing::info!(
                    count = cancelled_sessions,
                    "startup: persisted session stops settled before recovery admission"
                );
            }
            let cancelled_objectives = tauri::async_runtime::block_on(
                objective_store.consume_pending_chat_cancellations(),
            )?;
            if cancelled_objectives > 0 {
                tracing::info!(
                    count = cancelled_objectives,
                    "startup: persisted chat cancellations settled before recovery admission"
                );
            }
            tauri::async_runtime::block_on(
                agent::thin_restart::capture_restart_interruptions(&objective_pool),
            )?;
            let interrupted_tools = tauri::async_runtime::block_on(
                agent::thin_restart::reconcile_interrupted_tool_calls_on_startup(&objective_pool),
            )?;
            if interrupted_tools > 0 {
                tracing::info!(
                    count = interrupted_tools,
                    "startup: interrupted tool calls settled before recovery admission"
                );
            }
            let stale_chat_runs = tauri::async_runtime::block_on(
                objective_store.reconcile_stale_chat_run_controls(&process_instance),
            )?;
            if stale_chat_runs > 0 {
                tracing::info!(
                    count = stale_chat_runs,
                    "startup: retired prior-process chat transports before objective recovery"
                );
            }
            // M188: retire orphan transports and settle merged sessions before
            // admitting restart recovery, which could otherwise revive old PRs.
            tauri::async_runtime::block_on(agent::thin_derive::reconcile_orphan_turns(&objective_pool))?;
            let stage_started = std::time::Instant::now();
            startup_recovery::record(&data_dir, "merged-settlement", "started", std::time::Duration::ZERO);
            tauri::async_runtime::block_on(agent::thin_derive::settle_merged_sessions(&objective_pool))?;
            startup_recovery::record(&data_dir, "merged-settlement", "completed", stage_started.elapsed());
            let reconciled_pm_workers = tauri::async_runtime::block_on(
                commands::pm_runtime::reconcile_runtime(&objective_pool),
            )?;
            if reconciled_pm_workers > 0 {
                tracing::info!(count = reconciled_pm_workers, "startup: terminal PM workers settled and their PM sessions were woken");
            }
            commands::pm_tasks::start(objective_pool.clone());
            crate::agent::background_tasks::start_runtime(app.clone());
            // Resume only roots captured from an exited process. A cached
            // session status or missing in-memory executor is not evidence.
            let resumed_thin_sessions = tauri::async_runtime::block_on(
                agent::thin_restart::resume_running_without_executor(
                    app.clone(),
                    &objective_pool,
                    agent::thin_restart::ResumeOrigin::Startup,
                ),
            );
            tauri::async_runtime::block_on(agent::thin_restart::resume_running_without_executor(
                app.clone(), &objective_pool, agent::thin_restart::ResumeOrigin::ModelAvailability,
            ));
            if resumed_thin_sessions > 0 {
                tracing::info!(
                    count = resumed_thin_sessions,
                    "startup: thin sessions left running without an executor are resumed"
                );
            }
            let recovered_exhausted_reprompts = tauri::async_runtime::block_on(
                objective_store.reconcile_unconsumed_exhausted_chat_reprompts(),
            )?;
            if recovered_exhausted_reprompts > 0 {
                tracing::info!(
                    count = recovered_exhausted_reprompts,
                    "startup: resumed user messages swallowed by the exhausted recovery ceiling"
                );
            }
            let reclassified_technical_handbacks = tauri::async_runtime::block_on(
                objective_store.reclassify_synthetic_technical_handbacks(),
            )?;
            if reclassified_technical_handbacks > 0 {
                tracing::info!(
                    count = reclassified_technical_handbacks,
                    "startup: reclassified synthetic technical handbacks as system-owned incidents"
                );
            }
            tauri::async_runtime::block_on(objective_store.sync_recovery_capabilities())?;
            let reactivated_incidents = tauri::async_runtime::block_on(
                objective_store.reactivate_eligible_incidents(32),
            )?;
            if !reactivated_incidents.is_empty() {
                tracing::info!(
                    count = reactivated_incidents.len(),
                    capability_revision = agent::objective::RECOVERY_CAPABILITY_REVISION,
                    "startup: newer recovery contract reactivated parked system incidents"
                );
            }
            let provider_recoveries = tauri::async_runtime::block_on(
                agent::objective_supervisor::reconcile_provider_recovery_on_startup(
                    &objective_pool,
                ),
            )?;
            if provider_recoveries > 0 {
                tracing::info!(
                    count = provider_recoveries,
                    "startup: provider attempts moved to evidence-gated recovery before generic active reconciliation"
                );
            }
            let browser_recoveries = tauri::async_runtime::block_on(
                agent::objective_supervisor::reconcile_browser_recovery_on_startup(
                    &objective_pool,
                ),
            )?;
            if browser_recoveries > 0 {
                tracing::info!(
                    count = browser_recoveries,
                    "startup: browser operations moved to evidence-gated recovery before generic active reconciliation"
                );
            }
            let stale_permission_prompts = tauri::async_runtime::block_on(
                agent::permission_intent::PermissionIntentStore::new(objective_pool.clone())
                    .reconcile_stale_process_channels(
                        &process_instance,
                        chrono::Utc::now().timestamp_millis(),
                    ),
            )?;
            if stale_permission_prompts > 0 {
                tracing::info!(
                    count = stale_permission_prompts,
                    "startup: prior-process permission prompts moved to typed recovery"
                );
            }
            let stale_objectives = tauri::async_runtime::block_on(
                objective_store.reconcile_stale_active_objectives(&process_instance),
            )?;
            if stale_objectives > 0 {
                tracing::info!(
                    count = stale_objectives,
                    "startup: active objectives moved to system-owned recovery"
                );
            }
            // U18/R4: an Objective owns one live chat turn. Reprompts and steers
            // leave extra non-terminal turns behind (and terminal Objectives can
            // keep `active` ghosts), which render as 运行中 forever and make the
            // composer queue instead of send. Idempotent: only non-terminal rows
            // are touched, and `sessions.updated_at` is never rewritten.
            let converged_turns = tauri::async_runtime::block_on(
                objective_store.reconcile_stale_chat_turns(),
            )?;
            if converged_turns > 0 {
                tracing::info!(
                    count = converged_turns,
                    "startup: superseded chat turns converged to their exact terminal state"
                );
            }
            let (before, after) = tauri::async_runtime::block_on(
                agent::turn_view::reconcile_legacy_projections(&objective_pool),
            )?;
            tracing::info!(before, after, "startup: M325 retired stale turn projections");
            match tauri::async_runtime::block_on(codex_auth::observe_chatgpt_auth_on_startup(
                &objective_pool,
            )) {
                Ok(result) if result.receipts_recorded > 0 => tracing::info!(
                    queued = result.queued_objectives,
                    receipts = result.receipts_recorded,
                    "startup: ChatGPT Keychain capability reconciled before recovery admission"
                ),
                Ok(_) => {}
                Err(error) => tracing::warn!(
                    %error,
                    "startup: ChatGPT capability observation deferred"
                ),
            }
            tools::delivery::spawn_delivery_recovery_supervisor(
                objective_pool.clone(),
                delivery_settings,
                process_identity,
            );
            agent::objective_supervisor::spawn_objective_recovery_supervisor(
                app.clone(),
                objective_pool.clone(),
            );
            agent::execution_workspace::spawn_cleanup_supervisor(
                objective_pool.clone(),
                data_dir.join("execution-workspaces"),
                process_instance.clone(),
            );
            agent::execution_workspace::spawn_build_cache_supervisor(
                objective_pool.clone(),
                data_dir.join("execution-workspaces"),
            );
            // M151 R10: a managed worktree can drift (branch switched by the
            // session itself, directory deleted) while the app is closed. Heal
            // those once on startup instead of letting the session sit parked.
            agent::merged_pr_reconcile::spawn(objective_pool.clone());
            agent::execution_workspace::spawn_incident_healer(objective_pool.clone());
            agent::quota_live::spawn_refresh(app.clone());

            let browser_reclaim_pool = objective_pool.clone();
            tauri::async_runtime::spawn(async move {
                match tools::browser_session::reclaim_on_startup_with_pool(&browser_reclaim_pool)
                    .await
                {
                    Ok(reclaimed) if reclaimed > 0 => tracing::info!(
                        "startup: reclaimed {reclaimed} browser session(s) with no unresolved recovery contract"
                    ),
                    Ok(_) => {}
                    Err(error) => tracing::warn!(
                        %error,
                        "startup: browser session reclamation deferred to preserve recovery evidence"
                    ),
                }
            });

            // Start the extension bridge as part of coming up, not on the first
            // visit to Settings. An extension the user paired weeks ago is
            // dialling for a listener the moment their browser is open, and
            // starting here is also what refreshes the pairing file in the
            // extension's folder — so a restart re-pairs itself instead of
            // sending the user back to Settings to copy a new port.
            let browser_pairing_pool = objective_pool.clone();
            tauri::async_runtime::spawn(async move {
                let bridge = std::sync::Arc::clone(&tools::browser_session::BRIDGE);
                match bridge.start().await {
                    Ok(pairing) => {
                        tracing::info!(
                            "startup: browser extension bridge listening on {}",
                            pairing.port
                        );
                        loop {
                            if bridge.connected().await {
                                if let Err(error) = tools::browser_session::resume_login_objectives(
                                    &browser_pairing_pool,
                                ).await {
                                    tracing::warn!(%error, "browser login observation deferred; system will retry");
                                }
                                match commands::browser_sessions::resume_browser_pairing_objectives(
                                    &browser_pairing_pool,
                                )
                                .await
                                {
                                    Ok(resumed) if resumed > 0 => tracing::info!(
                                        count = resumed,
                                        "browser pairing restored; objectives queued for automatic continuation"
                                    ),
                                    Ok(_) => {}
                                    Err(error) => tracing::warn!(
                                        %error,
                                        "browser pairing recovery observation deferred"
                                    ),
                                }
                            }
                            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                        }
                    }
                    Err(error) => {
                        // Not fatal: everything except the extension backend works
                        // without it, and Settings will report the failure if the
                        // user goes looking.
                        tracing::warn!("startup: could not start the extension bridge: {error}")
                    }
                }
            });

            Ok(())
            });
            startup_recovery::record(&recovery_log_dir, "setup", "completed", setup_started.elapsed());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            menu::sync_session_menu,
            menu::read_session_clipboard,
            commands::dispatch::dispatch_reply,
            agent::usage_windows::set_session_usage_window_override,
            agent::usage_windows::get_session_usage_window_overrides,
            commands::settings::get_settings,
            commands::settings::save_settings,
            commands::settings::subscription_quota_status,
            commands::settings::save_api_key,
            commands::settings::delete_api_key,
            agent::update_recovery::prepare_update_install,
            agent::update_recovery::cancel_update_download,
            commands::update_safety::preview_update_install,
            commands::update_safety::reserve_update_install,
            commands::update_safety::retry_update_install,
            #[cfg(target_os = "macos")]
            commands::update_workspace::update_workspace,
            commands::update_safety::observe_update_install,
            commands::update_safety::release_update_install_reservation,
            commands::update_safety::force_update_install,
            codex_auth::codex_login,
            codex_auth::codex_login_start,
            codex_auth::codex_login_status,
            codex_auth::codex_login_open,
            codex_auth::codex_login_cancel,
            codex_auth::codex_logout,
            codex_auth::codex_account,
            codex_auth::save_retry::retry_login_save,
            codex_auth::codex_models,
            codex_auth::apply_codex_models,
            commands::backup::export_user_data,
            commands::backup::import_user_data,
            commands::backup::get_data_dir,
            commands::browser_sessions::list_browser_sessions,
            commands::build_cache::build_cache_report,
            commands::build_cache::build_cache_cleanup,
            commands::browser_sessions::close_browser_session,
            commands::browser_sessions::browser_bridge_pairing,
            commands::browser_sessions::browser_bridge_reconnect,
            commands::browser_sessions::browser_extension_prepare,
            commands::browser_sessions::browser_extension_reveal,
            commands::browser_sessions::browser_open_extensions_page,
            commands::browser_sessions::browser_chromium_status,
            commands::browser_sessions::browser_download_chromium,
            commands::browser_sessions::embedded_browser_mount,
            commands::browser_sessions::embedded_browser_resize,
            commands::browser_sessions::embedded_browser_set_visible,
            commands::browser_sessions::embedded_browser_unmount,
            commands::checkpoints::list_checkpoints,
            commands::checkpoints::checkpoint_changeset,
            commands::checkpoints::revert_checkpoint,
            commands::control_plane::get_control_plane_snapshot,
            commands::objective_health::get_objective_health,
            commands::session_liveness::query_session_liveness_metrics,
            commands::session::session_diagnostics,
            commands::session::reset_session_state,
            commands::document::read_document,
            commands::memory::read_project_memory,
            commands::memory::write_project_memory,
            commands::learning::list_learning_events,
            commands::learning::list_evolution_jobs,
            commands::learning::list_evolution_decision_jobs,
            commands::learning::get_evolution_job,
            commands::learning::list_evolution_job_events,
            commands::learning::reject_learning_event,
            commands::learning::run_postmortem,
            commands::learning::mine_cross_session_patterns,
            commands::learning::self_improvement_proposal,
            commands::learning::propose_tool_gates,
            commands::learning::apply_tool_gate,
            commands::evolution::list_evolution_candidate_states,
            commands::evolution::approve_learning_event,
            commands::evolution::list_evolution_eval_case_results,
            commands::evolution::rerun_evolution_eval,
            commands::evolution::activate_evolution_candidate,
            commands::evolution::rollback_evolution_activation,
            commands::preferences::list_user_preferences,
            commands::preferences::get_effective_user_preference,
            commands::preferences::upsert_user_preference,
            commands::pm_runtime::pm_ensure,
            commands::pm_runtime::pm_send,
            commands::pm_runtime::pm_status,
            commands::pm_tasks::pm_task_list,
            commands::pm_tasks::pm_task_change,
            commands::pm_runtime::pm_list_decisions,
            commands::interjections::queue_interjection,
            commands::queued_delivery::enqueue_queued_dispatch_message,
            commands::queued_delivery::list_queued_dispatch_messages,
            commands::queued_delivery::list_queued_dispatch_message_history,
            commands::queued_delivery::claim_next_queued_dispatch_message,
            commands::queued_delivery::mark_queued_dispatch_message_delivered,
            commands::queued_delivery::mark_queued_dispatch_message_failed,
            commands::queued_delivery::fail_pending_queued_dispatch_messages,
            commands::queued_delivery::dispatch_message_status,
            commands::queued_delivery::list_sessions_with_queued_dispatch_messages,
            commands::models::list_models,
            commands::session::list_sessions,
            commands::background::list_session_background_activity,
            commands::background::stop_session_background_task,
            agent::dispatch::dispatch_delivery_receipt,
            commands::session::create_session,
            commands::session::materialize_draft_session,
            commands::session::materialize_dispatch_session,
            commands::session::update_session_permission_mode,
            commands::session::get_session_release_urgency,
            commands::session::update_session_release_urgency,
            commands::session::update_session_delivery_authorized,
            commands::session::update_session_reasoning_effort,
            commands::session::get_session,
            commands::session::find_session,
            commands::session::delete_session,
            commands::session::update_session_model,
            commands::session::update_session_model_config,
            commands::session::set_endpoint_active_model,
            commands::session::get_endpoint_active_model,
            commands::session::update_session_title,
            commands::session::get_message_page,
            commands::chat_progress::get_turn_timing_profile,
            commands::chat::send_message,
            commands::chat::send_message_anonymous,
            commands::chat::list_pending_approvals,
            commands::chat::respond_to_permission,
            commands::chat::cancel_chat,
            commands::chat::close_objective,
            commands::chat::is_chat_running,
            commands::chat::turn_view,
            commands::chat::delivery_channel_status,
            commands::chat::get_session_execution_workspace,
            commands::files::list_dir,
            commands::chat::chat_links::open_chat_link,
            commands::chat::output_files::list_output_files,
            commands::chat::output_files::open_output_file,
            commands::chat::chat_links::save_session_attachment,
            commands::chat::attachment_staging::bind_draft_documents,
            clipboard_attachments::copy_session_attachments,
            clipboard_attachments::cancel_attachment_copy,
            clipboard_attachments::paste_session_attachments,
            clipboard_attachments::attachment_metadata,
            commands::files::save_chat_attachment,
            commands::terminal::terminal_create,
            commands::terminal::terminal_write,
            commands::terminal::terminal_resize,
            commands::terminal::terminal_kill,
            commands::git::git_status,
            commands::git::git_log,
            commands::git::git_branches,
            commands::git::git_diff,
            commands::git::git_file_diff,
            commands::git::git_add,
            commands::git::git_commit,
            commands::git::git_checkout,
            commands::git::git_create_branch,
            commands::tasks::create_task_tree,
            commands::tasks::list_tasks,
            commands::tasks::get_task_dependencies,
            commands::tasks::start_implementation,
            commands::tasks::cancel_implementation,
            commands::tasks::retry_failed_tasks,
            commands::tasks::retry_tasks,
            commands::tasks::run_verification_now,
            commands::evidence::list_evidence_packs,
            commands::evidence::get_evidence_pack,
            commands::evidence::open_evidence_pack_dir,
            commands::skills::list_skills,
            commands::skills::get_skill,
            commands::skills::enable_skill,
            commands::skills::disable_skill,
            commands::skills::install_skill_from_url,
            commands::skills::select_skill_source_directory,
            commands::skills::install_skill_from_directory,
            commands::skills::scan_openclaw_skills,
            commands::skills::create_skill,
            commands::skills::update_skill,
            commands::skills::delete_skill,
            commands::skills::propose_skills_from_patterns,
            commands::skills::fetch_marketplace_skills,
            commands::skills::install_marketplace_skill,
            commands::hooks::list_hooks,
            commands::hooks::add_hook,
            commands::hooks::update_hook,
            commands::hooks::delete_hook,
            commands::hooks::test_hook,
            commands::mcp::list_mcp_servers,
            commands::mcp::add_mcp_server,
            commands::mcp::update_mcp_server,
            commands::mcp::delete_mcp_server,
            commands::mcp::enable_mcp_server,
            commands::mcp::disable_mcp_server,
            commands::mcp::list_mcp_tools,
            commands::mcp::test_mcp_tool,
            commands::git_remote::github_cli_credential_status,
            commands::git_remote::list_git_remotes,
            commands::git_remote::add_git_remote,
            commands::git_remote::delete_git_remote,
            commands::git_remote::test_git_remote,
            commands::git_remote::list_issues,
            commands::git_remote::create_issue,
            commands::git_remote::list_prs,
            commands::git_remote::create_pr,
            commands::git_remote::workspace_delivery_status,
            commands::git_remote::list_repos,
            commands::costs::get_session_cost,
            commands::costs::get_today_cost,
            commands::costs::get_monthly_cost,
            commands::costs::get_costs_by_model,
            commands::costs::list_recent_cost_entries,
            commands::costs::get_usage_dashboard,
            commands::costs::get_usage_day_detail,
            commands::costs::get_usage_budget_status,
            agent::quota_cap::get_endpoint_spend_status,
            commands::costs::get_session_usage,
        ])
        .run(context)
        .expect("error while running CodeFactory");
}
