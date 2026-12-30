"""Unit tests for tools/review/cloud_review.py (CF-047G cloud review protocol).

All repository names, issue numbers, PR numbers, SHAs, and webhook URLs in this
file are strictly synthetic RFC 2606 / placeholder fixtures.
"""

from __future__ import annotations

import hashlib
import hmac
import io
import json
import os
import unittest
import urllib.error
from contextlib import redirect_stderr, redirect_stdout
from datetime import datetime, timedelta, timezone
from unittest import mock

from tools.review import cloud_review

PUBLIC_REPO = "owner/public-repo"
PRIVATE_TRACKER = "owner/private-tracker"
WEBHOOK_URL = "https://webhook.example.invalid/hook/secret-path-token"
WEBHOOK_HOST = "webhook.example.invalid"
BASE_A = "a" * 40
BASE_B = "b" * 40
HEAD_1 = "1" * 40
HEAD_2 = "2" * 40


def _comment(
    cid: int,
    body: str,
    *,
    minutes_ago: int = 1,
    updated_minutes_ago: int | None = None,
    assoc: str = "OWNER",
    now: datetime | None = None,
    created_at: str | None = None,
    updated_at: str | None = None,
) -> dict:
    ref = now or datetime(2026, 12, 30, 6, 30, 0, tzinfo=timezone.utc)
    c_ts = created_at if created_at is not None else (ref - timedelta(minutes=minutes_ago)).strftime("%Y-%m-%dT%H:%M:%SZ")
    if updated_at is not None:
        u_ts = updated_at
    elif updated_minutes_ago is not None:
        u_ts = (ref - timedelta(minutes=updated_minutes_ago)).strftime("%Y-%m-%dT%H:%M:%SZ")
    else:
        u_ts = c_ts
    return {
        "id": cid,
        "created_at": c_ts,
        "updated_at": u_ts,
        "author_association": assoc,
        "body": body,
    }


def _fake_http_response(payload: object, *, status: int = 200) -> mock.MagicMock:
    resp = mock.MagicMock()
    resp.status = status
    raw = payload if isinstance(payload, bytes) else json.dumps(payload).encode("utf-8")
    resp.read.return_value = raw
    resp.__enter__.return_value = resp
    resp.__exit__.return_value = None
    return resp


