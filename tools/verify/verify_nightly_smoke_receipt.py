#!/usr/bin/env python3
"""Fail-closed build-identity verification for nightly smoke receipts.

Binds four links of the verification chain so nightly smoke receipts can never
silently pass with `"build_git_sha": "unknown"` or a stale/mismatched binary:
1. Trusted expected SHA (`--expected-sha`, exact lowercase 40-hex commit SHA).
2. Checked-out repository `HEAD` (`git rev-parse --verify HEAD^{commit}` and
   clean tracked files).
3. Compile-time environment variable (`--build-env CODEFACTORY_BUILD_GIT_SHA`).
4. Emitted receipt JSON `build_git_sha` field (missing, `"unknown"`, malformed,
   duplicate-key, symlinked, or mismatched commit SHAs are all rejected).
"""
from __future__ import annotations

import argparse
import errno
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys

SHA_RE = re.compile(r"\A[0-9a-f]{40}\Z")
ENV_NAME_RE = re.compile(r"\A[A-Za-z_][A-Za-z0-9_]*\Z")
GIT_TIMEOUT_SECONDS = 20
SCRUBBED_GIT_ENV_VARS = frozenset({
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
})


def _is_valid_sha(value: object) -> bool:
    return type(value) is str and bool(SHA_RE.fullmatch(value))


def _fail(reason: str, *, detail: str | None = None, **extra: object) -> tuple[int, dict[str, object]]:
    payload: dict[str, object] = {"ok": False, "reason": reason}
    if detail:
        payload["detail"] = detail
    for key, val in extra.items():
        if val is not None:
            payload[key] = val
    return 1, payload


def _git_output(repo: Path, *args: str) -> tuple[bool, str]:
    clean_env = {k: v for k, v in os.environ.items() if k not in SCRUBBED_GIT_ENV_VARS}
    try:
        proc = subprocess.run(
            ["git", *args],
            cwd=repo,
            env=clean_env,
            text=True,
            encoding="utf-8",
            errors="replace",
            capture_output=True,
            timeout=GIT_TIMEOUT_SECONDS,
        )
    except (OSError, subprocess.TimeoutExpired) as exc:
        return False, str(exc)
    if proc.returncode != 0:
        return False, (proc.stderr or proc.stdout or f"git exited {proc.returncode}").strip()
    return True, proc.stdout


def _check_build_env(expected_sha: str, build_env: str | None) -> tuple[int, dict[str, object]] | None:
    if build_env is None:
        return None
    if not ENV_NAME_RE.fullmatch(build_env):
        return _fail("invalid_build_env_name", detail=repr(build_env))
    actual_env = os.environ.get(build_env)
    if not _is_valid_sha(actual_env) or actual_env != expected_sha:
        return _fail(
            "build_env_missing_or_mismatch",
            detail=f"env {build_env} did not match expected commit SHA",
            build_env=build_env,
            expected_sha=expected_sha,
            actual_build_env=actual_env if isinstance(actual_env, str) else None,
        )
    return None


def verify_checkout(
    repo_raw: str,
    expected_sha: str,
    *,
    build_env: str | None = None,
) -> tuple[int, dict[str, object]]:
    if not _is_valid_sha(expected_sha):
        return _fail(
            "invalid_expected_sha",
            detail="expected SHA must be an exact lowercase 40-character commit SHA",
        )
    if not isinstance(repo_raw, str) or not repo_raw.strip():
        return _fail("repo_not_found", detail="repository path must not be empty")

    repo_path = Path(repo_raw)
    if repo_path.is_symlink():
        return _fail("repo_symlink_rejected", detail=f"repository path must not be a symlink: {repo_raw}")
    if not repo_path.exists() or not repo_path.is_dir():
        return _fail("repo_not_found", detail=f"repository path is not a directory: {repo_raw}")
    resolved_repo = repo_path.resolve()

    ok_top, top_raw = _git_output(resolved_repo, "rev-parse", "--show-toplevel")
    if not ok_top:
        return _fail("git_toplevel_unavailable", detail=top_raw)
    if os.path.normcase(str(Path(top_raw.strip()).resolve())) != os.path.normcase(str(resolved_repo)):
        return _fail(
            "repo_not_git_toplevel",
            detail=f"--repo must point to the repository root (got {resolved_repo})",
        )

    ok_head, head_raw = _git_output(resolved_repo, "rev-parse", "--verify", "HEAD^{commit}")
    if not ok_head:
        return _fail("git_head_unavailable", detail=head_raw)
    checkout_head = head_raw.strip()
    if not _is_valid_sha(checkout_head) or checkout_head != expected_sha:
        return _fail(
            "checkout_head_mismatch",
            detail=f"checkout HEAD {checkout_head!r} != expected {expected_sha!r}",
            expected_sha=expected_sha,
            checkout_head_sha=checkout_head,
        )

    ok_status, status_raw = _git_output(resolved_repo, "status", "--porcelain", "--untracked-files=no")
    if not ok_status:
        return _fail("git_status_unavailable", detail=status_raw)
    if status_raw.strip():
        return _fail(
            "checkout_dirty_tracked_files",
            detail="checked-out repository has modified tracked files",
            expected_sha=expected_sha,
            checkout_head_sha=checkout_head,
        )

    env_err = _check_build_env(expected_sha, build_env)
    if env_err is not None:
        return env_err

    return 0, {
        "ok": True,
        "expected_sha": expected_sha,
        "checkout_head_sha": checkout_head,
        "build_env": build_env,
    }


