#!/usr/bin/env python3
"""Run the tool-independent CodeFactory scenario hard gate."""

from __future__ import annotations
import re

import argparse
import json
import os
import subprocess
import sys
from pathlib import Path

SCRIPT_REPO_ROOT = Path(__file__).resolve().parents[2]
if str(SCRIPT_REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(SCRIPT_REPO_ROOT))

from tools.governance.validate_scenario_test_governance import (
    REQUIRED_SCENARIO_CHECKS,
    _changed_files,
    _event_body_and_title,
    _is_product_file,
    load_registry,
    scenario_impact_files,
    validate_change_contract,
    validate_impacted_execution,
    validate_registry,
)

from tools.governance.scenario_case_execution import (
    DRIVER_FILES, FIXTURE_FILE, VERIFIER_FILES, _read_regular, validate_canonical_entry_points,
)

TRUST_ROOT_FILES = tuple(dict.fromkeys((
    ".github/rulesets/main.json",
    ".github/workflows/ci.yml",
    ".github/workflows/governance-baseline.yml",
    ".github/workflows/lock-independent-desktop-acceptance.yml",
    ".github/workflows/release.yml",
    ".github/workflows/scenario-execution.yml",
    ".github/workflows/scenario-gate.yml",
    ".github/workflows/scenario-gate-main.yml",
    "docs/testing/scenario-registry.json",
    "tools/governance/run_scenario_harness_gate.py",
    "tools/governance/scenario_execution.py",
    "tools/governance/validate_scenario_test_governance.py",
    *DRIVER_FILES,
    *VERIFIER_FILES,
    FIXTURE_FILE,
)))

def _read(path: Path) -> str:
    try:
        if path.is_symlink():
            return ""
        return path.read_text(encoding="utf-8")
    except OSError:
        return ""


def _required_contexts(repo_root: Path) -> tuple[set[str], list[str]]:
    path = repo_root / ".github/rulesets/main.json"
    try:
        if path.is_symlink():
            raise OSError("ruleset policy must not be a symlink")
        policy = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        return set(), [f"cannot read main ruleset policy: {exc}"]
    ruleset = policy.get("ruleset") or {}
    errors: list[str] = []
    if ruleset.get("enforcement") != "active":
        errors.append("main ruleset must be active")
    if ruleset.get("bypass_actors") != []:
        errors.append("main ruleset must have no bypass actors")
    contexts: set[str] = set()
    status_rule = None
    for rule in ruleset.get("rules") or []:
        if rule.get("type") == "required_status_checks":
            status_rule = rule
            break
    parameters = (status_rule or {}).get("parameters") or {}
    if parameters.get("strict_required_status_checks_policy") is not True:
        errors.append("main ruleset required status checks must be strict")
    for item in parameters.get("required_status_checks") or []:
        if isinstance(item, dict) and isinstance(item.get("context"), str):
            contexts.add(item["context"])
    return contexts, errors


