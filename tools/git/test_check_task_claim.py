"""Regression tests for the private project claim preflight. No network."""
import json
import io
from pathlib import Path
import subprocess
import unittest
from unittest.mock import patch

if __package__:
    from . import check_task_claim as check
else:
    import check_task_claim as check


class MacSupplement(unittest.TestCase):
    def setUp(self):
        self.base, self.head = "a" * 40, "b" * 40
        self.pr = dict(headRefName="fix/a", headRefOid=self.head, baseRefName="main",
                       baseRefOid=self.base, isCrossRepository=False)
        self.handoff = note(20, f"[mac-ppt] PASS | {self.base} | {self.head} | " + "c" * 64)

    def test_enqueue_always_checks_exact_pr_before_accepting_any_evidence(self):
        for platform in ("linux", "darwin"):
            with patch.object(check.sys, "platform", platform), patch.object(check, "run") as run:
                for prs in ([], [dict(self.pr, headRefOid="d" * 40)], [dict(self.pr, headRefName="other")],
                            [dict(self.pr, baseRefName="release")], [dict(self.pr, baseRefOid="e" * 40)],
                            [dict(self.pr, isCrossRepository=True)], [self.pr, self.pr]):
                    with self.subTest(platform=platform, prs=prs), self.assertRaises(check.Conflict):
                        check.mac_supplement(prs, "fix/a", [self.handoff], self.base, self.head, stage="enqueue")
                with self.assertRaises(check.Conflict):
                    check.mac_supplement([], "fix/a", [], self.base, self.base, stage="enqueue")
                run.assert_not_called()

    def test_mac_unavailable_allows_only_handoff_push(self):
        with patch.object(check.sys, "platform", "darwin"), patch.object(check, "run", return_value="required") as run:
            check.mac_supplement([], "fix/a", [], self.base, self.head, stage="push", mac_unavailable=True)
            with self.assertRaises(check.Conflict):
                check.mac_supplement([self.pr], "fix/a", [], self.base, self.head,
                                     stage="enqueue", mac_unavailable=True)
            check.mac_supplement([self.pr], "fix/a", [self.handoff], self.base, self.head, stage="enqueue")
            self.assertTrue(all("--scope-only" in c.args for c in run.call_args_list))
            run.side_effect = ["required", subprocess.CalledProcessError(1, "local")]
            with self.assertRaises(check.Conflict):
                check.mac_supplement([self.pr], "fix/a", [], self.base, self.head, stage="enqueue")

    def test_no_candidate_or_no_scope_does_not_request_a_runner(self):
        with patch.object(check, "run", return_value="unaffected") as runner:
            check.mac_supplement([], 'fix/a', [], 'a'*40, 'a'*40)
            runner.assert_not_called()
            check.mac_supplement([self.pr], "fix/a", [], self.base, self.head, stage="enqueue")
            self.assertEqual(runner.call_count, 1)
            self.assertIn("--scope-only", runner.call_args.args)

    def test_enqueue_cli_uses_only_this_issues_handoff(self):
        args = ["--tracker", "o/t", "--project", "3", "--issue", "1", "--actor", "codex",
                "--stage", "enqueue"]
        project = dict(owner={"login": "o"}, number=3, public=False, closed=False)
        row = dict(project=project, isArchived=False, fieldValueByName={"name": "In Progress"})
        board = dict(nodes=[row], pageInfo={"hasNextPage": False})
        for issue, expected in [(2, 1), (1, 0)]:
            handoff = note(20, self.handoff["body"], issue)
            replies = ['{"private": true, "full_name": "o/t"}', "fix/a", json.dumps([self.pr]),
                       self.base, self.head, "required"]
            with patch.object(check.sys, "platform", "linux"), patch.object(check, "run", side_effect=replies) as run, \
                    patch.object(check, "pages", side_effect=[[card(1)], [FIRST, handoff], []]), \
                    patch.object(check, "project_items", return_value=board), \
                    patch.object(check, "changed_paths", return_value={"src/x.py"}), \
                    patch("sys.stdout", new_callable=io.StringIO), patch("sys.stderr", new_callable=io.StringIO):
                self.assertEqual(check.main(args), expected)
                self.assertIn("baseRefOid", run.call_args_list[2].args[-1].split(","))
                self.assertIn("--scope-only", run.call_args.args)

    def test_reject_fork_and_stale_private_receipt(self):
        base, head, pr, note = self.base, self.head, self.pr, self.handoff
        with patch.object(check.sys, 'platform', 'linux'), patch.object(check, 'run', return_value='required') as runner:
            for notes in ([], [dict(note, author_association='NONE')], [dict(note, updated_at='later')],
                          [dict(note, body=note['body'].replace(head, 'd'*40))],
                          [dict(note, body=note['body'].replace(base, 'e'*40))]):
                with self.assertRaises(check.Conflict):
                    check.mac_supplement([pr], 'fix/a', notes, base, head, stage='enqueue')
            check.mac_supplement([pr], 'fix/a', [note], base, head, stage='enqueue')
            check.mac_supplement([], 'fix/a', [], base, head, stage='push')
            with self.assertRaises(check.Conflict):
                check.mac_supplement([dict(pr, isCrossRepository=True)], 'fix/a', [note], base, head)
            self.assertTrue(all("--scope-only" in c.args for c in runner.call_args_list))

    def test_windows_handoff_first_line_can_end_in_cr(self):
        with patch.object(check.sys, "platform", "linux"), patch.object(check, "run", return_value="required"):
            for ending in ("\r", "\r\nsource", "\nsource"):
                note = dict(self.handoff, body=self.handoff["body"] + ending)
                check.mac_supplement([self.pr], "fix/a", [note], self.base, self.head, stage="enqueue")
            for suffix in (" extra\r", "\rtrailing", "0\r"):
                note = dict(self.handoff, body=self.handoff["body"] + suffix)
                with self.assertRaises(check.Conflict):
                    check.mac_supplement([self.pr], "fix/a", [note], self.base, self.head, stage="enqueue")

    def test_claim_entry_paths_are_independent_of_working_directory(self):
        with patch.object(check.sys, "platform", "darwin"), patch.object(check, "run", return_value="required") as run:
            check.mac_supplement([], "fix/a", [], self.base, self.head)
            self.assertEqual(len(run.call_args_list), 2)
            for call in run.call_args_list:
                self.assertEqual(Path(call.args[2]), Path(check.__file__).resolve().parents[1] / "qa/local_dense_ppt.py")

    def test_mac_verifies_only_never_executes_checks(self):
        with patch.object(check.sys, 'platform', 'darwin'), patch.object(check, 'run', return_value='required') as run:
            check.mac_supplement([], 'fix/a', [], 'a'*40, 'b'*40)
            self.assertIn('--verify-only', run.call_args.args)
            check.mac_supplement([self.pr], 'fix/a', [], self.base, self.head, stage='enqueue')
            self.assertIn('--verify-only', run.call_args.args)
            run.side_effect = ["required", subprocess.CalledProcessError(1, 'local')]
            with self.assertRaises(check.Conflict):
                check.mac_supplement([], 'fix/a', [], 'a'*40, 'b'*40)