def _strict_object_pairs_hook(pairs: list[tuple[str, object]]) -> dict[str, object]:
    obj: dict[str, object] = {}
    for key, value in pairs:
        if key in obj:
            raise ValueError(f"duplicate JSON key: {key}")
        obj[key] = value
    return obj


def _reject_json_constant(token: str) -> object:
    raise ValueError(f"unsupported JSON constant: {token}")


def _read_regular_receipt(receipt_raw: str, *, entry: str | None) -> tuple[str | None, tuple[int, dict[str, object]] | None]:
    if not isinstance(receipt_raw, str) or not receipt_raw.strip():
        return None, _fail("receipt_missing", detail="receipt path must not be empty", entry=entry)

    receipt_path = Path(receipt_raw)
    if receipt_path.is_symlink():
        return None, _fail("receipt_symlink_rejected", detail=f"receipt must not be a symlink: {receipt_raw}", entry=entry)
    if not receipt_path.exists():
        return None, _fail("receipt_missing", detail=f"receipt file not found: {receipt_raw}", entry=entry)
    if not receipt_path.is_file():
        return None, _fail("receipt_unreadable", detail=f"receipt path is not a regular file: {receipt_raw}", entry=entry)

    if hasattr(os, "O_NOFOLLOW"):
        try:
            fd = os.open(receipt_path, os.O_RDONLY | os.O_NOFOLLOW)
        except OSError as exc:
            if exc.errno in (errno.ELOOP, errno.EMLINK):
                return None, _fail("receipt_symlink_rejected", detail=f"receipt must not be a symlink: {receipt_raw}", entry=entry)
            if exc.errno == errno.ENOENT:
                return None, _fail("receipt_missing", detail=f"receipt file not found: {receipt_raw}", entry=entry)
            return None, _fail("receipt_unreadable", detail=str(exc), entry=entry)
        try:
            st = os.fstat(fd)
            if not stat.S_ISREG(st.st_mode):
                return None, _fail("receipt_unreadable", detail=f"receipt path is not a regular file: {receipt_raw}", entry=entry)
            with os.fdopen(fd, "r", encoding="utf-8") as fh:
                fd = -1
                return fh.read(), None
        except (OSError, UnicodeDecodeError) as exc:
            return None, _fail("receipt_unreadable", detail=str(exc), entry=entry)
        finally:
            if fd >= 0:
                os.close(fd)

    try:
        return receipt_path.read_text(encoding="utf-8"), None
    except (OSError, UnicodeDecodeError) as exc:
        return None, _fail("receipt_unreadable", detail=str(exc), entry=entry)


