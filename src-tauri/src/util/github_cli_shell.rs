// SPDX-License-Identifier: Apache-2.0
//! Admission for gh resolved by a managed host shell, including nested scripts.
//! The launcher runs the real binary in the original process/sandbox context;
//! the loopback server only grants or denies a budget slot, never runs commands.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use super::no_window::NoWindow;

const KEY: &str = "CODEFACTORY_GH_GATE_KEY";
const ADDRESS: &str = "CODEFACTORY_GH_GATE_ADDRESS";
const SOURCE: &str = "CODEFACTORY_GH_GATE_SOURCE";
const REAL: &str = "CODEFACTORY_GH_REAL";
const IO_TIMEOUT: Duration = Duration::from_secs(2);

pub struct ShellGate {
    dir: tempfile::TempDir,
    address: SocketAddr,
    key: Arc<String>,
    real: std::path::PathBuf,
}

impl ShellGate {
    pub(crate) fn new(app: &Path, real: &Path) -> std::io::Result<Self> {
        let dir = tempfile::Builder::new().prefix("codefactory-gh-").tempdir()?;
        let launcher = dir.path().join(if cfg!(windows) { "gh.exe" } else { "gh" });
        #[cfg(unix)]
        std::os::unix::fs::symlink(app, launcher)?;
        #[cfg(windows)]
        if std::fs::hard_link(app, &launcher).is_err() {
            std::fs::copy(app, &launcher)?;
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let address = listener.local_addr()?;
        let key = Arc::new(uuid::Uuid::new_v4().simple().to_string());
        let lifetime = Arc::downgrade(&key);
        std::thread::Builder::new().name("github-cli-admission".into()).spawn(move || {
            while let Some(key) = lifetime.upgrade() {
                match listener.accept() {
                    Ok((stream, _)) => serve(stream, &key),
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        drop(key);
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        })?;
        Ok(Self { dir, address, key, real: real.to_path_buf() })
    }

    pub fn configure(&self, command: &mut tokio::process::Command, source: &str) -> Result<(), String> {
        let path = std::env::join_paths(std::iter::once(self.dir.path().to_owned())
            .chain(super::command_env::developer_paths())).map_err(|e| e.to_string())?;
        command.env("PATH", path).env(KEY, self.key.as_str()).env(ADDRESS, self.address.to_string())
            .env(SOURCE, source).env(REAL, &self.real);
        Ok(())
    }
}

pub(crate) fn configure(command: &mut tokio::process::Command, source: &str) -> Result<(), String> {
    static GATE: OnceLock<ShellGate> = OnceLock::new();
    static INIT: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = INIT.lock().map_err(|_| "GitHub CLI launcher unavailable".to_string())?;
    if GATE.get().is_none() {
        let real = super::command_env::resolve_developer_command("gh");
        let app = std::env::current_exe().map_err(|e| e.to_string())?;
        let gate = ShellGate::new(&app, &real).map_err(|e| format!("GitHub CLI launcher unavailable: {e}"))?;
        let _ = GATE.set(gate);
    }
    GATE.get().expect("initialized under lock").configure(command, source)
}

fn serve(mut stream: TcpStream, key: &str) {
    // BSD may inherit the listener's nonblocking flag on accepted sockets.
    // Read the complete request even when accept wins the race with the write.
    if stream.set_nonblocking(false).is_err()
        || stream.set_read_timeout(Some(IO_TIMEOUT)).is_err()
        || stream.set_write_timeout(Some(IO_TIMEOUT)).is_err()
    {
        return;
    }
    let mut request = String::new();
    let result = BufReader::new((&mut stream).take(128)).read_line(&mut request);
    let source = match request.trim_end().split_once(' ') {
        Some((given, source)) if result.is_ok() && given == key => match source {
            "foreground_shell" => "foreground_shell",
            "background_shell" => "background_shell",
            "verification_shell" => "verification_shell",
            _ => return,
        },
        _ => return,
    };
    let response = match super::github_cli::admit(source, false) {
        Ok(()) => "ok".into(),
        Err(reason) => reason,
    };
    let _ = writeln!(stream, "{response}");
}

pub fn launcher_exit_code() -> Option<i32> {
    // argv[0], rather than current_exe, preserves the launcher name on Unix.
    let argv0 = std::env::args_os().next()?;
    if !Path::new(&argv0).file_stem()?.eq_ignore_ascii_case("gh") {
        return None;
    }
    Some(match launch() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("GitHub CLI: {error}");
            75
        }
    })
}

fn launch() -> Result<i32, Box<dyn std::error::Error>> {
    let real = std::env::var_os(REAL).ok_or("missing real GitHub CLI")?;
    if !Path::new(&real).is_absolute() {
        return Err("GitHub CLI is not installed".into());
    }
    let address: SocketAddr = std::env::var(ADDRESS)?.parse()?;
    if address.ip() != Ipv4Addr::LOCALHOST {
        return Err("invalid local admission endpoint".into());
    }
    let mut stream = TcpStream::connect_timeout(&address, IO_TIMEOUT)?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    writeln!(stream, "{} {}", std::env::var(KEY)?, std::env::var(SOURCE)?)?;
    let mut response = String::new();
    BufReader::new(stream.take(256)).read_line(&mut response)?;
    if response.trim_end() != "ok" {
        return Err(if response.is_empty() { "admission unavailable" } else { response.trim_end() }.to_owned().into());
    }
    let mut command = std::process::Command::new(real).no_window();
    command.args(std::env::args_os().skip(1));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(command.exec().into())
    }
    #[cfg(windows)]
    Ok(command.status()?.code().unwrap_or(1))
}
