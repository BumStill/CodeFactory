// SPDX-License-Identifier: Apache-2.0
//! Run the M326 production-source guard as part of the Rust CI suite.

#[test]
fn production_has_no_scheduled_wake_entry() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let output = std::process::Command::new("node")
        .args(["--test", "scripts/no-scheduled-wakeups.test.mjs"])
        .current_dir(root)
        .output()
        .expect("Node is required for the desktop source guard");
    assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
}