class CloudReviewPayloadAndValidationTests(unittest.TestCase):
    def test_build_webhook_payload_strict_schema(self) -> None:
        payload = cloud_review.build_webhook_payload(
            repo=PUBLIC_REPO,
            branch="fix/sample",
            base_sha=BASE_A,
            head_sha=HEAD_1,
            internal_issue=1,
            pr_number=101,
            mode="review",
            initiator="antigravity-cloud",
        )
        self.assertEqual(
            payload,
            {
                "repo": PUBLIC_REPO,
                "branch": "fix/sample",
                "base_sha": BASE_A,
                "head_sha": HEAD_1,
                "internal_issue": 1,
                "pr_number": 101,
                "mode": "review",
                "initiator": "antigravity-cloud",
            },
        )

        probe = cloud_review.build_webhook_payload(
            repo=PUBLIC_REPO,
            branch="fix/sample",
            base_sha=BASE_A,
            head_sha=HEAD_1,
            internal_issue=1,
            pr_number=None,
            mode="probe",
        )
        self.assertNotIn("pr_number", probe)
        self.assertEqual(probe["mode"], "probe")
        self.assertEqual(probe["initiator"], "unknown")

    def test_input_validation_edge_cases(self) -> None:
        bad_calls = [
            {"repo": "bad-repo"},
            {"repo": "owner/.."},
            {"repo": "../other"},
            {"repo": "owner/."},
            {"branch": "feat|pipe"},
            {"branch": "feat\nline"},
            {"branch": "feat space"},
            {"base_sha": "abc123"},
            {"base_sha": "A" * 40},
            {"head_sha": BASE_A, "mode": "review"},
            {"internal_issue": 0},
            {"internal_issue": -5},
            {"internal_issue": True},
            {"pr_number": 0},
            {"pr_number": False},
            {"mode": "approve"},
            {"initiator": ""},
            {"initiator": "   "},
            {"initiator": "bad\nline"},
            {"initiator": "x" * 65},
        ]
        for overrides in bad_calls:
            kwargs = {
                "repo": PUBLIC_REPO,
                "branch": "fix/sample",
                "base_sha": BASE_A,
                "head_sha": HEAD_1,
                "internal_issue": 1,
                "pr_number": 101,
                "mode": "review",
            }
            kwargs.update(overrides)
            with self.subTest(overrides=overrides):
                with self.assertRaises(cloud_review.CloudReviewError):
                    cloud_review.build_webhook_payload(**kwargs)

    def test_auth_headers_bearer_normalization_and_hmac(self) -> None:
        raw = b'{"mode":"probe"}'
        self.assertEqual(
            cloud_review.build_auth_headers("secret-key", raw, auth_mode="bearer"),
            {"Authorization": "Bearer secret-key"},
        )
        self.assertEqual(
            cloud_review.build_auth_headers("bearer secret-key", raw, auth_mode="bearer"),
            {"Authorization": "Bearer secret-key"},
        )
        self.assertEqual(
            cloud_review.build_auth_headers("Bearer   secret-key", raw, auth_mode="bearer"),
            {"Authorization": "Bearer secret-key"},
        )
        # Token that merely starts with "bearer" without whitespace is a raw token.
        self.assertEqual(
            cloud_review.build_auth_headers("bearerToken123", raw, auth_mode="bearer"),
            {"Authorization": "Bearer bearerToken123"},
        )

        h_hmac = cloud_review.build_auth_headers("secret-key", raw, auth_mode="hmac")
        expected = hmac.new(b"secret-key", raw, hashlib.sha256).hexdigest()
        self.assertEqual(h_hmac, {"X-Hub-Signature-256": f"sha256={expected}"})

        for bad_secret in ("", "   ", "Bearer ", "bearer\t", "tok\r\nX-Inject: 1"):
            with self.subTest(bad_secret=bad_secret):
                with self.assertRaises(cloud_review.CloudReviewError):
                    cloud_review.build_auth_headers(bad_secret, raw, auth_mode="bearer")

    def test_webhook_url_validation_and_secret_redaction(self) -> None:
        for bad_url in (
            "http://webhook.example.invalid/secret-path-token",
            "https://user:pass@webhook.example.invalid/secret-path-token",
            "https://webhook.example.invalid/a\r\nX-Bad: 1",
            "https://webhook.example.invalid/has space",
            "",
        ):
            with self.subTest(bad_url=bad_url):
                with self.assertRaises(cloud_review.CloudReviewError) as ctx:
                    cloud_review.validate_webhook_url(bad_url)
                self.assertNotIn("secret-path-token", str(ctx.exception))
                self.assertNotIn("user:pass", str(ctx.exception))


