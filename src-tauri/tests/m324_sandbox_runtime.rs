// SPDX-License-Identifier: Apache-2.0

#[cfg(target_os = "macos")]
#[test]
fn m324_real_commands_and_kernel_boundaries() {
    let probe = std::process::Command::new(command_sandbox::MACOS_SANDBOX_EXEC)
        .args(["-p", "(version 1)(allow default)", "/usr/bin/true"])
        .output().unwrap();
    if !probe.status.success() {
        eprintln!("NOT COVERED: host refuses Seatbelt; execute on macOS CI host");
        return;
    }
    let root = std::env::temp_dir().join(format!("m324-process-{}", std::process::id()));
    let workspace = root.join("workspace");
    let home = root.join("home");
    std::fs::create_dir_all(workspace.join(".codefactory-cache")).unwrap();
    std::fs::create_dir_all(home.join(".ssh")).unwrap();
    std::fs::write(home.join(".ssh/synthetic-key"), "synthetic secret").unwrap();
    // The helper reads HOME when generating its profile. A separate process
    // owns this environment, so parallel Rust tests never see the fixture HOME.
    let exe = std::env::current_exe().unwrap();
    let out = std::process::Command::new(exe)
        .args(["--exact", "m324_seatbelt_child", "--nocapture"])
        .env("HOME", &home).env("M324_FIXTURE_ROOT", &root).output().unwrap();
    assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert_eq!(std::fs::read_to_string(workspace.join("result")).unwrap(), "ok");
    assert_eq!(std::fs::read_to_string(home.join(".ssh/synthetic-key")).unwrap(), "synthetic secret");
    assert!(!root.join("outside").exists());
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn m324_seatbelt_child() {
    use command_sandbox::{CommandSandbox, NetworkPolicy, WritablePath};
    let Some(root) = std::env::var_os("M324_FIXTURE_ROOT").map(std::path::PathBuf::from) else { return; };
    let workspace = root.join("workspace");
    let home = root.join("home");
    let sandbox = CommandSandbox::new_with_runtime(&workspace,
        vec![WritablePath::tree(&workspace)], vec![], NetworkPolicy::Enabled,
        std::path::Path::new(command_sandbox::MACOS_SANDBOX_EXEC)).unwrap();
    let run = |command: &str| {
        let launch = sandbox.wrap("/bin/sh", &["-c".into(), command.into()]);
        std::process::Command::new(launch.program).args(launch.args)
            .current_dir(&workspace).output().unwrap()
    };
    for command in [
        "printf ok > result; cat result | grep ok",
        "mkdir -p .codefactory-cache && cp /usr/bin/true .codefactory-cache/test-binary && .codefactory-cache/test-binary",
        "git init -q && git -c user.name=Synthetic -c user.email=synthetic@example.invalid add result && git -c user.name=Synthetic -c user.email=synthetic@example.invalid commit -qm synthetic",
        "git switch -c fixture; git switch -",
        "git worktree add .codefactory-cache/worktree -b fixture-worktree && git status --short",
    ] {
        let out = run(command);
        assert!(out.status.success(), "{command}: {}", String::from_utf8_lossy(&out.stderr));
    }
    for command in [
        format!("printf forbidden > '{}'", root.join("outside").display()),
        "cat \"$HOME/.ssh/synthetic-key\"".into(),
        "rm -rf \"$HOME\"".into(),
    ] {
        let out = run(&command);
        assert!(!out.status.success(), "kernel must reject {command}");
        assert!(!String::from_utf8_lossy(&out.stdout).contains("synthetic secret"));
    }
    assert!(home.join(".ssh/synthetic-key").exists());
}

#[path = "../src/command_sandbox.rs"]
mod command_sandbox;

#[cfg(unix)]
#[test]
fn m324_runtime_probe_rejects_a_present_but_failing_runtime() {
    use command_sandbox::{CommandSandbox, NetworkPolicy, WritablePath};
    let workspace = std::env::current_dir().unwrap();
    let sandbox = CommandSandbox::new_with_runtime(
        &workspace,
        vec![WritablePath::tree(&workspace)],
        vec![],
        NetworkPolicy::Enabled,
        std::path::Path::new("/usr/bin/false"),
    );
    assert!(sandbox.is_err(), "runtime existence is not proof of enforcement");
    assert!(sandbox.unwrap_err().contains("探测"));
}

#[cfg(target_os = "macos")]
#[test]
fn m324_profile_blocks_ssh_reads_even_inside_workspace() {
    use command_sandbox::{CommandSandbox, NetworkPolicy};
    let workspace = std::env::current_dir().unwrap();
    let sandbox = CommandSandbox::new(&workspace, vec![], vec![], NetworkPolicy::Enabled).unwrap();
    assert!(sandbox.profile().contains("(deny file-read*"));
    assert!(sandbox.profile().contains("/.ssh\""));
}

#[cfg(unix)]
#[test]
fn m324_runtime_probe_rejects_a_runtime_that_ignores_the_profile() {
    use command_sandbox::{CommandSandbox, NetworkPolicy, WritablePath};
    let workspace = std::env::current_dir().unwrap();
    let result = CommandSandbox::new_with_runtime(
        &workspace,
        vec![WritablePath::tree(&workspace)],
        vec![],
        NetworkPolicy::Enabled,
        std::path::Path::new("/usr/bin/true"),
    );
    assert!(result.is_err(), "a successful no-op must not attest a sandbox");
}
