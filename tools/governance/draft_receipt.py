"""CF-DOT-020: offline draft receipt checks, independent of release execution."""

import hashlib
import re


def validate_draft_receipts(
    receipts: list[dict],
    *,
    candidate_sha: str,
    platform: str,
    artifact: bytes,
    artifact_sha256: str,
    baseline: dict[str, dict[str, int]],
) -> list[str]:
    """Return no errors only for complete, matching, non-regressing evidence.

    The caller supplies the pinned identity and required scenario/check failure
    counts independently of the receipts. Hash the original bytes, not metadata.
    """
    if not isinstance(candidate_sha, str) or not re.fullmatch(r"[0-9a-f]{40}", candidate_sha):
        return ["invalid candidate_sha"]
    if platform not in ("macos", "windows"):
        return ["invalid platform"]
    if not isinstance(artifact, bytes) or not artifact:
        return ["missing original artifact"]
    if hashlib.sha256(artifact).hexdigest() != artifact_sha256:
        return ["original artifact_sha256 mismatch"]
    if not isinstance(baseline, dict) or not baseline:
        return ["missing required scenario baseline"]
    if not isinstance(receipts, list):
        return ["expected a list of receipts"]

    identity = {
        "candidate_sha": candidate_sha,
        "platform": platform,
        "artifact_sha256": artifact_sha256,
    }
    remaining = set(baseline)
    errors = []
    for receipt in receipts:
        if not isinstance(receipt, dict):
            return ["invalid receipt"]
        scenario = receipt.get("scenario_id")
        if not isinstance(scenario, str) or not scenario.strip() or scenario not in remaining:
            return ["missing, duplicate or unexpected scenario_id"]
        remaining.remove(scenario)
        for field, expected in identity.items():
            if receipt.get(field) != expected:
                errors.append(f"{scenario}: {field} mismatch")

        limits = baseline[scenario]
        failures = receipt.get("failures")
        if not isinstance(limits, dict) or not limits:
            errors.append(f"{scenario}: missing baseline checks")
            continue
        if not isinstance(failures, dict) or failures.keys() != limits.keys():
            errors.append(f"{scenario}: missing or unexpected checks")
            continue
        for check, limit in limits.items():
            count = failures[check]
            if not isinstance(check, str) or not check.strip():
                errors.append(f"{scenario}: invalid check name")
            elif type(limit) is not int or type(count) is not int or min(limit, count) < 0:
                errors.append(f"{scenario}/{check}: invalid failure count")
            elif count > limit:
                errors.append(f"{scenario}/{check}: failures increased from {limit} to {count}")
    if remaining:
        errors.append("missing required scenario receipts")
    return errors