class CloudReviewStateMachineTests(unittest.TestCase):
    def setUp(self) -> None:
        self.now = datetime(2026, 12, 30, 6, 30, 0, tzinfo=timezone.utc)

    def test_pass_with_explicit_range_or_base_label(self) -> None:
        for body in (
            f"[review-result] PASS | {HEAD_1}\n\n提交范围：`{BASE_A}..{HEAD_1}`",
            f"[review-result] PASS | {HEAD_1}\n\n基线 `{BASE_A}`，复审通过。",
            f"[review-result] PASS | {HEAD_1}\n\nbase_sha: {BASE_A}",
        ):
            with self.subTest(body=body):
                comments = [
                    _comment(10, f"[review] fix/x | {BASE_A} | {HEAD_1}", minutes_ago=5, now=self.now),
                    _comment(11, body, minutes_ago=2, now=self.now),
                ]
                state = cloud_review.evaluate_review_state(
                    comments, base_sha=BASE_A, head_sha=HEAD_1, now=self.now
                )
                self.assertEqual(state.status, "PASS")
                self.assertEqual(state.result_comment_id, 11)

    def test_base_shift_race_and_unanchored_verdict_fail_closed(self) -> None:
        # Repro 1a: Slow webhook for BASE_A finishes after BASE_B request is posted.
        race_comments = [
            _comment(10, f"[review] fix/x | {BASE_A} | {HEAD_1}", minutes_ago=10, now=self.now),
            _comment(11, f"[review] fix/x | {BASE_B} | {HEAD_1}", minutes_ago=4, now=self.now),
            _comment(12, f"[review-result] PASS | {HEAD_1}\n\nReviewed base {BASE_A}", minutes_ago=2, now=self.now),
        ]
        self.assertEqual(
            cloud_review.evaluate_review_state(
                race_comments, base_sha=BASE_B, head_sha=HEAD_1, now=self.now
            ).status,
            "PENDING",
        )
        # Repro 1b: Sequential BASE_B verdict must NOT satisfy BASE_A.
        seq_comments = [
            _comment(10, f"[review] fix/x | {BASE_A} | {HEAD_1}", minutes_ago=10, now=self.now),
            _comment(11, f"[review] fix/x | {BASE_B} | {HEAD_1}", minutes_ago=4, now=self.now),
            _comment(12, f"[review-result] PASS | {HEAD_1}\n\n基线 `{BASE_B}`", minutes_ago=2, now=self.now),
        ]
        self.assertEqual(
            cloud_review.evaluate_review_state(
                seq_comments, base_sha=BASE_A, head_sha=HEAD_1, now=self.now
            ).status,
            "PENDING",
        )
        # Unanchored result (no base_sha in body) must NOT be accepted.
        unanchored = [
            _comment(10, f"[review] fix/x | {BASE_A} | {HEAD_1}", minutes_ago=5, now=self.now),
            _comment(11, f"[review-result] PASS | {HEAD_1}\n\nLooks good.", minutes_ago=2, now=self.now),
        ]
        self.assertEqual(
            cloud_review.evaluate_review_state(
                unanchored, base_sha=BASE_A, head_sha=HEAD_1, now=self.now
            ).status,
            "PENDING",
        )

    def test_duplicate_review_does_not_erase_block_and_conflict_fails_closed(self) -> None:
        # Repro 2: Duplicate [review] after BLOCK must stay BLOCK.
        dup_after_block = [
            _comment(10, f"[review] fix/x | {BASE_A} | {HEAD_1}", minutes_ago=12, now=self.now),
            _comment(11, f"[review-result] BLOCK | {HEAD_1}\n\n基线 `{BASE_A}`", minutes_ago=10, now=self.now),
            _comment(12, f"[review] fix/x | {BASE_A} | {HEAD_1}", minutes_ago=1, now=self.now),
        ]
        self.assertEqual(
            cloud_review.evaluate_review_state(
                dup_after_block, base_sha=BASE_A, head_sha=HEAD_1, now=self.now
            ).status,
            "BLOCK",
        )
        ok, _ = cloud_review.can_trigger_review(
            dup_after_block, base_sha=BASE_A, head_sha=HEAD_1, now=self.now
        )
        self.assertFalse(ok)

        # Repro 3: Conflicting BLOCK + PASS for same pair resolves to CONFLICT.
        conflict = [
            _comment(10, f"[review] fix/x | {BASE_A} | {HEAD_1}", minutes_ago=12, now=self.now),
            _comment(11, f"[review-result] BLOCK | {HEAD_1}\n\n基线 `{BASE_A}`", minutes_ago=8, now=self.now),
            _comment(12, f"[review-result] PASS | {HEAD_1}\n\n基线 `{BASE_A}`", minutes_ago=2, now=self.now),
        ]
        self.assertEqual(
            cloud_review.evaluate_review_state(
                conflict, base_sha=BASE_A, head_sha=HEAD_1, now=self.now
            ).status,
            "CONFLICT",
        )
        ok_conflict, reason_conflict = cloud_review.can_trigger_review(
            conflict, base_sha=BASE_A, head_sha=HEAD_1, now=self.now
        )
        self.assertFalse(ok_conflict)
        self.assertIn("conflicting", reason_conflict)

    def test_edited_untrusted_unicode_separator_orphan_and_ordering_cases(self) -> None:
        # Edited [review-result] (updated_at != created_at) must be rejected.
        edited = [
            _comment(10, f"[review] fix/x | {BASE_A} | {HEAD_1}", minutes_ago=5, now=self.now),
            _comment(
                11,
                f"[review-result] PASS | {HEAD_1}\n\n基线 `{BASE_A}`",
                minutes_ago=3,
                updated_minutes_ago=1,
                now=self.now,
            ),
        ]
        self.assertEqual(
            cloud_review.evaluate_review_state(edited, base_sha=BASE_A, head_sha=HEAD_1).status,
            "PENDING",
        )

        # Untrusted author ignored.
        untrusted = [
            _comment(10, f"[review] fix/x | {BASE_A} | {HEAD_1}", minutes_ago=5, now=self.now),
            _comment(
                11,
                f"[review-result] PASS | {HEAD_1}\n\n基线 `{BASE_A}`",
                minutes_ago=2,
                assoc="NONE",
                now=self.now,
            ),
        ]
        self.assertEqual(
            cloud_review.evaluate_review_state(untrusted, base_sha=BASE_A, head_sha=HEAD_1).status,
            "PENDING",
        )

        # Unicode line-separator spoofing (\u2028) rejected.
        spoofed = [
            _comment(10, f"[review] fix/x | {BASE_A} | {HEAD_1}", minutes_ago=5, now=self.now),
            _comment(
                11,
                f"[review-result] PASS | {HEAD_1}\u2028NOT APPROVED\n基线 `{BASE_A}`",
                minutes_ago=2,
                now=self.now,
            ),
        ]
        self.assertEqual(
            cloud_review.evaluate_review_state(spoofed, base_sha=BASE_A, head_sha=HEAD_1).status,
            "PENDING",
        )

        # Orphan [review-result] before any matching [review] returns MISSING.
        orphan = [
            _comment(9, f"[review-result] PASS | {HEAD_1}\n\n基线 `{BASE_A}`", minutes_ago=10, now=self.now),
        ]
        self.assertEqual(
            cloud_review.evaluate_review_state(orphan, base_sha=BASE_A, head_sha=HEAD_1).status,
            "MISSING",
        )

        # Out-of-order array & same-second (created_at, id) tie-breaking.
        same_ts = "2026-12-30T06:25:00Z"
        unordered = [
            _comment(20, f"[review-result] PASS | {HEAD_1}\n\n基线 `{BASE_A}`", created_at=same_ts, updated_at=same_ts),
            _comment(19, f"[review] fix/x | {BASE_A} | {HEAD_1}", created_at=same_ts, updated_at=same_ts),
            _comment(21, f"[review-result] BLOCK | {HEAD_2}\n\n基线 `{BASE_A}`", created_at=same_ts, updated_at=same_ts),
        ]
        self.assertEqual(
            cloud_review.evaluate_review_state(unordered, base_sha=BASE_A, head_sha=HEAD_1).status,
            "PASS",
        )

    def test_dedup_stale_seconds_and_missing_timestamp_fail_closed(self) -> None:
        in_flight = [
            _comment(10, f"[review] fix/x | {BASE_A} | {HEAD_1}", minutes_ago=3, now=self.now),
        ]
        with self.assertRaises(cloud_review.CloudReviewError):
            cloud_review.can_trigger_review(in_flight, base_sha=BASE_A, head_sha=HEAD_1, stale_seconds=0, now=self.now)
        with self.assertRaises(cloud_review.CloudReviewError):
            cloud_review.can_trigger_review(in_flight, base_sha=BASE_A, head_sha=HEAD_1, stale_seconds=-10, now=self.now)

        # Missing created_at on pending request fails closed.
        with mock.patch.object(
            cloud_review,
            "evaluate_review_state",
            return_value=cloud_review.ReviewState(status="PENDING", request_comment_id=10, request_created_at=None),
        ):
            ok, reason = cloud_review.can_trigger_review([], base_sha=BASE_A, head_sha=HEAD_1, now=self.now)
            self.assertFalse(ok)
            self.assertIn("timestamp", reason)

        # Concurrent trigger arbitration: earliest active comment wins.
        race = [
            _comment(100, f"[review] fix/x | {BASE_A} | {HEAD_1}", minutes_ago=1, now=self.now),
            _comment(101, f"[review] fix/x | {BASE_A} | {HEAD_1}", minutes_ago=1, now=self.now),
        ]
        won_first, _ = cloud_review.won_trigger_arbitration(
            race, posted_comment_id=100, base_sha=BASE_A, head_sha=HEAD_1, now=self.now
        )
        won_second, reason_second = cloud_review.won_trigger_arbitration(
            race, posted_comment_id=101, base_sha=BASE_A, head_sha=HEAD_1, now=self.now
        )
        self.assertTrue(won_first)
        self.assertFalse(won_second)
        self.assertIn("100", reason_second)