def verify_receipt(
    receipt_raw: str,
    expected_sha: str,
    *,
    repo_raw: str | None = None,
    build_env: str | None = None,
    entry: str | None = None,
) -> tuple[int, dict[str, object]]:
    if not _is_valid_sha(expected_sha):
        return _fail(
            "invalid_expected_sha",
            detail="expected SHA must be an exact lowercase 40-character commit SHA",
            entry=entry,
        )

    checkout_head_sha: str | None = None
    if repo_raw is not None:
        code, checkout_res = verify_checkout(repo_raw, expected_sha, build_env=build_env)
        if code != 0:
            if entry is not None:
                checkout_res["entry"] = entry
            return code, checkout_res
        checkout_head_sha = str(checkout_res["checkout_head_sha"])
    else:
        env_err = _check_build_env(expected_sha, build_env)
        if env_err is not None:
            if entry is not None:
                env_err[1]["entry"] = entry
            return env_err

    raw_text, read_err = _read_regular_receipt(receipt_raw, entry=entry)
    if read_err is not None:
        return read_err
    assert raw_text is not None
    if not raw_text.strip():
        return _fail("receipt_empty", detail="receipt file is empty", entry=entry)

    try:
        parsed = json.loads(
            raw_text,
            object_pairs_hook=_strict_object_pairs_hook,
            parse_constant=_reject_json_constant,
        )
    except ValueError as exc:
        return _fail("receipt_invalid_json", detail=str(exc), entry=entry)

    if not isinstance(parsed, dict):
        return _fail("receipt_not_object", detail="receipt JSON root must be an object", entry=entry)

    if "build_git_sha" not in parsed:
        return _fail(
            "receipt_build_sha_missing",
            detail="receipt JSON is missing required field 'build_git_sha'",
            entry=entry,
            expected_sha=expected_sha,
        )

    actual_sha = parsed["build_git_sha"]
    if type(actual_sha) is str and actual_sha.strip().lower() == "unknown":
        return _fail(
            "receipt_build_sha_unknown",
            detail="receipt reported build_git_sha='unknown'; binary was not stamped with trusted commit SHA",
            entry=entry,
            expected_sha=expected_sha,
            receipt_build_git_sha=actual_sha,
        )
    if not _is_valid_sha(actual_sha):
        return _fail(
            "receipt_build_sha_invalid",
            detail="receipt build_git_sha must be an exact lowercase 40-character commit SHA",
            entry=entry,
            expected_sha=expected_sha,
            receipt_build_git_sha=actual_sha if isinstance(actual_sha, str) else None,
        )
    if actual_sha != expected_sha:
        return _fail(
            "receipt_build_sha_mismatch",
            detail=f"receipt build_git_sha {actual_sha!r} != expected {expected_sha!r}",
            entry=entry,
            expected_sha=expected_sha,
            receipt_build_git_sha=actual_sha,
        )

    result: dict[str, object] = {
        "ok": True,
        "expected_sha": expected_sha,
        "receipt_build_git_sha": actual_sha,
    }
    if entry is not None:
        result["entry"] = entry
    if checkout_head_sha is not None:
        result["checkout_head_sha"] = checkout_head_sha
    return 0, result


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)

    p_checkout = subparsers.add_parser("verify-checkout", help="Verify expected SHA, git HEAD, and build env")
    p_checkout.add_argument("--repo", required=True, help="Repository root path")
    p_checkout.add_argument("--expected-sha", required=True, help="Trusted expected 40-hex commit SHA")
    p_checkout.add_argument("--build-env", default=None, help="Environment variable expected to carry the build SHA")

    p_receipt = subparsers.add_parser("verify-receipt", help="Verify smoke receipt build_git_sha against expected SHA")
    p_receipt.add_argument("--receipt", required=True, help="Path to emitted smoke receipt JSON")
    p_receipt.add_argument("--expected-sha", required=True, help="Trusted expected 40-hex commit SHA")
    p_receipt.add_argument("--repo", default=None, help="Optional repository root to re-verify checkout HEAD")
    p_receipt.add_argument("--build-env", default=None, help="Optional build SHA env var to re-verify")
    p_receipt.add_argument("--entry", default=None, help="Optional nightly entry label for diagnostics")

    args = parser.parse_args(argv)
    if args.command == "verify-checkout":
        code, payload = verify_checkout(args.repo, args.expected_sha, build_env=args.build_env)
    else:
        code, payload = verify_receipt(
            args.receipt,
            args.expected_sha,
            repo_raw=args.repo,
            build_env=args.build_env,
            entry=args.entry,
        )

    print(json.dumps(payload, sort_keys=True))
    if code != 0:
        detail = payload.get("detail") or payload.get("reason")
        print(f"verify_nightly_smoke_receipt: {payload['reason']}: {detail}", file=sys.stderr)
    return code


if __name__ == "__main__":
    raise SystemExit(main())