def card(number, owner="codex", **kw):
    return dict(number=number, state="open", labels=[{"name": "owner:" + owner}], **kw)


def note(uid, text, number=1, **kw):
    return dict(id=uid, body=text, issue_url=f"https://api.github.com/repos/o/t/issues/{number}",
                author_association="OWNER", created_at="t", updated_at="t", **kw)


FIRST = note(10, "[claim] codex | fix/a | src/x.py, docs/a.md\n\nDetails")
SECOND = note(12, "[claim] antigravity | fix/b | src/y.py")
END = note(13, "[release] codex | fix/a | ready for handoff")


class ClaimTests(unittest.TestCase):
    def verify(self, events, issues=None, paths=("src/x.py",), actor="codex", branch="fix/a"):
        return check.verify(issues if issues is not None else [card(1, actor)],
                            events, 1, actor, branch, paths)

    def blocked(self, events, **kwargs):
        with self.assertRaises(check.Conflict):
            self.verify(events, **kwargs)

    def test_oldest_claim_wins_even_if_replies_return_out_of_order(self):
        self.verify([SECOND, FIRST])
        self.blocked([FIRST, SECOND], actor="antigravity", branch="fix/b", paths=())

    def test_handoff_needs_release_and_new_claim(self):
        self.blocked([FIRST, SECOND, END], actor="antigravity", branch="fix/b", paths=())
        self.verify([FIRST, SECOND, END, dict(SECOND, id=14)],
                    actor="antigravity", branch="fix/b", paths=("src/y.py",))
        self.verify([FIRST, note(11, "[release] codex | fix/other | wrong")])

    def test_fresh_claim_requires_live_issue_unique_label_and_matching_branch(self):
        for issues in ([], [dict(card(1), state="closed")], [card(1, "antigravity")],
                       [dict(card(1), labels=[])], [card(1, pull_request={})],
                       [dict(card(1), labels=card(1)["labels"] + card(1, "other")["labels"])]):
            self.blocked([FIRST], issues=issues)
        self.blocked([FIRST], branch="fix/b")
        self.blocked([])

    def test_untrusted_or_edited_comments_cannot_transfer_ownership(self):
        self.verify([FIRST, dict(END, author_association="NONE")])
        self.blocked([dict(FIRST, updated_at="later")])
        self.blocked([dict(FIRST, author_association="NONE")])
        self.blocked([note(10, "[claim] codex | fix/a | ../secret")], paths=())

    def test_two_issues_can_run_independently_but_not_share_a_file_or_branch(self):
        issues = [card(1), card(2, "antigravity")]
        self.verify([FIRST, note(8, SECOND["body"], 2)], issues)
        for branch, path in [("fix/b", "SRC/X.py"), ("fix/a", "src/y.py")]:
            other = note(8, f"[claim] antigravity | {branch} | {path}", 2)
            self.blocked([FIRST, other], issues=issues, paths=())
            self.verify([FIRST, dict(other, id=20)], issues)
            released = [FIRST, other, note(15, f"[release] antigravity | {branch} | done", 2)]
            self.blocked(released, issues=issues)
            self.verify([*released, dict(FIRST, id=16)], issues)

    def test_losing_a_race_cannot_block_a_third_issue(self):
        issues = [card(1), card(2, "antigravity"), card(3, "other")]
        held = note(4, "[claim] other | fix/c | src/held.py", 3)
        rejected = note(5, "[claim] antigravity | fix/b | src/held.py, src/x.py", 2)
        self.verify([held, rejected, FIRST], issues)

    def test_closing_a_card_does_not_turn_a_rejected_claim_into_a_grant(self):
        closed = dict(card(2, "antigravity"), state="closed", closed_at="u")
        prior = note(5, "[claim] antigravity | fix/b | src/x.py", 2)
        done = note(11, "[release] antigravity | fix/b | merged", 2)
        self.blocked([prior, FIRST, done], issues=[card(1), closed])
        again = dict(FIRST, id=12, created_at="v", updated_at="v")
        self.verify([prior, FIRST, done, again], [card(1), closed])

    def test_reopen_cannot_displace_a_later_owner_or_revive_an_old_claim(self):
        prior = note(5, "[claim] antigravity | fix/b | src/x.py", 2)
        later = dict(FIRST, created_at="v", updated_at="v")
        old = card(2, "antigravity", transitions=[("u", "closed"), ("w", "reopened")])
        self.verify([prior, later], [card(1), old])
        self.blocked([FIRST], issues=[card(1, transitions=old["transitions"])])
        self.verify([dict(FIRST, created_at="x", updated_at="x")],
                    issues=[card(1, transitions=old["transitions"])])
        self.blocked([dict(FIRST, created_at="w", updated_at="w")],
                     issues=[card(1, transitions=old["transitions"])])

    def test_claim_while_closed_does_not_block_another_branch(self):
        prior = note(5, "[claim] antigravity | fix/b | src/x.py", 2)
        old = card(2, "antigravity", transitions=[("s", "closed"), ("w", "reopened")])
        self.verify([prior, FIRST], [card(1), old])

    def test_inconsistent_reopen_snapshot_cannot_give_the_file_away(self):
        old = card(2, "antigravity", transitions=[("s", "closed")])
        prior = dict(note(5, "[claim] antigravity | fix/b | src/x.py", 2),
                     created_at="r", updated_at="r")
        self.blocked([prior, FIRST], issues=[card(1), old])

    def test_paths_are_repo_relative_even_in_a_subdirectory(self):
        import os
        import tempfile
        from pathlib import Path
        with tempfile.TemporaryDirectory() as work:
            top = Path(work)
            sub = top / "sub"
            sub.mkdir()
            def git(*args):
                return subprocess.check_call(["git", *args], cwd=top)
            git("init", "-q")
            git("-c", "user.name=Synthetic", "-c", "user.email=test@example.invalid",
                "commit", "-q", "--allow-empty", "-m", "initial")
            git("update-ref", "refs/remotes/origin/main", "HEAD")
            (top / "outside.py").touch()
            (sub / "inside.py").touch()
            previous = os.getcwd()
            try:
                os.chdir(sub)
                self.assertEqual(check.changed_paths(), {"outside.py", "sub/inside.py"})
            finally:
                os.chdir(previous)

    def test_incomplete_issue_snapshot_is_not_enough_for_a_grant(self):
        self.blocked([FIRST], issues=[dict(card(1), comments=2)])

    def test_bad_record_is_local_to_its_issue_and_can_be_replaced(self):
        bad = note(3, "[claim] codex | fix/a | src/*")
        issues = [card(1), card(2)]
        self.verify([dict(bad, issue_url=bad["issue_url"][:-1] + "2"), FIRST], issues)
        self.blocked([bad], paths=())
        self.verify([bad, dict(END, id=6), FIRST])

    def test_scope_growth_stops_before_push(self):
        self.blocked([FIRST], paths=("src/x.py", "src/new.py"))
        self.verify([FIRST], paths=())

    def test_paginated_comments_including_later_release(self):
        with patch.object(check, "run", return_value=json.dumps(FIRST) + "\n" + json.dumps(END)) as mock:
            events = check.pages("o/t", "issues/comments")
        self.assertIn("--paginate", mock.call_args.args)
        self.blocked(events)

    def test_other_pr_including_same_branch_on_a_fork(self):
        pr = dict(number=9, headRefName="fix/a", isCrossRepository=False, isDraft=False,
                  files=[{"path": "src/x.py"}], changedFiles=1)
        for changed in (dict(pr, headRefName="fix/b"), dict(pr, isCrossRepository=True),
                        dict(pr, headRefName="other", changedFiles=2)):
            with self.assertRaises(check.Conflict):
                check.check_prs([changed], "fix/a", {"src/x.py"})
        check.check_prs([pr], "fix/a", {"src/x.py"})
        check.check_prs([dict(pr, headRefName="fix/b")], "fix/a", {"docs/y.md"})

    def test_literal_brackets_are_not_globs(self):
        pr = dict(number=9, headRefName="fix/b", isCrossRepository=False,
                  isDraft=False, changedFiles=1, files=[{"path": "docs/[id].md"}])
        check.check_prs([pr], "fix/a", {"src/x.py", "docs/i.md"})
        paths = self.verify([note(7, "[claim] codex | fix/a | docs/[ID].md")],
                            paths=("docs/[id].md",))
        with self.assertRaises(check.Conflict):
            check.check_prs([pr], "fix/a", paths)

    def test_draft_overlap_is_visible_without_disclosing_paths(self):
        draft = dict(number=3, headRefName="fix/b", isCrossRepository=False, isDraft=True,
                     files=[{"path": "private.py"}], changedFiles=1)
        with patch("sys.stderr", new_callable=io.StringIO) as err:
            check.check_prs([draft], "fix/a", {"private.py"})
        self.assertIn("#3", err.getvalue())
        self.assertNotIn("private.py", err.getvalue())

    def test_staged_change_cannot_hide_behind_unstaged_revert(self):
        with patch.object(check, "run", side_effect=["", "committed.py\0", "staged.py\0", "", "new.py\0"]) as mock:
            self.assertCountEqual(check.changed_paths(), ["committed.py", "staged.py", "new.py"])
        self.assertTrue(any("--cached" in call.args for call in mock.call_args_list))

    def test_wrong_board_archived_and_closed_cards_do_not_prove_ownership(self):
        board = dict(owner={"login": "o"}, number=3, public=False, closed=False)
        active = dict(project=board, isArchived=False, fieldValueByName={"name": "In Progress"})
        def data(*entries):
            return dict(nodes=list(entries), pageInfo={"hasNextPage": False})
        check.verify_project(data(active), "o", 3, True)
        todo = dict(active, fieldValueByName={"name": "Todo"})
        check.verify_project(data(todo), "o", 3, False)
        for record in [data(), data(todo), data(dict(active, isArchived=True)),
                       data(dict(active, project=dict(board, public=True))),
                       data(dict(active, project=dict(board, closed=True))),
                       data(dict(active, project=dict(board, number=4))),
                       data(dict(active, project=dict(board, owner={"login": "another"}))),
                       data(dict(active, fieldValueByName={"name": "Done"})),
                       dict(data(active), pageInfo={"hasNextPage": True})]:
            with self.assertRaises(check.Conflict):
                check.verify_project(record, "o", 3, True)

    def test_no_private_access_or_missing_gh_cannot_mean_no_claims(self):
        args = ["--tracker", "o/t", "--project", "3", "--issue", "1", "--actor", "codex"]
        with patch("sys.stderr", new_callable=io.StringIO):
            with patch.object(check, "run", return_value='{"private": false}'):
                self.assertNotEqual(check.main(args), 0)
            with patch.object(check, "run", side_effect=subprocess.CalledProcessError(1, "gh")):
                self.assertNotEqual(check.main(args), 0)


if __name__ == "__main__":
    unittest.main()
