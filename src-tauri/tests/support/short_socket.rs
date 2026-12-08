// SPDX-License-Identifier: Apache-2.0
use std::os::unix::net::SocketAddr;
use std::path::PathBuf;

/// Keep real Unix socket fixtures below sun_path's byte limit, even when the
/// checkout and TMPDIR are long. Keep the directory private and scoped to the
/// test via TempDir rather than sharing a predictable socket path.
pub fn short_socket_dir() -> tempfile::TempDir {
    let mut roots = vec![std::env::temp_dir()];
    #[cfg(target_os = "macos")]
    {
        // The sandbox can allow the per-user system temp directory while
        // denying writes to /tmp. getconf finds it independently of TMPDIR.
        use std::os::unix::ffi::OsStringExt;
        if let Ok(output) = std::process::Command::new("/usr/bin/getconf")
            .arg("DARWIN_USER_TEMP_DIR")
            .output()
        {
            if output.status.success() {
                let bytes = output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout);
                if !bytes.is_empty() {
                    roots.push(PathBuf::from(std::ffi::OsString::from_vec(bytes.to_vec())));
                }
            }
        }
    }
    roots.push(PathBuf::from("/tmp"));

    let mut failures = Vec::new();
    for root in roots {
        // Only hand absolute paths to the server/client, and budget for the
        // longest socket basename used by the fixtures.
        if !root.is_absolute()
            || SocketAddr::from_pathname(root.join("cf-00000000/dispatch.sock")).is_err()
        {
            failures.push(format!("{}: not an absolute, short socket root", root.display()));
            continue;
        }
        match tempfile::Builder::new()
            .prefix("cf-")
            .rand_bytes(8)
            .tempdir_in(&root)
        {
            Ok(dir) => return dir,
            Err(err) => failures.push(format!("{}: {err}", root.display())),
        }
    }
    panic!("no writable short Unix socket fixture directory: {}", failures.join("; "));
}
