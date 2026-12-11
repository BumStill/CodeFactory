// SPDX-License-Identifier: Apache-2.0
//! Windows 信任模式：`bash` 工具在 Windows 上实际由 PowerShell 执行，
//! 信任判断必须按 PowerShell 语义读命令，而不是把它当成看不懂的 bash。
//!
//! 规格：docs/specs/feature-specs/windows-powershell-trust-judgement.md
//! - WPT-R1：常见 PowerShell 写法（`$env:` 常量赋值、变量接住命令输出、
//!   `if ($?) { … }`、`& "固定路径"`、反斜杠路径）翻成等价 POSIX 后照常判断。
//! - WPT-R2：任何无法静态确定的写法（脚本块、子表达式、`& $变量`、循环、
//!   改 Git/PATH 的环境变量）翻译失败，回到原有判断，绝不因此放行。
//! - WPT-R3：翻译只改变"怎么读"，敏感命令（Git 写、cargo clean）照样敏感。
//! - WPT-R4：`Remove-Item` 的 PowerShell 参数（`-Path`、`-LiteralPath`、
//!   `-ErrorAction`、`-Confirm:$false`、反斜杠路径）归一成工作区删除证明能读懂的形状；
//!   任何多余语法都不归一。
//!
//! 本文件逐字包含生产模块，与 `m180_readonly_still_prompts.rs` 同一做法。
#[path = "../src/util/no_window.rs"]
pub mod no_window;
mod util {
    pub use crate::no_window;
}
#[path = "../src/agent/trusted_git.rs"]
#[allow(dead_code)]
mod trusted_git;

use trusted_git::{powershell_remove_item_plain, powershell_to_posix, sensitive_in, ShellDialect};

const PS: ShellDialect = ShellDialect::PowerShell;

/// 现场高频、只读或只在本地构建的 PowerShell 写法：翻译后不应再算"敏感"。
const EVERYDAY_POWERSHELL: &[&str] = &[
    r#"$env:CARGO_TARGET_DIR = "C:\cf\target"; cargo test --lib"#,
    r#"$env:RUST_LOG="debug"; cargo run -- --help"#,
    r#"$files = Get-ChildItem src -Filter *.rs; Write-Output done"#,
    r#"cargo build; if ($?) { cargo test }"#,
    r#"cargo build; if (-not $?) { Write-Output failed }"#,
    r#"pnpm build; if ($?) { pnpm vitest run src/components }"#,
    r#"& "C:\Program Files\nodejs\npm.cmd" test"#,
    r#"$sha = git rev-parse HEAD; cargo test --lib"#,
    r#"Write-Host "a`tb""#,
    r#"git -C "C:\Users\synthetic\ws" status"#,
    r#"git status 2>&1 | Select-String modified"#,
    r#"cargo test > $null 2>&1"#,
    "cargo fmt --check\ncargo clippy",
];

/// 必须继续翻译失败（回到原判断）的写法：语义无法静态展开。
const UNTRANSLATABLE: &[&str] = &[
    r#"& $python -m pytest"#,
    r#"foreach ($f in Get-ChildItem *.md) { git add $f }"#,
    r#"Get-ChildItem | ForEach-Object { git reset --hard }"#,
    r#"Write-Output "$(git reset --hard)""#,
    r#"git commit -m (Get-Date)"#,
    r#"$env:GIT_DIR = "C:\elsewhere\.git"; git status"#,
    r#"$env:Path = "C:\evil;" + $env:Path; git status"#,
    r#"$env:X = $y; cargo test"#,
    r#"cargo build; if ($?) { cargo test } else { exit 1 }"#,
    r#"if (Test-Path x) { git clean -fdx }"#,
    r#"Invoke-Command -ScriptBlock { git push --force }"#,
    r#"@(1,2) | % { $_ }"#,
    "git status `\n  --short",
    r#"cargo build &"#,
    r#"Get-Content x.txt # trailing comment"#,
    // 变量的值在运行时才知道：不能当成字面量交给 POSIX 判断。
    r#"$out = git log -1 --format=%H; Write-Output $out"#,
    r#"git -C $dir commit -m synthetic"#,
    r#"git apply "$HOME/fixture.patch""#,
    r#"Remove-Item -Recurse -Force "$env:TEMP\x""#,
    // PowerShell 5.1 给原生程序拼命令行时，内嵌双引号和空字符串会改变参数切分。
    r#"git checkout 'main" --force "x'"#,
    r#"git commit -m ''"#,
    r#"git -C "C:\with space\" status"#,
    r#"git status --% --short"#,
];

/// 翻译后仍然敏感：读法变了，Git 写/清理的判断不变。
const STILL_SENSITIVE: &[&str] = &[
    r#"git add -A; if ($?) { git commit -m "fix: thing" }"#,
    r#"$env:RUST_LOG = "info"; git reset --hard HEAD~1"#,
    r#"cargo build; if (-not $?) { git checkout -- . }"#,
    r#"$sha = git rev-parse HEAD; git rebase origin/main"#,
    r#"& "C:\Program Files\Git\cmd\git.exe" push --force origin main"#,
    r#"cargo clean; if ($?) { cargo build }"#,
];

#[test]
fn wpt_r1_everyday_powershell_is_judged_not_refused() {
    for command in EVERYDAY_POWERSHELL {
        let translated = powershell_to_posix(command);
        assert!(translated.is_some(), "WPT-R1 should translate: {command}");
        assert!(
            !sensitive_in(PS, command),
            "WPT-R1 read-only/local shape must not be sensitive: {command} -> {translated:?}"
        );
    }
}

