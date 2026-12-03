// SPDX-License-Identifier: Apache-2.0

#[cfg(unix)]
#[test]
fn m315_dynamic_shell_calls_share_the_live_admission_gate() {
    use std::{fs, os::unix::fs::PermissionsExt, process::Command};
    let dir = tempfile::tempdir().unwrap();
    let fake = dir.path().join("fake-gh");
    let calls = dir.path().join("calls");
    fs::write(&fake, "#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"$M315_CALLS\"\n").unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
    let broker = codefactory_lib::m315_test_shell_gate(
        std::path::Path::new(env!("CARGO_BIN_EXE_codefactory")), &fake,
    ).unwrap();
    let mut child = tokio::process::Command::new("/bin/sh");
    child.args(["-c", "set -e; cli=$(printf '%s%s' g h); for n in $(seq 1 121); do \"$cli\" \"$n\"; done"])
        .env("M315_CALLS", &calls);
    broker.configure(&mut child, "foreground_shell").unwrap();
    let result = Command::from(child.into_std()).output().unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("background budget exhausted"), "status={:?}, stderr={}, executed={:?}", result.status, String::from_utf8_lossy(&result.stderr), fs::read_to_string(&calls).map(|text| text.lines().count()));
    assert_eq!(fs::read_to_string(calls).unwrap().lines().count(), 120);
}