def validate_gate_surfaces(repo_root: Path, registry: dict) -> list[str]:
    """Validate the candidate's executable trust surfaces without running it."""

    errors: list[str] = []
    contexts, ruleset_errors = _required_contexts(repo_root)
    errors.extend(ruleset_errors)
    declared = set(
        (registry.get("gate_policy") or {}).get("pull_request_required_checks") or []
    )
    missing = sorted(declared - contexts)
    if missing:
        errors.append("main ruleset is missing scenario required checks: " + ", ".join(missing))
    if not REQUIRED_SCENARIO_CHECKS.issubset(contexts):
        errors.append(
            "main ruleset is missing trusted scenario contexts: "
            + ", ".join(sorted(REQUIRED_SCENARIO_CHECKS - contexts))
        )

    pr_gate = _read(repo_root / ".github/workflows/scenario-gate.yml")
    for marker in (
        "name: scenario-gate-pr",
        "pull_request_target:",
        "types: [opened, synchronize, reopened, edited]",
        "--stage pull_request",
        "--policy-repo",
        "path: policy",
        "path: candidate",
        "persist-credentials: false",
        "scenario_execution.py await-github",
        "--workflow scenario-execution.yml",
    ):
        if marker not in pr_gate:
            errors.append(f"scenario-gate.yml is missing required marker: {marker}")
    if "continue-on-error" in pr_gate:
        errors.append("scenario-gate.yml must not use continue-on-error")
    if re.search(r"^\s*push:", pr_gate, re.M):
        errors.append("scenario-gate.yml must not trigger on push (its Actions event policy allows only pull_request_target); use scenario-gate-main.yml")
    main_gate = _read(repo_root / ".github/workflows/scenario-gate-main.yml")
    for marker in (
        "name: scenario-gate-pr",
        "push:\n    branches: [main]",
        "path: policy",
        "path: candidate",
        "persist-credentials: false",
        "scenario_execution.py await-github",
        "--event push",
    ):
        if marker not in main_gate:
            errors.append(f"scenario-gate-main.yml is missing required marker: {marker}")
    if "continue-on-error" in main_gate or "pull_request_target" in main_gate:
        errors.append("scenario-gate-main.yml must be push-only and must not use continue-on-error")

    execution = _read(repo_root / ".github/workflows/scenario-execution.yml")
    for marker in (
        "name: scenario-execution",
        "pull_request:",
        "Require trusted base execution planner",
        "Select affected scenarios and targets",
        "scenario_execution.py execute",
        "Aggregate exact-head execution receipts",
        "affected-scenario-receipt-${{ github.event.pull_request.head.sha }}",
    ):
        if marker not in execution:
            errors.append(f"scenario-execution.yml is missing required marker: {marker}")
    if "pull_request_target:" in execution or "write" in execution.split("permissions:", 1)[-1].split("jobs:", 1)[0]:
        errors.append("scenario-execution.yml must remain an unprivileged pull_request workflow")

    governance = _read(repo_root / ".github/workflows/governance-baseline.yml")
    if "types: [opened, synchronize, reopened, edited]" not in governance:
        errors.append("governance-baseline must rerun on pull_request.edited")

    release = _read(repo_root / ".github/workflows/release.yml")
    if (
        "scenario-gate-release" not in release
        or "--stage release_artifact" not in release
        or "--base-ref" not in release
        or "Resolve previous released tag for scenario impact" not in release
    ):
        errors.append(
            "release workflow is missing the batch-scoped scenario gate before publication"
        )
    macos_artifact_verifier = _read(repo_root / "scripts/verify-macos-release-artifact.sh")
    if (
        "scripts/verify-macos-release-artifact.sh" not in release
        or "--browser-chrome-attach-smoke" not in macos_artifact_verifier
        or "CODEFACTORY_BROWSER_CHROME_ATTACH_RECEIPT" not in release
    ):
        errors.append("release workflow is missing the RTE-003 exact-artifact gate")

    for relative in (".githooks/pre-commit", ".githooks/pre-push"):
        hook = _read(repo_root / relative)
        if "run_scenario_harness_gate.py" not in hook or "--stage local" not in hook:
            errors.append(f"{relative} does not call the canonical local scenario gate")
    return errors


def validate_trust_root_immutability(repo_root: Path, policy_root: Path) -> list[str]:
    """Prevent an ordinary PR from redefining its judge or required execution.

    The protected CI/release workflows are part of the trust root because their
    required contexts are the proof that declared targets actually ran. Letting
    a candidate rewrite those workflows would let it leave target names in
    comments or skipped steps and self-attest green.
    """

    if repo_root == policy_root:
        return []
    errors = validate_canonical_entry_points(repo_root)
    for relative in TRUST_ROOT_FILES:
        candidate = repo_root / relative
        trusted = policy_root / relative
        try:
            matches = _read_regular(repo_root, relative) == _read_regular(policy_root, relative)
        except (OSError, ValueError):
            matches = False
        if not matches:
            errors.append(
                f"trusted scenario gate root cannot self-modify in a normal PR: {relative}; "
                "use an external governance bootstrap"
            )
    return errors


