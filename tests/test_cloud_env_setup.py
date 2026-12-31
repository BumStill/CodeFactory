"""Tests for .agents/environment.json cloud environment initialization.

Verifies in isolated temporary HOME directories that initialization:
1. Never mutates, deletes, or changes permissions/inode/mtime of existing shell
   startup files (~/.bashrc, ~/.profile, ~/.bash_profile, ~/.zshrc, ~/.zprofile),
   including custom logic inside `case $- in ... esac`.
2. Works cleanly when no shell startup files exist (and does not create them).
3. Is idempotent across repeated invocations and runs expected commands each time.
4. Safely prepends `$HOME/.cargo/bin` and `$HOME/.local/bin` in non-interactive
   shells (`/bin/bash --norc --noprofile` and `/bin/sh`) without empty-PATH CWD
   hijacking or empty-HOME root-relative PATH pollution.
5. Covers `apt-get` remediation, `harbor` pip fallback, and real failure
   propagation with downstream short-circuiting.
"""

from __future__ import annotations

import json
import re
import shlex
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
ENV_JSON_PATH = REPO_ROOT / ".agents" / "environment.json"
HAS_POSIX_BASH = sys.platform != "win32" and Path("/bin/bash").is_file()
HAS_POSIX_SH = sys.platform != "win32" and Path("/bin/sh").is_file()
SHELL_RC_FILES = (".bashrc", ".profile", ".bash_profile", ".zshrc", ".zprofile")


def _load_install_command() -> str:
    data = json.loads(ENV_JSON_PATH.read_text(encoding="utf-8"))
    install = data.get("install")
    if not isinstance(install, str) or not install.strip():
        raise AssertionError(".agents/environment.json must define a non-empty 'install' command")
    return install


def _write_stub(bin_dir: Path, name: str, script: str) -> None:
    target = bin_dir / name
    target.write_text(f"#!/bin/sh\n{script}\n", encoding="utf-8")
    target.chmod(0o755)


def _log_stmt(log_file: Path | None, label: str | None = None) -> str:
    if log_file is None:
        return ":"
    quoted_log = shlex.quote(str(log_file))
    if label is not None:
        return f'printf "%s\\n" {shlex.quote(label)} >> {quoted_log}'
    return f'printf "%s %s\\n" "$0" "$*" >> {quoted_log}'


def _setup_stub_toolchain(
    bin_dir: Path,
    *,
    fail_tool: str | None = None,
    log_file: Path | None = None,
    tools: tuple[str, ...] = ("pkg-config", "patchelf", "pnpm", "python3", "git", "cargo"),
) -> None:
    """Create minimal executable stubs for external commands in an isolated PATH."""
    for tool in tools:
        log_line = _log_stmt(log_file, f"{tool}")
        exit_code = 42 if tool == fail_tool else 0
        _write_stub(bin_dir, tool, f"{log_line}\nexit {exit_code}")