class CloudReviewHttpAndCliTests(unittest.TestCase):
    def test_send_webhook_blocks_redirects_and_redacts_secrets(self) -> None:
        payload = cloud_review.build_webhook_payload(
            repo=PUBLIC_REPO,
            branch="fix/x",
            base_sha=BASE_A,
            head_sha=HEAD_1,
            internal_issue=1,
            pr_number=101,
            mode="probe",
        )
        fake_opener = mock.MagicMock()
        fake_opener.open.return_value = _fake_http_response({"success": True, "runUuid": "probe-123"})

        with mock.patch("urllib.request.build_opener", return_value=fake_opener):
            result = cloud_review.send_webhook(
                webhook_url=WEBHOOK_URL,
                webhook_token="secret-tok",
                payload=payload,
            )
        self.assertTrue(result["accepted"])
        self.assertFalse(result["review_passed"])
        self.assertEqual(result["host"], WEBHOOK_HOST)
        self.assertEqual(result["run_uuid"], "probe-123")
        self.assertNotIn("secret-path-token", json.dumps(result))
        self.assertNotIn("secret-tok", json.dumps(result))

        # Direct test of _NoRedirectHandler refusing 301/302/307/308.
        handler = cloud_review._NoRedirectHandler()
        for code in (301, 302, 307, 308):
            with self.assertRaises(cloud_review.CloudReviewError):
                handler.redirect_request(None, None, code, "Found", {}, "https://evil.example.invalid/")

        # HTTP error redacts secret path & token.
        err_opener = mock.MagicMock()
        err_opener.open.side_effect = urllib.error.HTTPError(
            WEBHOOK_URL, 401, "Unauthorized", {}, None
        )
        with mock.patch("urllib.request.build_opener", return_value=err_opener):
            with self.assertRaises(cloud_review.CloudReviewError) as ctx:
                cloud_review.send_webhook(
                    webhook_url=WEBHOOK_URL,
                    webhook_token="secret-tok",
                    payload=payload,
                )
        self.assertIn("401", str(ctx.exception))
        self.assertNotIn("secret-path-token", str(ctx.exception))
        self.assertNotIn("secret-tok", str(ctx.exception))

    def test_github_api_pagination_sanitized_errors_and_private_tracker_check(self) -> None:
        # Pagination across 2 pages (100 + 2 comments).
        page1 = [_comment(i, "hi") for i in range(1, 101)]
        page2 = [_comment(101, "hi"), _comment(102, "hi")]
        fake_opener = mock.MagicMock()
        fake_opener.open.side_effect = [
            _fake_http_response(page1),
            _fake_http_response(page2),
        ]
        with mock.patch("urllib.request.build_opener", return_value=fake_opener):
            all_comments = cloud_review.fetch_issue_comments(PRIVATE_TRACKER, 1, token="gh-tok")
        self.assertEqual(len(all_comments), 102)

        # Non-list response raises CloudReviewError (fail closed, never []).
        bad_opener = mock.MagicMock()
        bad_opener.open.return_value = _fake_http_response({"message": "unexpected"})
        with mock.patch("urllib.request.build_opener", return_value=bad_opener):
            with self.assertRaises(cloud_review.CloudReviewError):
                cloud_review.fetch_issue_comments(PRIVATE_TRACKER, 1, token="gh-tok")

        # Network / JSON errors never leak private tracker URL or token.
        net_opener = mock.MagicMock()
        net_opener.open.side_effect = urllib.error.URLError("dns failed for secret-tracker")
        with mock.patch("urllib.request.build_opener", return_value=net_opener):
            with self.assertRaises(cloud_review.CloudReviewError) as ctx:
                cloud_review.fetch_issue_comments(PRIVATE_TRACKER, 1, token="gh-secret-tok")
        self.assertNotIn(PRIVATE_TRACKER, str(ctx.exception))
        self.assertNotIn("gh-secret-tok", str(ctx.exception))

        # Private tracker verification rejects public repo & same-as-public repo.
        with self.assertRaises(cloud_review.CloudReviewError):
            cloud_review.verify_private_tracker(PUBLIC_REPO, token="gh-tok", public_repo=PUBLIC_REPO)

        pub_opener = mock.MagicMock()
        pub_opener.open.return_value = _fake_http_response({"full_name": PRIVATE_TRACKER, "private": False})
        with mock.patch("urllib.request.build_opener", return_value=pub_opener):
            with self.assertRaises(cloud_review.CloudReviewError):
                cloud_review.verify_private_tracker(PRIVATE_TRACKER, token="gh-tok", public_repo=PUBLIC_REPO)

    def test_cli_request_preflight_blocks_before_posting_and_reports_comment_id_on_webhook_failure(self) -> None:
        # Missing webhook URL fails BEFORE posting any comment.
        with (
            mock.patch.dict(os.environ, {"GH_PROJECTS_TOKEN": "gh-tok"}, clear=True),
            mock.patch.object(cloud_review, "post_review_comment") as m_post,
            redirect_stderr(io.StringIO()),
        ):
            rc = cloud_review.main([
                "request",
                "--repo", PUBLIC_REPO,
                "--tracker", PRIVATE_TRACKER,
                "--branch", "fix/x",
                "--base-sha", BASE_A,
                "--head-sha", HEAD_1,
                "--issue", "1",
            ])
        self.assertEqual(rc, 2)
        m_post.assert_not_called()

        # Webhook failure after posting cleans up orphan comment so immediate retry is not locked out.
        now_iso = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        posted_comment = {
            "id": 777,
            "created_at": now_iso,
            "updated_at": now_iso,
            "author_association": "OWNER",
            "body": f"[review] fix/x | {BASE_A} | {HEAD_1}",
        }
        err_buf = io.StringIO()
        with (
            mock.patch.dict(
                os.environ,
                {
                    "GH_PROJECTS_TOKEN": "gh-tok",
                    "GROK_REVIEW_WEBHOOK_URL": WEBHOOK_URL,
                    "GROK_REVIEW_WEBHOOK_TOKEN": "wh-tok",
                },
                clear=True,
            ),
            mock.patch.object(cloud_review, "verify_private_tracker"),
            mock.patch.object(cloud_review, "fetch_issue_comments", side_effect=[[], [posted_comment]]),
            mock.patch.object(cloud_review, "post_review_comment", return_value=posted_comment),
            mock.patch.object(cloud_review, "delete_issue_comment") as m_delete,
            mock.patch.object(
                cloud_review,
                "send_webhook",
                side_effect=cloud_review.CloudReviewError("webhook rejected request with HTTP 500 at host webhook.example.invalid"),
            ),
            redirect_stderr(err_buf),
        ):
            rc = cloud_review.main([
                "request",
                "--repo", PUBLIC_REPO,
                "--tracker", PRIVATE_TRACKER,
                "--branch", "fix/x",
                "--base-sha", BASE_A,
                "--head-sha", HEAD_1,
                "--issue", "1",
            ])
        self.assertEqual(rc, 2)
        m_delete.assert_called_once_with(PRIVATE_TRACKER, 777, token="gh-tok")
        self.assertIn("777", err_buf.getvalue())
        self.assertIn("cleaned up orphan", err_buf.getvalue())

        # Post-comment read-back failure also cleans up orphan comment and reports comment_id if cleanup fails.
        err_buf2 = io.StringIO()
        with (
            mock.patch.dict(
                os.environ,
                {
                    "GH_PROJECTS_TOKEN": "gh-tok",
                    "GROK_REVIEW_WEBHOOK_URL": WEBHOOK_URL,
                    "GROK_REVIEW_WEBHOOK_TOKEN": "wh-tok",
                },
                clear=True,
            ),
            mock.patch.object(cloud_review, "verify_private_tracker"),
            mock.patch.object(
                cloud_review,
                "fetch_issue_comments",
                side_effect=[[], cloud_review.CloudReviewError("GitHub API returned HTTP 502")],
            ),
            mock.patch.object(cloud_review, "post_review_comment", return_value=posted_comment),
            mock.patch.object(
                cloud_review,
                "delete_issue_comment",
                side_effect=cloud_review.CloudReviewError("GitHub API returned HTTP 403"),
            ) as m_delete2,
            redirect_stderr(err_buf2),
        ):
            rc2 = cloud_review.main([
                "request",
                "--repo", PUBLIC_REPO,
                "--tracker", PRIVATE_TRACKER,
                "--branch", "fix/x",
                "--base-sha", BASE_A,
                "--head-sha", HEAD_1,
                "--issue", "1",
            ])
        self.assertEqual(rc2, 2)
        m_delete2.assert_called_once_with(PRIVATE_TRACKER, 777, token="gh-tok")
        self.assertIn("777", err_buf2.getvalue())
        self.assertIn("cleanup failed", err_buf2.getvalue())

    def test_header_scoped_base_binding_markdown_labels_and_fail_closed_block(self) -> None:
        now = datetime(2026, 12, 30, 6, 30, 0, tzinfo=timezone.utc)
        # 1. Markdown bold/backtick labels in header must be recognized.
        for header_body in (
            f"[review-result] PASS | {HEAD_1}\n\n- **基线**：`{BASE_A}`\n- 通过。",
            f"[review-result] BLOCK | {HEAD_1}\n\n- `base_sha`: `{BASE_A}`\n\n### 阻断问题清单\n相对前序基线 `{BASE_B}` 新增缺陷。",
            (
                f"[review-result] BLOCK | {HEAD_1}\n\n"
                f"### 审查范围\n- 提交范围：`{BASE_A}..{HEAD_1}`\n\n"
                f"### 阻断问题清单\n用例中的 `base_sha` 示例 `{BASE_B}` 会误判。\n"
                f"```text\nbase_sha: {BASE_B}\n```"
            ),
        ):
            expected = "PASS" if header_body.startswith("[review-result] PASS") else "BLOCK"
            with self.subTest(expected=expected, header_body=header_body[:60]):
                comments = [
                    _comment(10, f"[review] fix/x | {BASE_A} | {HEAD_1}", minutes_ago=5, now=now),
                    _comment(11, header_body, minutes_ago=2, now=now),
                ]
                state = cloud_review.evaluate_review_state(
                    comments, base_sha=BASE_A, head_sha=HEAD_1, now=now
                )
                self.assertEqual(state.status, expected)

        # 2. Ambiguous multi-base header or unanchored BLOCK must fail closed as CONFLICT (never dropped).
        ambiguous = [
            _comment(10, f"[review] fix/x | {BASE_A} | {HEAD_1}", minutes_ago=5, now=now),
            _comment(11, f"[review-result] BLOCK | {HEAD_1}\n\n基线 `{BASE_A}` 与基线 `{BASE_B}`", minutes_ago=2, now=now),
        ]
        self.assertEqual(
            cloud_review.evaluate_review_state(ambiguous, base_sha=BASE_A, head_sha=HEAD_1, now=now).status,
            "CONFLICT",
        )
        unanchored_block = [
            _comment(10, f"[review] fix/x | {BASE_A} | {HEAD_1}", minutes_ago=5, now=now),
            _comment(11, f"[review-result] BLOCK | {HEAD_1}\n\n发现阻断缺陷但未写基线。", minutes_ago=2, now=now),
        ]
        self.assertEqual(
            cloud_review.evaluate_review_state(unanchored_block, base_sha=BASE_A, head_sha=HEAD_1, now=now).status,
            "CONFLICT",
        )

    def test_error_receipt_allows_immediate_retry_and_arbitration(self) -> None:
        now = datetime(2026, 12, 30, 6, 30, 0, tzinfo=timezone.utc)
        after_error = [
            _comment(10, f"[review] fix/x | {BASE_A} | {HEAD_1}", minutes_ago=2, now=now),
            _comment(11, f"[review-result] ERROR | {HEAD_1}\n\n基线 `{BASE_A}`，拉取差异超时。", minutes_ago=1, now=now),
        ]
        state = cloud_review.evaluate_review_state(after_error, base_sha=BASE_A, head_sha=HEAD_1, now=now)
        self.assertEqual(state.status, "ERROR")
        self.assertEqual(state.result_comment_id, 11)

        # ERROR allows immediate retry without waiting 8 minutes.
        ok, reason = cloud_review.can_trigger_review(after_error, base_sha=BASE_A, head_sha=HEAD_1, now=now)
        self.assertTrue(ok)
        self.assertIn("ERROR", reason)

        # A fresh retry comment posted right after ERROR wins arbitration over old comment 10 and returns to PENDING.
        retried = after_error + [
            _comment(12, f"[review] fix/x | {BASE_A} | {HEAD_1}", minutes_ago=0, now=now),
        ]
        won, _ = cloud_review.won_trigger_arbitration(
            retried, posted_comment_id=12, base_sha=BASE_A, head_sha=HEAD_1, now=now
        )
        self.assertTrue(won)
        self.assertEqual(
            cloud_review.evaluate_review_state(retried, base_sha=BASE_A, head_sha=HEAD_1, now=now).status,
            "PENDING",
        )

        # CLI status exits 1 on ERROR and prints status=ERROR.
        out_buf = io.StringIO()
        with (
            mock.patch.dict(os.environ, {"GH_PROJECTS_TOKEN": "gh-tok"}, clear=True),
            mock.patch.object(cloud_review, "verify_private_tracker"),
            mock.patch.object(cloud_review, "fetch_issue_comments", return_value=after_error),
            redirect_stdout(out_buf),
        ):
            rc = cloud_review.main([
                "status",
                "--tracker", PRIVATE_TRACKER,
                "--issue", "1",
                "--base-sha", BASE_A,
                "--head-sha", HEAD_1,
            ])
        self.assertEqual(rc, 1)
        self.assertEqual(json.loads(out_buf.getvalue())["status"], "ERROR")

    def test_cli_status_and_probe_exit_codes(self) -> None:
        comments_pass = [
            _comment(10, f"[review] fix/x | {BASE_A} | {HEAD_1}", minutes_ago=5),
            _comment(11, f"[review-result] PASS | {HEAD_1}\n\n基线 `{BASE_A}`", minutes_ago=2),
        ]
        out_buf = io.StringIO()
        with (
            mock.patch.dict(os.environ, {"GH_PROJECTS_TOKEN": "gh-tok"}, clear=True),
            mock.patch.object(cloud_review, "verify_private_tracker"),
            mock.patch.object(cloud_review, "fetch_issue_comments", return_value=comments_pass),
            redirect_stdout(out_buf),
        ):
            rc = cloud_review.main([
                "status",
                "--tracker", PRIVATE_TRACKER,
                "--issue", "1",
                "--base-sha", BASE_A,
                "--head-sha", HEAD_1,
            ])
        self.assertEqual(rc, 0)
        self.assertEqual(json.loads(out_buf.getvalue())["status"], "PASS")

        # Probe CLI returns 0 on acceptance, emits review_passed=False, and forwards --initiator / env fallback.
        probe_out = io.StringIO()
        captured_payloads = []

        def _fake_send(**kwargs):
            captured_payloads.append(kwargs["payload"])
            return {
                "accepted": True,
                "status": 200,
                "host": WEBHOOK_HOST,
                "mode": "probe",
                "run_uuid": "probe-1",
                "review_passed": False,
            }

        with (
            mock.patch.dict(
                os.environ,
                {
                    "GROK_REVIEW_WEBHOOK_URL": WEBHOOK_URL,
                    "GROK_REVIEW_WEBHOOK_TOKEN": "wh-tok",
                    "GROK_REVIEW_INITIATOR": "codex-cloud",
                },
                clear=True,
            ),
            mock.patch.object(cloud_review, "send_webhook", side_effect=_fake_send),
            redirect_stdout(probe_out),
        ):
            rc_probe = cloud_review.main([
                "probe",
                "--repo", PUBLIC_REPO,
                "--branch", "fix/x",
                "--base-sha", BASE_A,
                "--head-sha", HEAD_1,
                "--issue", "1",
                "--initiator", "antigravity-cloud",
            ])
            rc_env = cloud_review.main([
                "probe",
                "--repo", PUBLIC_REPO,
                "--branch", "fix/x",
                "--base-sha", BASE_A,
                "--head-sha", HEAD_1,
                "--issue", "1",
            ])
        self.assertEqual(rc_probe, 0)
        self.assertEqual(rc_env, 0)
        self.assertEqual(captured_payloads[0]["initiator"], "antigravity-cloud")
        self.assertEqual(captured_payloads[1]["initiator"], "codex-cloud")
        self.assertFalse(json.loads(probe_out.getvalue().splitlines()[0])["review_passed"])


if __name__ == "__main__":
    unittest.main()