#[test]
fn wpt_r2_unprovable_powershell_stays_untranslated() {
    for command in UNTRANSLATABLE {
        assert_eq!(
            powershell_to_posix(command),
            None,
            "WPT-R2 must refuse to translate: {command}"
        );
    }
}

#[test]
fn wpt_r2_untranslated_powershell_never_becomes_less_sensitive_than_posix() {
    for command in UNTRANSLATABLE.iter().chain(STILL_SENSITIVE) {
        if trusted_git::sensitive_in(ShellDialect::Posix, command) {
            assert!(sensitive_in(PS, command), "WPT-R2 widened: {command}");
        }
    }
    // A dynamic command word and a script block that runs Git keep the gate.
    for command in [
        r#"& $python -m pytest"#,
        r#"Get-ChildItem | ForEach-Object { git reset --hard }"#,
        r#"Write-Output "$(git reset --hard)""#,
    ] {
        assert!(sensitive_in(PS, command), "WPT-R2: {command}");
    }
}

#[test]
fn wpt_r3_translation_keeps_git_writes_sensitive() {
    for command in STILL_SENSITIVE {
        assert!(
            powershell_to_posix(command).is_some(),
            "WPT-R3 fixture should be translatable: {command}"
        );
        assert!(sensitive_in(PS, command), "WPT-R3 must stay sensitive: {command}");
    }
}

#[test]
fn wpt_r1_translation_shapes_are_exact() {
    assert_eq!(
        powershell_to_posix(r#"cargo build; if ($?) { cargo test }"#).as_deref(),
        Some("cargo build && cargo test")
    );
    assert_eq!(
        powershell_to_posix(r#"cargo build; if (-not $?) { Write-Output failed }"#).as_deref(),
        Some("cargo build || Write-Output failed")
    );
    assert_eq!(
        powershell_to_posix(r#"$env:RUST_LOG = "debug"; cargo run"#).as_deref(),
        Some("RUST_LOG=debug; cargo run")
    );
    assert_eq!(
        powershell_to_posix(r#"$files = Get-ChildItem src; Write-Output done"#).as_deref(),
        Some("Get-ChildItem src; Write-Output done")
    );
    assert_eq!(
        powershell_to_posix(r#"$n = 3; cargo test"#).as_deref(),
        Some("cargo test")
    );
    assert_eq!(
        powershell_to_posix(r#"git -C "C:\Users\synthetic\ws" status"#).as_deref(),
        Some(r"git -C 'C:\Users\synthetic\ws' status")
    );
    assert_eq!(
        powershell_to_posix(r#"cargo test > $null 2>&1"#).as_deref(),
        Some("cargo test >/dev/null 2>&1")
    );
    assert_eq!(
        powershell_to_posix(r#"Write-Output 'it''s'"#).as_deref(),
        Some(r"Write-Output 'it'\''s'")
    );
}

#[test]
fn wpt_r1_translated_git_write_is_provable_in_a_registered_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(["-c", "user.name=synthetic", "-c", "user.email=synthetic@example.invalid"])
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    };
    git(&["init", "-q"]);
    git(&["commit", "-q", "--allow-empty", "-m", "init"]);
    std::fs::write(root.join("tracked.txt"), "synthetic\n").unwrap();
    let command = r#"git add tracked.txt; if ($?) { git commit -m "synthetic" }"#;
    let posix = powershell_to_posix(command).unwrap();
    assert!(
        trusted_git::registered_rewrite(&[root.clone()], &root, &posix),
        "WPT-R1: {posix}"
    );
}

#[test]
fn wpt_r4_remove_item_parameters_normalize_to_workspace_delete_shape() {
    for (command, expected) in [
        (
            r#"Remove-Item -Recurse -Force .\target\debug\incremental"#,
            "Remove-Item -Recurse -Force target/debug/incremental",
        ),
        (
            r#"Remove-Item -Recurse -Force -ErrorAction SilentlyContinue -Path "generated\out""#,
            "Remove-Item -Recurse -Force generated/out",
        ),
        (
            r#"Remove-Item -LiteralPath 'generated' -Recurse -Force -Confirm:$false"#,
            "Remove-Item -Recurse -Force generated",
        ),
        (r#"rm -r -fo generated"#, "Remove-Item -Recurse -Force generated"),
        (r#"Remove-Item -Force -ea 0 a.txt"#, "Remove-Item -Force a.txt"),
    ] {
        assert_eq!(
            powershell_remove_item_plain(command).as_deref(),
            Some(expected),
            "WPT-R4: {command}"
        );
    }
    for command in [
        r#"Remove-Item -Recurse -Force C:\Users\synthetic"#,
        r#"Remove-Item -Recurse -Force ..\other"#,
        r#"Remove-Item -Recurse -Force target\*"#,
        r#"Remove-Item -Recurse -Force a,b"#,
        r#"Remove-Item -Recurse -Force $dir"#,
        r#"Remove-Item -Recurse -Force "with space""#,
        r#"Remove-Item -Recurse -Force ~\x"#,
        r#"Remove-Item -Recurse -Force -Path generated -Exclude keep"#,
        r#"Remove-Item -Recurse -Force generated; git reset --hard"#,
        r#"Remove-Item -Recurse -Force generated -ErrorAction Inquire"#,
        r#"Get-ChildItem | Remove-Item -Recurse -Force"#,
        r#"Remove-Item -Recurse -Force"#,
    ] {
        assert_eq!(powershell_remove_item_plain(command), None, "WPT-R4 must refuse: {command}");
    }
}