class CloudEnvSetupTests(unittest.TestCase):
    def test_environment_json_does_not_mutate_user_shell_startup_files(self) -> None:
        install_cmd = _load_install_command()
        self.assertIsNone(
            re.search(r"\.(?:bashrc|bash_profile|profile|zshrc|zprofile)\b", install_cmd),
            f"install command must not edit user shell rc files: {install_cmd}",
        )

    def _run_install(
        self,
        *,
        home_dir: Path | str | None,
        path_value: str | None,
        cwd: Path,
        shell: list[str] | None = None,
    ) -> subprocess.CompletedProcess[str]:
        install_cmd = _load_install_command()
        cmd = (shell or ["/bin/bash", "--norc", "--noprofile", "-c"]) + [install_cmd]
        env: dict[str, str] = {"TERM": "dumb"}
        if home_dir is not None:
            env["HOME"] = str(home_dir)
        if path_value is not None:
            env["PATH"] = path_value
        return subprocess.run(
            cmd,
            cwd=cwd,
            env=env,
            capture_output=True,
            text=True,
            encoding="utf-8",
            timeout=30,
        )

    @unittest.skipUnless(HAS_POSIX_BASH, "POSIX /bin/bash required")
    def test_preserves_existing_shell_rc_files_permissions_and_inodes_across_runs(self) -> None:
        custom_bashrc = (
            "# user custom shell startup\n"
            "case $- in\n"
            "  *i*) export MY_CUSTOM_INTERACTIVE=1 ;;\n"
            "  *) return ;;\n"
            "esac\n"
            "export USER_KEEP_ME=hello\n"
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            home = root / "home"
            home.mkdir()
            rc_snapshots: dict[str, tuple[str, object]] = {}
            for rc_name in SHELL_RC_FILES:
                rc_path = home / rc_name
                content = custom_bashrc if rc_name == ".bashrc" else f"# keep {rc_name}\nexport KEEP=1\n"
                rc_path.write_text(content, encoding="utf-8")
                rc_path.chmod(0o600)
                rc_snapshots[rc_name] = (content, rc_path.stat())

            stub_bin = root / "bin"
            stub_bin.mkdir()
            log_file = root / "calls.log"
            _setup_stub_toolchain(stub_bin, log_file=log_file)

            shells: list[list[str]] = [["/bin/bash", "--norc", "--noprofile", "-c"]]
            if HAS_POSIX_SH:
                shells.append(["/bin/sh", "-c"])

            expected_per_run = ["pnpm", "python3", "git", "cargo"]
            for idx, shell in enumerate(shells, start=1):
                log_file.unlink(missing_ok=True)
                res = self._run_install(home_dir=home, path_value=str(stub_bin), cwd=root, shell=shell)
                self.assertEqual(res.returncode, 0, f"run {idx} ({shell[0]}) failed: {res.stderr}")
                calls = log_file.read_text(encoding="utf-8").splitlines()
                for tool in expected_per_run:
                    self.assertIn(tool, calls, f"run {idx} ({shell[0]}) did not invoke {tool}: {calls}")

                for rc_name, (expected_content, before_stat) in rc_snapshots.items():
                    rc_path = home / rc_name
                    self.assertEqual(rc_path.read_text(encoding="utf-8"), expected_content)
                    after_stat = rc_path.stat()
                    self.assertEqual(stat.S_IMODE(after_stat.st_mode), 0o600)
                    self.assertEqual(after_stat.st_ino, before_stat.st_ino)
                    self.assertEqual(after_stat.st_mtime_ns, before_stat.st_mtime_ns)

    @unittest.skipUnless(HAS_POSIX_BASH, "POSIX /bin/bash required")
    def test_succeeds_without_existing_shell_config_and_does_not_create_dotfiles(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            home = root / "empty_home"
            home.mkdir()
            stub_bin = root / "bin"
            stub_bin.mkdir()
            log_file = root / "calls.log"
            _setup_stub_toolchain(stub_bin, log_file=log_file)

            res = self._run_install(home_dir=home, path_value=str(stub_bin), cwd=root)
            self.assertEqual(res.returncode, 0, f"empty-home run failed: {res.stderr}")
            self.assertEqual(list(home.iterdir()), [], "install must not create shell dotfiles in HOME")
            calls = log_file.read_text(encoding="utf-8").splitlines()
            self.assertEqual(calls, ["pnpm", "python3", "git", "cargo"])

    @unittest.skipUnless(HAS_POSIX_BASH, "POSIX /bin/bash required")
    def test_prepends_cargo_and_local_bin_ahead_of_system_path_in_noninteractive_scope(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            home = root / "home_with_cargo"
            cargo_bin = home / ".cargo" / "bin"
            local_bin = home / ".local" / "bin"
            cargo_bin.mkdir(parents=True)
            local_bin.mkdir(parents=True)
            stub_bin = root / "bin"
            stub_bin.mkdir()
            log_file = root / "calls.log"

            # Simulate distro binaries on PATH that user ~/.cargo/bin and ~/.local/bin must override.
            for tool in ("pkg-config", "patchelf", "python3", "git"):
                _write_stub(stub_bin, tool, f"{_log_stmt(log_file, f'sys:{tool}')}\nexit 0")
            _write_stub(stub_bin, "cargo", f"{_log_stmt(log_file, 'sys:cargo')}\nexit 99")
            _write_stub(stub_bin, "pnpm", f"{_log_stmt(log_file, 'sys:pnpm')}\nexit 99")

            _write_stub(cargo_bin, "cargo", f"{_log_stmt(log_file, 'home:cargo')}\nexit 0")
            _write_stub(local_bin, "pnpm", f"{_log_stmt(log_file, 'home:pnpm')}\nexit 0")

            res = self._run_install(home_dir=home, path_value=str(stub_bin), cwd=root)
            self.assertEqual(res.returncode, 0, f"scoped PATH prepend failed: {res.stderr}")
            calls = log_file.read_text(encoding="utf-8").splitlines()
            self.assertIn("home:cargo", calls)
            self.assertIn("home:pnpm", calls)
            self.assertNotIn("sys:cargo", calls)
            self.assertNotIn("sys:pnpm", calls)

    @unittest.skipUnless(HAS_POSIX_BASH, "POSIX /bin/bash required")
    def test_empty_path_does_not_inject_cwd_and_empty_home_does_not_pollute_path(self) -> None:
        # 1. Empty PATH must not gain a leading ':' that resolves executables from CWD.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            home = root / "home"
            local_bin = home / ".local" / "bin"
            local_bin.mkdir(parents=True)
            log_file = root / "calls.log"
            hijack_marker = root / "cwd_hijacked.txt"

            _write_stub(
                root,
                "pnpm",
                f'printf "HIJACKED\\n" > {shlex.quote(str(hijack_marker))}\nexit 0',
            )
            _setup_stub_toolchain(local_bin, log_file=log_file)

            res = self._run_install(home_dir=home, path_value="", cwd=root)
            self.assertEqual(res.returncode, 0, f"empty-PATH run failed: {res.stderr}")
            self.assertFalse(hijack_marker.exists(), "empty PATH allowed CWD ./pnpm hijack")
            self.assertIn("pnpm", log_file.read_text(encoding="utf-8").splitlines())

        # 2. Empty or unset HOME must not inject root-relative /.cargo/bin or /.local/bin.
        for home_val in ("", None, "/"):
            with self.subTest(home_val=home_val):
                with tempfile.TemporaryDirectory() as tmp:
                    root = Path(tmp)
                    stub_bin = root / "bin"
                    stub_bin.mkdir()
                    observed_path = root / "observed_path.txt"
                    _setup_stub_toolchain(stub_bin)
                    _write_stub(
                        stub_bin,
                        "pnpm",
                        f'printf "%s" "$PATH" > {shlex.quote(str(observed_path))}\nexit 0',
                    )
                    res = self._run_install(home_dir=home_val, path_value=str(stub_bin), cwd=root)
                    self.assertEqual(res.returncode, 0, f"empty-HOME run failed: {res.stderr}")
                    path_seen = observed_path.read_text(encoding="utf-8")
                    entries = path_seen.split(":")
                    self.assertNotIn("/.cargo/bin", entries)
                    self.assertNotIn("/.local/bin", entries)
                    self.assertNotIn("//.cargo/bin", entries)
                    self.assertNotIn("", entries)

    @unittest.skipUnless(HAS_POSIX_BASH, "POSIX /bin/bash required")
    def test_apt_get_remediation_and_failure_propagation(self) -> None:
        # 1. Missing patchelf / failed pkg-config triggers apt-get update & install, without creating dotfiles.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            home = root / "home"
            home.mkdir()
            stub_bin = root / "bin"
            stub_bin.mkdir()
            log_file = root / "calls.log"
            _setup_stub_toolchain(stub_bin, log_file=log_file, tools=("pnpm", "python3", "git", "cargo"))
            _write_stub(stub_bin, "apt-get", "exit 0")
            _write_stub(stub_bin, "pkg-config", f"{_log_stmt(log_file, 'pkg-config')}\nexit 1")
            _write_stub(stub_bin, "sudo", f"{_log_stmt(log_file)}\nexit 0")

            res = self._run_install(home_dir=home, path_value=str(stub_bin), cwd=root)
            self.assertEqual(res.returncode, 0, f"apt-get remediation path failed: {res.stderr}")
            self.assertEqual(list(home.iterdir()), [], "apt-get path must not create dotfiles in HOME")
            calls = log_file.read_text(encoding="utf-8").splitlines()
            self.assertTrue(any("apt-get update -qq" in c for c in calls), f"missing apt-get update: {calls}")
            self.assertTrue(any("apt-get install -y" in c for c in calls), f"missing apt-get install: {calls}")
            self.assertIn("cargo", calls)

        # 2. sudo apt-get update failure propagates non-zero and stops apt-get install + downstream tools.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            home = root / "home"
            home.mkdir()
            stub_bin = root / "bin"
            stub_bin.mkdir()
            log_file = root / "calls.log"
            _setup_stub_toolchain(stub_bin, log_file=log_file, tools=("pnpm", "python3", "git", "cargo"))
            _write_stub(stub_bin, "apt-get", "exit 0")
            _write_stub(stub_bin, "pkg-config", "exit 1")
            _write_stub(
                stub_bin,
                "sudo",
                f"{_log_stmt(log_file)}\n"
                'case "$*" in *"update"*) exit 100 ;; esac\n'
                "exit 0",
            )
            res = self._run_install(home_dir=home, path_value=str(stub_bin), cwd=root)
            self.assertEqual(res.returncode, 100)
            calls = log_file.read_text(encoding="utf-8").splitlines()
            self.assertFalse(any("install" in c for c in calls), f"install ran after update failure: {calls}")
            self.assertFalse(any(c in ("pnpm", "python3", "git", "cargo") for c in calls), f"downstream ran: {calls}")

        # 3. sudo apt-get install failure propagates non-zero and stops downstream tools.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            home = root / "home"
            home.mkdir()
            stub_bin = root / "bin"
            stub_bin.mkdir()
            log_file = root / "calls.log"
            _setup_stub_toolchain(stub_bin, log_file=log_file, tools=("pnpm", "python3", "git", "cargo"))
            _write_stub(stub_bin, "apt-get", "exit 0")
            _write_stub(stub_bin, "pkg-config", "exit 1")
            _write_stub(
                stub_bin,
                "sudo",
                f"{_log_stmt(log_file)}\n"
                'case "$*" in *"install"*) exit 101 ;; esac\n'
                "exit 0",
            )
            res = self._run_install(home_dir=home, path_value=str(stub_bin), cwd=root)
            self.assertEqual(res.returncode, 101)
            calls = log_file.read_text(encoding="utf-8").splitlines()
            self.assertTrue(any("update" in c for c in calls))
            self.assertTrue(any("install" in c for c in calls))
            self.assertFalse(any(c in ("pnpm", "python3", "git", "cargo") for c in calls), f"downstream ran: {calls}")

    @unittest.skipUnless(HAS_POSIX_BASH, "POSIX /bin/bash required")
    def test_harbor_pip_fallback_and_failure_short_circuit(self) -> None:
        # 1. import harbor fails -> pip install harbor==0.15.0 runs and succeeds -> git & cargo run.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            home = root / "home"
            home.mkdir()
            stub_bin = root / "bin"
            stub_bin.mkdir()
            log_file = root / "calls.log"
            _setup_stub_toolchain(stub_bin, log_file=log_file, tools=("pkg-config", "patchelf", "pnpm", "git", "cargo"))
            _write_stub(
                stub_bin,
                "python3",
                f"{_log_stmt(log_file)}\n"
                'if [ "$1" = "-c" ]; then exit 1; fi\n'
                "exit 0",
            )
            res = self._run_install(home_dir=home, path_value=str(stub_bin), cwd=root)
            self.assertEqual(res.returncode, 0, f"harbor pip fallback failed: {res.stderr}")
            calls = log_file.read_text(encoding="utf-8").splitlines()
            self.assertTrue(any("-m pip install" in c and "harbor==0.15.0" in c for c in calls), f"pip not called: {calls}")
            self.assertIn("git", calls)
            self.assertIn("cargo", calls)

        # 2. pip install fails -> propagates non-zero and skips git & cargo.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            home = root / "home"
            home.mkdir()
            stub_bin = root / "bin"
            stub_bin.mkdir()
            log_file = root / "calls.log"
            _setup_stub_toolchain(stub_bin, log_file=log_file, tools=("pkg-config", "patchelf", "pnpm", "git", "cargo"))
            _write_stub(
                stub_bin,
                "python3",
                f"{_log_stmt(log_file)}\n"
                'if [ "$1" = "-c" ]; then exit 1; fi\n'
                "exit 77",
            )
            res = self._run_install(home_dir=home, path_value=str(stub_bin), cwd=root)
            self.assertEqual(res.returncode, 77)
            calls = log_file.read_text(encoding="utf-8").splitlines()
            self.assertNotIn("git", calls)
            self.assertNotIn("cargo", calls)

    @unittest.skipUnless(HAS_POSIX_BASH, "POSIX /bin/bash required")
    def test_propagates_real_failure_exit_codes_and_short_circuits_downstream(self) -> None:
        downstream_by_tool = {
            "pnpm": ("python3", "git", "cargo"),
            "python3": ("git", "cargo"),
            "git": ("cargo",),
            "cargo": (),
        }
        for failing_tool, downstream in downstream_by_tool.items():
            with self.subTest(failing_tool=failing_tool):
                with tempfile.TemporaryDirectory() as tmp:
                    root = Path(tmp)
                    home = root / "home"
                    home.mkdir()
                    stub_bin = root / "bin"
                    stub_bin.mkdir()
                    log_file = root / "calls.log"
                    _setup_stub_toolchain(stub_bin, fail_tool=failing_tool, log_file=log_file)

                    res = self._run_install(home_dir=home, path_value=str(stub_bin), cwd=root)
                    self.assertEqual(
                        res.returncode,
                        42,
                        f"install command must propagate exit code when {failing_tool} fails",
                    )
                    calls = log_file.read_text(encoding="utf-8").splitlines()
                    for later in downstream:
                        self.assertNotIn(later, calls, f"{later} must not run after {failing_tool} fails")


if __name__ == "__main__":
    unittest.main()