def validate_release_tree_provenance(repo_root: Path, policy_root: Path) -> list[str]:
    """At release time, prove the tree came through main — not that main has
    stood still since the tag was cut.

    Byte-freezing the trust root is the right check for a PULL REQUEST: there,
    a candidate really could rewrite ci.yml to leave target names in comments
    or skipped steps and self-attest green. A release candidate is a different
    object. Its tree already passed that gate as a PR; what the byte-comparison
    asserts afterwards is only that no trust-root file changed on main in the
    meantime, which is not a property of the candidate at all.

    The cost of asserting it anyway is severe and was paid twice in one day:
    #475 and #476 each amended release.yml, and each amendment instantly made
    every already-cut, not-yet-built tag unreleasable — v1.81.36 and v1.81.37
    both died that way, and seven draft releases accumulated behind them. A
    governance improvement should not be able to strand shipped-ready builds.

    So at this stage the question becomes provenance: is this exact tree an
    ancestor of the trusted default branch? If yes it went through the PR gate;
    if no, it never did, and that is the case worth refusing.
    """

    if repo_root == policy_root:
        return []
    candidate = _git_output(repo_root, "rev-parse", "HEAD")
    trusted = _git_output(policy_root, "rev-parse", "HEAD")
    if not candidate or not trusted:
        return [
            "release provenance failed closed: could not resolve the candidate "
            "or trusted HEAD"
        ]
    result = subprocess.run(
        ["git", "-C", str(repo_root), "merge-base", "--is-ancestor", candidate, trusted],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    if result.returncode == 0:
        return []
    if result.returncode != 1:
        # Could not answer — a missing object or a broken repository. Never let
        # "I could not check" read as "the tree is fine".
        detail = (result.stderr or result.stdout).strip() or "unknown git failure"
        return [f"release provenance failed closed: {detail}"]
    return [
        f"release candidate {candidate[:12]} is not an ancestor of the trusted "
        f"default branch {trusted[:12]}; it never passed the pull_request gate"
    ]


def _git_output(root: Path, *args: str) -> str:
    result = subprocess.run(
        ["git", "-C", str(root), *args], capture_output=True, text=True, encoding="utf-8", errors="replace"
    )
    return result.stdout.strip() if result.returncode == 0 else ""


def _resolve_local_base(repo_root: Path) -> str:
    result = subprocess.run(
        ["git", "-C", str(repo_root), "rev-parse", "origin/main"],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    return result.stdout.strip() if result.returncode == 0 else ""


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--stage", choices=("local", "pull_request", "release_artifact"), required=True)
    parser.add_argument("--repo", default=".")
    parser.add_argument("--policy-repo", required=True)
    parser.add_argument("--base-ref")
    parser.add_argument("--event-path")
    parser.add_argument("--title")
    parser.add_argument("--body-file")
    args = parser.parse_args()

    repo_root = Path(args.repo).resolve()
    policy_root = Path(args.policy_repo).resolve()
    errors: list[str] = []
    expected_runner = policy_root / "tools/governance/run_scenario_harness_gate.py"
    if not expected_runner.is_file():
        errors.append(f"trusted policy runner is missing: {expected_runner}")

    base_ref = args.base_ref or os.environ.get("SCENARIO_TEST_BASE_SHA", "").strip()
    if args.stage == "local" and not base_ref:
        base_ref = _resolve_local_base(repo_root)
    try:
        registry = load_registry(
            repo_root / "docs/testing/scenario-registry.json", base_ref=base_ref or None
        )
    except ValueError as exc:
        registry = {}
        errors.append(str(exc))
    if registry:
        errors.extend(validate_registry(registry, repo_root))
        errors.extend(validate_gate_surfaces(repo_root, registry))
    if args.stage == "release_artifact":
        errors.extend(validate_release_tree_provenance(repo_root, policy_root))
    else:
        errors.extend(validate_trust_root_immutability(repo_root, policy_root))

    files, diff_error = _changed_files(repo_root, base_ref)
    if diff_error:
        errors.append(f"scenario gate failed closed: {diff_error}")
    elif registry:
        impact_files = scenario_impact_files(repo_root, base_ref, files)
        product_files = [path for path in impact_files if _is_product_file(path)]
        if args.stage == "release_artifact":
            if product_files:
                # A release validates the product surface changed since the
                # previous released tag. Historical catalog debt stays visible
                # but cannot freeze an unrelated batch. Global PR surfaces are
                # not expanded to every scenario here: each release-facing file
                # must have an explicit registry mapping instead.
                errors.extend(
                    validate_impacted_execution(
                        registry,
                        impact_files,
                        "release_artifact",
                        repo_root,
                        expand_global_files=False,
                        fail_on_unmapped=True,
                    )
                )
        else:
            if args.stage == "pull_request":
                if args.body_file:
                    body = Path(args.body_file).read_text(encoding="utf-8")
                    title = args.title or ""
                else:
                    body, title = _event_body_and_title(
                        args.event_path
                        or os.environ.get("SCENARIO_TEST_EVENT_PATH")
                        or os.environ.get("GITHUB_EVENT_PATH")
                    )
                errors.extend(
                    validate_change_contract(title, body, impact_files, registry)
                )
            if product_files:
                # Per-change enforcement: what this change touches must be
                # covered by automation that really runs. Unrelated catalog
                # debt is audited separately and never turns this PR into an
                # accidental cleanup project.
                errors.extend(
                    validate_impacted_execution(
                        registry,
                        impact_files,
                        "pull_request",
                        repo_root,
                        # Same coverage rule as release: a blanket-expanded
                        # impact must not hide a product file that no scenario
                        # claims (#793 passed PR and failed release for the
                        # same commit).
                        expand_global_files=True,
                        fail_on_unmapped=True,
                    )
                )

    if errors:
        print(f"scenario-harness-gate: {len(errors)} error(s)")
        for error in errors:
            print(f"::error::{error}")
        return 1
    print(f"scenario-harness-gate: OK ({args.stage}, tool-independent policy)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
