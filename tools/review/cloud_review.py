#!/usr/bin/env python3
"""Cross-executor CLI for cloud adversarial code review (CF-047G).

Supports both local and cloud executors using a single contract:
1. Verify all local parameters, webhook endpoint/credentials, and that the
   private tracker repository is actually private and distinct from the public
   repository before writing anything.
2. Post a first-line ``[review] <branch> | <base_sha> | <head_sha>`` record on
   the private tracker issue, read back to arbitrate concurrent triggers, and
   trigger the HTTPS review webhook with strictly public commit identifiers
   (``mode="review"`` or silent ``mode="probe"``). On read-back or webhook
   delivery failure, clean up the orphaned ``[review]`` comment best-effort so
   immediate retries are not self-locked.
3. Consume unedited first-line ``[review-result] PASS|BLOCK|ERROR | <head_sha>``
   comments from trusted authors on the private tracker issue, binding
   ``base_sha`` from the structured header metadata and failing closed on stale
   SHAs, shifted bases, edited comments, ambiguous/unanchored BLOCKs, or
   conflicting verdicts.
"""

from __future__ import annotations

import argparse
import hashlib
import hmac
import json
import os
import re
import sys
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass
from datetime import datetime, timezone
from typing import Any, Sequence

SHA40_RE = re.compile(r"^[0-9a-f]{40}$")
REPO_RE = re.compile(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$")
BRANCH_RE = re.compile(r"^[^\s|\r\n]+$")
REVIEW_LINE_RE = re.compile(
    r"^\[review\]\s+([^\s|\r\n]+)\s*\|\s*([0-9a-f]{40})\s*\|\s*([0-9a-f]{40})\s*$"
)
RESULT_LINE_RE = re.compile(
    r"^\[review-result\]\s+(PASS|BLOCK|ERROR)\s*\|\s*([0-9a-f]{40})\s*$"
)
RESULT_RANGE_RE = re.compile(r"(?<![0-9a-f])([0-9a-f]{40})\.\.\.?([0-9a-f]{40})(?![0-9a-f])")
RESULT_BASE_LABEL_RE = re.compile(
    r"(?:基线|(?<![A-Za-z0-9_])base(?:_sha)?)[*_`]{0,3}\s*[:：=]?\s*[*_`]{0,3}\s*[:：=]?\s*[*_`]{0,3}([0-9a-f]{40})(?![0-9a-f])",
    re.IGNORECASE,
)
FENCE_LINE_RE = re.compile(r"^\s{0,3}(?:`{3,}|~{3,})")
HEADING_LINE_RE = re.compile(r"^\s{0,3}(#{1,6})\s+(.+?)\s*$")
SCOPE_HEADING_RE = re.compile(r"(?:审查范围|复审范围|范围|元信息|scope|metadata|summary)", re.IGNORECASE)
TRUSTED_ASSOCIATIONS = frozenset({"OWNER", "MEMBER", "COLLABORATOR"})
DEFAULT_STALE_SECONDS = 480  # 8 minutes per CF-DOT-047-G escalation threshold


class CloudReviewError(Exception):
    """Invalid input, deduplication block, or failed webhook/tracker call."""


class _NoRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Refuse all 3xx redirects to prevent credential leakage or POST->GET downgrade."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):  # type: ignore[override]
        raise CloudReviewError(f"unexpected HTTP {code} redirect refused")


@dataclass(frozen=True)
class ReviewState:
    status: str  # PASS | BLOCK | CONFLICT | ERROR | PENDING | MISSING
    request_comment_id: int | None = None
    request_created_at: datetime | None = None
    result_comment_id: int | None = None
    result_created_at: datetime | None = None


def _parse_iso_utc(raw: Any) -> datetime | None:
    if not raw or not isinstance(raw, str):
        return None
    text = raw.strip()
    if text.endswith("Z"):
        text = text[:-1] + "+00:00"
    try:
        dt = datetime.fromisoformat(text)
    except ValueError:
        return None
    return dt.astimezone(timezone.utc) if dt.tzinfo else dt.replace(tzinfo=timezone.utc)


def _first_line(body: Any) -> str:
    if not isinstance(body, str) or not body:
        return ""
    return body.partition("\n")[0].rstrip("\r").strip()


def validate_sha40(value: Any, label: str) -> str:
    if not isinstance(value, str) or not SHA40_RE.fullmatch(value):
        raise CloudReviewError(f"{label} must be a 40-character lowercase hex SHA")
    return value


def validate_repo(value: Any, label: str = "repo") -> str:
    if not isinstance(value, str) or not REPO_RE.fullmatch(value):
        raise CloudReviewError(f"{label} must be in owner/name format")
    owner, name = value.split("/", 1)
    if owner in (".", "..") or name in (".", ".."):
        raise CloudReviewError(f"{label} must not contain '.' or '..' segments")
    return value


def validate_branch(value: Any) -> str:
    if not isinstance(value, str) or not BRANCH_RE.fullmatch(value):
        raise CloudReviewError("branch must be a non-empty token without whitespace or '|'")
    return value


def validate_positive_int(value: Any, label: str) -> int:
    if not isinstance(value, int) or isinstance(value, bool) or value <= 0:
        raise CloudReviewError(f"{label} must be a positive integer")
    return value


def validate_initiator(value: Any) -> str:
    if not isinstance(value, str):
        raise CloudReviewError("initiator must be a non-empty single-line identifier")
    cleaned = value.strip()
    if not cleaned or len(cleaned) > 64 or any(ord(ch) < 32 or ord(ch) == 127 for ch in cleaned):
        raise CloudReviewError("initiator must be a non-empty printable string up to 64 chars")
    return cleaned


def validate_webhook_url(url: Any) -> str:
    if not isinstance(url, str):
        raise CloudReviewError("webhook URL must be a valid https:// endpoint")
    cleaned = url.strip()
    if not cleaned or any(ch.isspace() for ch in cleaned):
        raise CloudReviewError("webhook URL must be a valid https:// endpoint without whitespace")
    parsed = urllib.parse.urlparse(cleaned)
    if parsed.scheme != "https" or not parsed.hostname:
        raise CloudReviewError("webhook URL must be a valid https:// endpoint")
    if parsed.username is not None or parsed.password is not None:
        raise CloudReviewError("webhook URL must not contain embedded credentials")
    return cleaned


def build_webhook_payload(
    *,
    repo: str,
    branch: str,
    base_sha: str,
    head_sha: str,
    internal_issue: int,
    pr_number: int | None = None,
    mode: str = "review",
    initiator: str = "unknown",
) -> dict[str, Any]:
    """Build the strictly public webhook JSON body (no author conclusions/secrets)."""
    validate_repo(repo, "repo")
    validate_branch(branch)
    validate_sha40(base_sha, "base_sha")
    validate_sha40(head_sha, "head_sha")
    if mode not in ("review", "probe"):
        raise CloudReviewError("mode must be 'review' or 'probe'")
    if mode == "review" and base_sha == head_sha:
        raise CloudReviewError("base_sha and head_sha must differ in review mode")
    validate_positive_int(internal_issue, "internal_issue")
    cleaned_initiator = validate_initiator(initiator)

    payload: dict[str, Any] = {
        "repo": repo,
        "branch": branch,
        "base_sha": base_sha,
        "head_sha": head_sha,
        "internal_issue": internal_issue,
        "mode": mode,
        "initiator": cleaned_initiator,
    }
    if pr_number is not None:
        validate_positive_int(pr_number, "pr_number")
        payload["pr_number"] = pr_number
    return payload


def build_auth_headers(
    secret: Any, raw_body: bytes, *, auth_mode: str = "bearer"
) -> dict[str, str]:
    if not isinstance(secret, str):
        raise CloudReviewError("webhook secret/token must be non-empty")
    if "\r" in secret or "\n" in secret:
        raise CloudReviewError("webhook secret/token must not contain newline characters")
    cleaned = secret.strip()
    if not cleaned:
        raise CloudReviewError("webhook secret/token must be non-empty")
    if auth_mode == "bearer":
        if cleaned.lower().startswith("bearer"):
            rest = cleaned[6:]
            if rest and not rest[0].isspace():
                token = cleaned
            else:
                token = rest.strip()
                if not token:
                    raise CloudReviewError("webhook Bearer token must be non-empty")
        else:
            token = cleaned
        return {"Authorization": f"Bearer {token}"}
    if auth_mode == "hmac":
        digest = hmac.new(cleaned.encode("utf-8"), raw_body, hashlib.sha256).hexdigest()
        return {"X-Hub-Signature-256": f"sha256={digest}"}
    raise CloudReviewError("auth_mode must be 'bearer' or 'hmac'")


def _is_unedited_trusted_comment(comment: Any) -> bool:
    if not isinstance(comment, dict):
        return False
    if str(comment.get("author_association") or "").upper() not in TRUSTED_ASSOCIATIONS:
        return False
    created = _parse_iso_utc(comment.get("created_at"))
    updated = _parse_iso_utc(comment.get("updated_at"))
    if created is None or updated is None or created != updated:
        return False
    return True


def _sorted_trusted_comments(comments: Sequence[dict[str, Any]]) -> list[dict[str, Any]]:
    trusted = [c for c in comments if _is_unedited_trusted_comment(c)]
    return sorted(
        trusted,
        key=lambda c: (
            _parse_iso_utc(c.get("created_at")) or datetime.min.replace(tzinfo=timezone.utc),
            int(c.get("id") or 0),
        ),
    )


def _extract_result_header_lines(body: str) -> list[str]:
    """Return only the leading metadata/scope header lines of a ``[review-result]`` body.

    Excludes fenced code blocks and stops at the first non-scope section heading
    (such as ``### 阻断问题清单`` or ``### 核心核对点``) so incidental SHAs discussed
    later in findings prose cannot pollute the declared ``base_sha``.
    """
    lines = body.split("\n")[1:]
    header_lines: list[str] = []
    in_fence = False
    non_empty_seen = 0
    for raw in lines:
        line = raw.rstrip("\r")
        if FENCE_LINE_RE.match(line):
            in_fence = not in_fence
            continue
        if in_fence:
            continue
        heading = HEADING_LINE_RE.match(line)
        if heading:
            if not SCOPE_HEADING_RE.search(heading.group(2)):
                break
            continue
        if not line.strip():
            # Stop after the first metadata paragraph if we already captured a base SHA
            # and haven't entered a scope heading.
            if header_lines and non_empty_seen >= 6:
                break
            continue
        header_lines.append(line)
        non_empty_seen += 1
        if non_empty_seen >= 15:
            break
    return header_lines


def _extract_result_base_shas(body: str, head_sha: str) -> set[str]:
    """Extract base SHAs declared in the structured header of a ``[review-result]`` body."""
    header_text = "\n".join(_extract_result_header_lines(body))
    found: set[str] = set()
    for match in RESULT_RANGE_RE.finditer(header_text):
        if match.group(2) == head_sha:
            found.add(match.group(1))
    for match in RESULT_BASE_LABEL_RE.finditer(header_text):
        if match.group(1) != head_sha:
            found.add(match.group(1))
    return found


def evaluate_review_state(
    comments: Sequence[dict[str, Any]],
    *,
    base_sha: str,
    head_sha: str,
    now: datetime | None = None,
) -> ReviewState:
    """Evaluate review state for an exact ``(base_sha, head_sha)`` pair.

    Rules enforced (fail closed):
    - Only unedited (``created_at == updated_at``) comments from trusted authors
      are considered.
    - At least one matching ``[review] <branch> | <base_sha> | <head_sha>``
      must precede any counted ``[review-result]``.
    - Each ``[review-result] PASS|BLOCK|ERROR | <head_sha>`` has its ``base_sha``
      read from its structured metadata header (supporting ``<base>..<head>``,
      ``<base>...<head>``, and Markdown-formatted ``基线`` / ``base(_sha)`` labels).
    - Receipts unambiguously bound to a different single ``base_sha`` are ignored.
    - Ambiguous multi-base receipts or unanchored ``BLOCK`` receipts matching
      ``head_sha`` fail closed as ``CONFLICT`` so a real ``BLOCK`` is never dropped.
    - A subsequent duplicate ``[review]`` never erases an existing ``BLOCK`` or
      ``PASS`` verdict for the same ``(base_sha, head_sha)``.
    - Conflicting ``PASS`` and ``BLOCK`` verdicts resolve to ``CONFLICT``.
    - An ``ERROR`` receipt after the latest matching ``[review]`` (with no
      ``PASS``/``BLOCK``/``CONFLICT``) resolves to ``ERROR``, allowing immediate retry.
    """
    validate_sha40(base_sha, "base_sha")
    validate_sha40(head_sha, "head_sha")
    _ = now

    ordered = _sorted_trusted_comments(comments)
    matching_requests: list[tuple[int, dict[str, Any]]] = []

    for idx, comment in enumerate(ordered):
        match = REVIEW_LINE_RE.match(_first_line(comment.get("body")))
        if match and match.group(2) == base_sha and match.group(3) == head_sha:
            matching_requests.append((idx, comment))

    if not matching_requests:
        return ReviewState(status="MISSING")

    earliest_req_idx = matching_requests[0][0]
    latest_req_idx, latest_req = matching_requests[-1]
    req_id = int(latest_req.get("id") or 0) or None
    req_ts = _parse_iso_utc(latest_req.get("created_at"))

    verdicts: set[str] = set()
    ambiguous_conflict = False
    latest_verdict: str | None = None
    latest_res_id: int | None = None
    latest_res_ts: datetime | None = None
    latest_error_id: int | None = None
    latest_error_ts: datetime | None = None

    for offset, comment in enumerate(ordered[earliest_req_idx + 1 :], start=earliest_req_idx + 1):
        body = comment.get("body")
        if not isinstance(body, str):
            continue
        match = RESULT_LINE_RE.match(_first_line(body))
        if not match or match.group(2) != head_sha:
            continue
        verdict = match.group(1)
        declared_bases = _extract_result_base_shas(body, head_sha)
        cid = int(comment.get("id") or 0) or None
        cts = _parse_iso_utc(comment.get("created_at"))

        if len(declared_bases) > 1:
            # Ambiguous multi-base header for this head_sha: fail closed.
            ambiguous_conflict = True
            latest_res_id = cid
            latest_res_ts = cts
            continue
        if len(declared_bases) == 1 and declared_bases != {base_sha}:
            # Unambiguously bound to a different base_sha (base-shift isolation).
            continue
        if not declared_bases:
            # Unanchored PASS/ERROR cannot certify this base; unanchored BLOCK fails closed.
            if verdict == "BLOCK":
                ambiguous_conflict = True
                latest_res_id = cid
                latest_res_ts = cts
            continue

        if verdict in ("PASS", "BLOCK"):
            verdicts.add(verdict)
            latest_verdict = verdict
            latest_res_id = cid
            latest_res_ts = cts
        elif verdict == "ERROR" and offset > latest_req_idx:
            latest_error_id = cid
            latest_error_ts = cts

    if ambiguous_conflict or len(verdicts) > 1:
        return ReviewState(
            status="CONFLICT",
            request_comment_id=req_id,
            request_created_at=req_ts,
            result_comment_id=latest_res_id,
            result_created_at=latest_res_ts,
        )
    if latest_verdict in ("PASS", "BLOCK"):
        return ReviewState(
            status=latest_verdict,
            request_comment_id=req_id,
            request_created_at=req_ts,
            result_comment_id=latest_res_id,
            result_created_at=latest_res_ts,
        )
    if latest_error_id is not None:
        return ReviewState(
            status="ERROR",
            request_comment_id=req_id,
            request_created_at=req_ts,
            result_comment_id=latest_error_id,
            result_created_at=latest_error_ts,
        )
    return ReviewState(
        status="PENDING",
        request_comment_id=req_id,
        request_created_at=req_ts,
    )


def can_trigger_review(
    comments: Sequence[dict[str, Any]],
    *,
    base_sha: str,
    head_sha: str,
    stale_seconds: int = DEFAULT_STALE_SECONDS,
    now: datetime | None = None,
) -> tuple[bool, str]:
    """Deduplicate cloud review triggers for the same ``(base_sha, head_sha)``."""
    validate_positive_int(stale_seconds, "stale_seconds")
    state = evaluate_review_state(comments, base_sha=base_sha, head_sha=head_sha, now=now)
    if state.status == "PASS":
        return False, f"already received PASS (comment {state.result_comment_id}) for this base/head pair"
    if state.status == "BLOCK":
        return False, (
            f"already received BLOCK (comment {state.result_comment_id}) for this base/head pair; "
            "push a new commit before requesting re-review"
        )
    if state.status == "CONFLICT":
        return False, (
            f"conflicting or ambiguous review verdicts exist (latest comment {state.result_comment_id}) "
            "for this base/head pair; resolve and push a new commit"
        )
    if state.status == "ERROR":
        return True, f"previous review returned ERROR (comment {state.result_comment_id}); retry allowed"
    if state.status == "PENDING":
        if state.request_created_at is None:
            return False, "pending review request has missing/invalid timestamp"
        ref_now = now or datetime.now(timezone.utc)
        age = (ref_now - state.request_created_at).total_seconds()
        if age < stale_seconds:
            return False, (
                f"in-flight review request (comment {state.request_comment_id}, "
                f"age {int(max(0, age))}s < {stale_seconds}s)"
            )
    return True, "ok"


def won_trigger_arbitration(
    comments: Sequence[dict[str, Any]],
    *,
    posted_comment_id: int,
    base_sha: str,
    head_sha: str,
    stale_seconds: int = DEFAULT_STALE_SECONDS,
    now: datetime | None = None,
) -> tuple[bool, str]:
    """Verify ``posted_comment_id`` is the earliest active request for this pair."""
    validate_positive_int(posted_comment_id, "posted_comment_id")
    validate_positive_int(stale_seconds, "stale_seconds")
    state = evaluate_review_state(comments, base_sha=base_sha, head_sha=head_sha, now=now)
    if state.status in ("PASS", "BLOCK", "CONFLICT"):
        return False, f"review already resolved as {state.status} (comment {state.result_comment_id})"

    ref_now = now or datetime.now(timezone.utc)
    ordered = _sorted_trusted_comments(comments)

    # Ignore requests that were already terminated by a matching ERROR receipt.
    last_error_idx = -1
    for idx, comment in enumerate(ordered):
        body = comment.get("body")
        if not isinstance(body, str):
            continue
        match = RESULT_LINE_RE.match(_first_line(body))
        if (
            match
            and match.group(1) == "ERROR"
            and match.group(2) == head_sha
            and _extract_result_base_shas(body, head_sha) == {base_sha}
        ):
            last_error_idx = idx

    active_ids: list[int] = []
    for comment in ordered[last_error_idx + 1 :]:
        match = REVIEW_LINE_RE.match(_first_line(comment.get("body")))
        if not match or match.group(2) != base_sha or match.group(3) != head_sha:
            continue
        created = _parse_iso_utc(comment.get("created_at"))
        cid = int(comment.get("id") or 0)
        if created is None or cid <= 0:
            continue
        if (ref_now - created).total_seconds() < stale_seconds or cid == posted_comment_id:
            active_ids.append(cid)

    if not active_ids or active_ids[0] != posted_comment_id:
        winner = active_ids[0] if active_ids else None
        return False, f"lost concurrent review trigger race to comment {winner}"
    return True, "ok"


def send_webhook(
    *,
    webhook_url: str,
    webhook_token: str,
    payload: dict[str, Any],
    auth_mode: str = "bearer",
    timeout: int = 25,
) -> dict[str, Any]:
    """POST JSON payload to the HTTPS webhook without redirects or secret leaks."""
    url = validate_webhook_url(webhook_url)
    host = urllib.parse.urlparse(url).hostname or ""
    raw_body = json.dumps(payload, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
    headers = {"Content-Type": "application/json"}
    headers.update(build_auth_headers(webhook_token, raw_body, auth_mode=auth_mode))
    req = urllib.request.Request(url, data=raw_body, headers=headers, method="POST")
    opener = urllib.request.build_opener(_NoRedirectHandler())

    try:
        with opener.open(req, timeout=timeout) as resp:
            status = int(getattr(resp, "status", 200))
            body_text = resp.read().decode("utf-8", errors="replace")
    except CloudReviewError:
        raise
    except urllib.error.HTTPError as exc:
        raise CloudReviewError(f"webhook rejected request with HTTP {exc.code} at host {host}") from None
    except Exception as exc:
        raise CloudReviewError(f"webhook request failed at host {host}: {type(exc).__name__}") from None

    run_uuid = None
    try:
        parsed = json.loads(body_text)
        if isinstance(parsed, dict) and isinstance(parsed.get("runUuid"), str):
            run_uuid = parsed["runUuid"]
    except ValueError:
        pass

    return {
        "accepted": 200 <= status < 300,
        "status": status,
        "host": host,
        "mode": payload.get("mode"),
        "run_uuid": run_uuid,
        # Acceptance (HTTP 200) or probe NEVER equals review PASS.
        "review_passed": False,
    }


def _github_api_request(
    url: str, *, token: str, method: str = "GET", body: dict[str, Any] | None = None
) -> Any:
    if not isinstance(token, str) or not token.strip() or "\r" in token or "\n" in token:
        raise CloudReviewError("valid GitHub token is required for tracker API access")
    headers = {
        "Authorization": f"Bearer {token.strip()}",
        "Accept": "application/vnd.github+json",
        "Content-Type": "application/json",
    }
    data = json.dumps(body).encode("utf-8") if body is not None else None
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    opener = urllib.request.build_opener(_NoRedirectHandler())
    try:
        with opener.open(req, timeout=25) as resp:
            raw = resp.read().decode("utf-8")
            if not raw.strip():
                return None
            return json.loads(raw)
    except CloudReviewError:
        raise
    except urllib.error.HTTPError as exc:
        raise CloudReviewError(f"GitHub API returned HTTP {exc.code}") from None
    except Exception as exc:
        raise CloudReviewError(f"GitHub API request failed: {type(exc).__name__}") from None


def verify_private_tracker(
    tracker: str, *, token: str, public_repo: str | None = None
) -> None:
    """Fail closed unless ``tracker`` is a private GitHub repo distinct from ``public_repo``."""
    validate_repo(tracker, "tracker")
    if public_repo is not None:
        validate_repo(public_repo, "repo")
        if tracker.casefold() == public_repo.casefold():
            raise CloudReviewError("tracker repository must be distinct from the public repository")
    meta = _github_api_request(f"https://api.github.com/repos/{tracker}", token=token, method="GET")
    if (
        not isinstance(meta, dict)
        or meta.get("private") is not True
        or str(meta.get("full_name") or "").casefold() != tracker.casefold()
    ):
        raise CloudReviewError("tracker repository must be a verified private GitHub repository")


def fetch_issue_comments(tracker: str, issue: int, *, token: str) -> list[dict[str, Any]]:
    validate_repo(tracker, "tracker")
    validate_positive_int(issue, "issue")
    comments: list[dict[str, Any]] = []
    page = 1
    while True:
        url = (
            f"https://api.github.com/repos/{tracker}/issues/{issue}/comments"
            f"?per_page=100&page={page}"
        )
        batch = _github_api_request(url, token=token, method="GET")
        if not isinstance(batch, list):
            raise CloudReviewError("unexpected non-list response from GitHub comments API")
        if not batch:
            break
        comments.extend(batch)
        if len(batch) < 100:
            break
        page += 1
    return comments


def post_review_comment(
    tracker: str,
    issue: int,
    *,
    branch: str,
    base_sha: str,
    head_sha: str,
    note: str = "",
    token: str,
) -> dict[str, Any]:
    validate_repo(tracker, "tracker")
    validate_positive_int(issue, "issue")
    validate_branch(branch)
    validate_sha40(base_sha, "base_sha")
    validate_sha40(head_sha, "head_sha")
    first_line = f"[review] {branch} | {base_sha} | {head_sha}"
    body = f"{first_line}\n\n{note.strip()}" if note.strip() else first_line
    url = f"https://api.github.com/repos/{tracker}/issues/{issue}/comments"
    res = _github_api_request(url, token=token, method="POST", body={"body": body})
    if not isinstance(res, dict):
        raise CloudReviewError("unexpected response when posting tracker review comment")
    validate_positive_int(res.get("id"), "comment_id")
    return res


def delete_issue_comment(tracker: str, comment_id: int, *, token: str) -> None:
    """Delete an orphaned ``[review]`` comment if delivery fails before dispatch."""
    validate_repo(tracker, "tracker")
    validate_positive_int(comment_id, "comment_id")
    url = f"https://api.github.com/repos/{tracker}/issues/comments/{comment_id}"
    _github_api_request(url, token=token, method="DELETE")


def _cleanup_orphan_comment(
    tracker: str, comment_id: int, *, token: str, cause: Exception
) -> CloudReviewError:
    try:
        delete_issue_comment(tracker, comment_id, token=token)
        return CloudReviewError(
            f"cleaned up orphan review comment {comment_id} after failure: {cause}"
        )
    except CloudReviewError as cleanup_err:
        return CloudReviewError(
            f"posted review comment {comment_id} (cleanup failed: {cleanup_err}) after failure: {cause}"
        )


def _resolve_gh_token(env_name: str) -> str:
    return (os.environ.get(env_name) or os.environ.get("GH_TOKEN") or "").strip()


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Trigger and inspect CF-047G cloud independent code reviews."
    )
    sub = parser.add_subparsers(dest="command", required=True)

    def _add_common(p: argparse.ArgumentParser, *, need_tracker: bool) -> None:
        p.add_argument("--repo", required=True, help="Public repository (owner/name)")
        p.add_argument("--branch", required=True, help="Public candidate branch name")
        p.add_argument("--base-sha", required=True, help="40-char public base commit SHA")
        p.add_argument("--head-sha", required=True, help="40-char public head commit SHA")
        p.add_argument("--issue", required=True, type=int, help="Private tracker issue number")
        p.add_argument("--pr", type=int, default=None, help="Optional public PR number")
        p.add_argument(
            "--initiator",
            default=None,
            help="Initiator identifier (e.g. antigravity-cloud, codex-cloud; defaults to GROK_REVIEW_INITIATOR or 'unknown')",
        )
        if need_tracker:
            p.add_argument("--tracker", required=True, help="Private tracker repo (owner/name)")
            p.add_argument(
                "--gh-token-env",
                default="GH_PROJECTS_TOKEN",
                help="Environment variable holding GitHub API token (default: GH_PROJECTS_TOKEN)",
            )

    p_probe = sub.add_parser("probe", help="Send a silent mode=probe connectivity check")
    _add_common(p_probe, need_tracker=False)
    p_probe.add_argument("--auth-mode", choices=("bearer", "hmac"), default="bearer")

    p_req = sub.add_parser("request", help="Post [review] on private issue and trigger webhook")
    _add_common(p_req, need_tracker=True)
    p_req.add_argument("--auth-mode", choices=("bearer", "hmac"), default="bearer")
    p_req.add_argument("--stale-seconds", type=int, default=DEFAULT_STALE_SECONDS)
    p_req.add_argument("--note", default="", help="Optional private tracker comment body")

    p_status = sub.add_parser("status", help="Check latest [review-result] for exact base/head")
    p_status.add_argument("--tracker", required=True, help="Private tracker repo (owner/name)")
    p_status.add_argument("--issue", required=True, type=int, help="Private tracker issue number")
    p_status.add_argument("--base-sha", required=True, help="40-char public base commit SHA")
    p_status.add_argument("--head-sha", required=True, help="40-char public head commit SHA")
    p_status.add_argument("--gh-token-env", default="GH_PROJECTS_TOKEN")

    args = parser.parse_args(list(argv) if argv is not None else None)
    try:
        if args.command == "probe":
            initiator = (
                args.initiator
                if args.initiator is not None
                else (os.environ.get("GROK_REVIEW_INITIATOR") or "unknown")
            )
            payload = build_webhook_payload(
                repo=args.repo,
                branch=args.branch,
                base_sha=args.base_sha,
                head_sha=args.head_sha,
                internal_issue=args.issue,
                pr_number=args.pr,
                mode="probe",
                initiator=initiator,
            )
            res = send_webhook(
                webhook_url=os.environ.get("GROK_REVIEW_WEBHOOK_URL", ""),
                webhook_token=os.environ.get("GROK_REVIEW_WEBHOOK_TOKEN", ""),
                payload=payload,
                auth_mode=args.auth_mode,
            )
            print(json.dumps(res, ensure_ascii=False))
            return 0 if res["accepted"] else 1

        if args.command == "request":
            gh_token = _resolve_gh_token(args.gh_token_env)
            webhook_url = validate_webhook_url(os.environ.get("GROK_REVIEW_WEBHOOK_URL", ""))
            webhook_token = os.environ.get("GROK_REVIEW_WEBHOOK_TOKEN", "")
            initiator = (
                args.initiator
                if args.initiator is not None
                else (os.environ.get("GROK_REVIEW_INITIATOR") or "unknown")
            )
            payload = build_webhook_payload(
                repo=args.repo,
                branch=args.branch,
                base_sha=args.base_sha,
                head_sha=args.head_sha,
                internal_issue=args.issue,
                pr_number=args.pr,
                mode="review",
                initiator=initiator,
            )
            # Preflight credentials, stale_seconds, and private tracker BEFORE posting anything.
            raw_probe = json.dumps(payload, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
            build_auth_headers(webhook_token, raw_probe, auth_mode=args.auth_mode)
            validate_positive_int(args.stale_seconds, "stale_seconds")
            verify_private_tracker(args.tracker, token=gh_token, public_repo=args.repo)

            comments = fetch_issue_comments(args.tracker, args.issue, token=gh_token)
            allowed, reason = can_trigger_review(
                comments,
                base_sha=args.base_sha,
                head_sha=args.head_sha,
                stale_seconds=args.stale_seconds,
            )
            if not allowed:
                print(json.dumps({"triggered": False, "reason": reason}, ensure_ascii=False))
                return 2

            posted = post_review_comment(
                args.tracker,
                args.issue,
                branch=args.branch,
                base_sha=args.base_sha,
                head_sha=args.head_sha,
                note=args.note,
                token=gh_token,
            )
            posted_id = int(posted["id"])

            # Re-read tracker comments to arbitrate concurrent trigger races.
            try:
                after_comments = fetch_issue_comments(args.tracker, args.issue, token=gh_token)
            except CloudReviewError as exc:
                raise _cleanup_orphan_comment(
                    args.tracker, posted_id, token=gh_token, cause=exc
                ) from None

            won, race_reason = won_trigger_arbitration(
                after_comments,
                posted_comment_id=posted_id,
                base_sha=args.base_sha,
                head_sha=args.head_sha,
                stale_seconds=args.stale_seconds,
            )
            if not won:
                # Best-effort cleanup of our losing duplicate request comment.
                try:
                    delete_issue_comment(args.tracker, posted_id, token=gh_token)
                except CloudReviewError:
                    pass
                print(
                    json.dumps(
                        {"triggered": False, "comment_id": posted_id, "reason": race_reason},
                        ensure_ascii=False,
                    )
                )
                return 2

            try:
                wh = send_webhook(
                    webhook_url=webhook_url,
                    webhook_token=webhook_token,
                    payload=payload,
                    auth_mode=args.auth_mode,
                )
            except CloudReviewError as exc:
                raise _cleanup_orphan_comment(
                    args.tracker, posted_id, token=gh_token, cause=exc
                ) from None

            if not wh["accepted"]:
                raise _cleanup_orphan_comment(
                    args.tracker,
                    posted_id,
                    token=gh_token,
                    cause=CloudReviewError(f"webhook did not accept request (HTTP {wh['status']})"),
                )

            print(
                json.dumps(
                    {
                        "triggered": True,
                        "comment_id": posted_id,
                        "webhook": wh,
                    },
                    ensure_ascii=False,
                )
            )
            return 0

        if args.command == "status":
            validate_positive_int(args.issue, "issue")
            validate_sha40(args.base_sha, "base_sha")
            validate_sha40(args.head_sha, "head_sha")
            gh_token = _resolve_gh_token(args.gh_token_env)
            verify_private_tracker(args.tracker, token=gh_token)
            comments = fetch_issue_comments(args.tracker, args.issue, token=gh_token)
            state = evaluate_review_state(
                comments, base_sha=args.base_sha, head_sha=args.head_sha
            )
            out = {
                "status": state.status,
                "request_comment_id": state.request_comment_id,
                "result_comment_id": state.result_comment_id,
            }
            print(json.dumps(out, ensure_ascii=False))
            return 0 if state.status == "PASS" else 1

    except CloudReviewError as exc:
        print(f"cloud-review: {exc}", file=sys.stderr)
        return 2
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
