#!/usr/bin/env python3
"""Read-only preflight for agents working from the same private issue tracker.

Run in the task worktree, outside public CI. See docs/principles/project-task-coordination.md.
"""
import argparse
import json
import re
import subprocess
import sys
import unicodedata
from collections import Counter
from dataclasses import dataclass
from itertools import chain
from pathlib import Path

PPT_CHECK = str(Path(__file__).resolve().parents[1] / "qa/local_dense_ppt.py")


class Conflict(Exception):
    """Ownership is absent, ambiguous or no longer matches the proposed edit."""


def run(*args):
    return subprocess.check_output(args, stderr=subprocess.PIPE, timeout=45).decode("utf-8")


def pages(repo, endpoint):
    # Project details and discussion never go into the output or any PR.
    select = {
        "issues/events": (
            '.[] | select(.event == "closed" or .event == "reopened") | '
            '{number:.issue.number,created_at,event}'
        ),
        "issues": '.[] | select(.pull_request == null) | {number,state,closed_at,comments,labels:[.labels[]|{name}]}',
        "issues/comments": (
            '.[] | {id,author_association,created_at,updated_at,issue_url,'
            'body:(.body // "" | if test("^\\\\[(claim|release|mac-ppt)\\\\]") then split("\\n")[0] else "" end)}'
        ),
    }
    query = "per_page=100" + ("&state=all" if endpoint == "issues" else "")
    lines = run("gh", "api", "--hostname", "github.com", "--paginate", "--jq",
                select[endpoint], f"repos/{repo}/{endpoint}?{query}")
    return [json.loads(line) for line in lines.splitlines()]


def git_path_key(path):
    # GitHub returns literal file names, not claim syntax or glob patterns.
    if not isinstance(path, str) or not path:
        raise Conflict("Missing file name")
    return unicodedata.normalize("NFC", path).casefold()


def key(path):
    if (not path or path != path.strip() or "\\" in path or ":" in path
            or any(p in ("", ".", "..") for p in path.split("/"))
            or any(c in path for c in "*?\r\n\t")):
        raise Conflict("Use exact repository-relative file names")
    return git_path_key(path)


@dataclass(frozen=True)
class Claim:
    actor: str
    branch: str
    paths: frozenset


def active_claims(cards, comments):
    active = {}
    # Reopened issues have closed_at=null. Replay transitions so neither a
    # historical owner nor a previously rejected claimant inherits the file.
    transitions = []
    mentioned = {int(n["issue_url"].rsplit("/", 1)[1]) for n in comments
                 if (n["body"] or "").startswith("[claim]")}
    for number, card in cards.items():
        if number not in mentioned:
            continue
        times = set(card.get("transitions", ()))
        if card.get("closed_at"):
            times.add((card["closed_at"], "closed"))
        if len({at for at, _ in times}) != len(times):
            raise Conflict("Ambiguous issue history")
        if times and (max(times)[1] == "closed") != (card["state"] == "closed"):
            raise Conflict("Issue list and history differ. Refresh the snapshot")
        transitions.extend((at, number, action) for at, action in times)
    transitions.sort(reverse=True)
    closed = set()
    changed_at = {}
    # Comment order is server-assigned. A rejected claim never turns into a
    # reservation when the current owner later releases the task.
    timeline = sorted(comments, key=lambda c: (c["created_at"], c["id"]))
    for note in chain(timeline, (None,)):
        while transitions and (note is None or transitions[-1][0] <= note["created_at"]):
            at, n, action = transitions.pop()
            active.pop(n, None)
            changed_at[n] = at
            if action == "closed":
                closed.add(n)
            else:
                closed.discard(n)
        if note is None:
            break
        if note["author_association"] not in ("OWNER", "COLLABORATOR", "MEMBER"):
            continue
        number = int(note["issue_url"].rsplit("/", 1)[1])
        line = (note["body"] or "").partition("\n")[0].strip()
        if number not in cards or not line.startswith(("[claim]", "[release]")):
            continue
        match = re.fullmatch(r"\[(claim|release)\] ([\w-]+) \| (\S+) \| (.+)", line)
        if not match or note["created_at"] != note["updated_at"]:
            continue  # Malformed notes confer no rights on this or other cards.
        action, actor, branch, detail = match.groups()
        # Comment and event IDs are not comparable within a single second.
        if number in closed or changed_at.get(number) == note["created_at"]:
            continue
        prior = active.get(number)
        if action == "release":
            if prior and (prior.actor, prior.branch) == (actor, branch):
                del active[number]
        elif not prior:
            try:
                paths = frozenset(key(p.strip()) for p in detail.split(","))
            except Conflict:
                continue
            if any(c.branch == branch or c.paths & paths for c in active.values()):
                continue
            active[number] = Claim(actor, branch, paths)
    return active


def verify(issues, comments, number, actor, branch, paths):
    cards = {i["number"]: i for i in issues if "pull_request" not in i}
    if number not in cards or cards[number]["state"] != "open":
        raise Conflict("An open tracking issue is required")
    labels = {x["name"] for x in cards[number]["labels"] if x["name"].startswith("owner:")}
    if labels != {"owner:" + actor}:
        raise Conflict("Missing or conflicting owner label")
    counts = Counter(int(c["issue_url"].rsplit("/", 1)[1]) for c in comments)
    if any("comments" in c and counts[n] != c["comments"] for n, c in cards.items()):
        raise Conflict("Issue list and comments differ. Refresh the snapshot")
    claims = active_claims(cards, comments)
    mine = claims.get(number)
    if not mine or (mine.actor, mine.branch) != (actor, branch):
        raise Conflict("No matching active claim on this branch")
    if not {key(p) for p in paths} <= mine.paths:
        raise Conflict("Changed files exceed the claim")
    return mine.paths


def project_items(repo, issue):
    owner, name = repo.split("/")
    query = """
    query($org:String!, $repo:String!, $issue:Int!) {
      repository(owner:$org,name:$repo) {
        issue(number:$issue) {
          projectItems(first:20) {
            pageInfo { hasNextPage }
            nodes {
              isArchived
              project { closed public number owner { ...on User { login } ...on Organization { login } } }
              fieldValueByName(name:"Status") { ... on ProjectV2ItemFieldSingleSelectValue { name } }
            }
          }
        }
      }
    }"""
    result = json.loads(run("gh", "api", "--hostname", "github.com", "graphql", "-f", "query=" + query,
                            "-f", "org=" + owner, "-f", "repo=" + name, "-F", f"issue={issue}"))
    if result.get("errors"):
        raise Conflict("Incomplete project information")
    return result["data"]["repository"]["issue"]["projectItems"]


def verify_project(items, owner, number, changed):
    states = {"In Progress"} if changed else {"Todo", "In Progress"}
    if items["pageInfo"]["hasNextPage"]:
        raise Conflict("Incomplete project membership")
    for row in items["nodes"]:
        p = row["project"]
        if (p["number"] == number and p["owner"]["login"].casefold() == owner.casefold()
                and p["public"] is False and p["closed"] is False and row["isArchived"] is False
                and (row["fieldValueByName"] or {}).get("name") in states):
            return
    raise Conflict("Check project, task status and membership")


def check_prs(prs, branch, paths):
    # gh pr list can truncate either the list or an individual file set.
    if len(prs) >= 101:
        raise Conflict("Cannot verify all open PRs")
    for pr in prs:
        if pr["headRefName"] == branch and not pr["isCrossRepository"]:
            continue
        if pr["changedFiles"] != len(pr["files"]):
            raise Conflict("Incomplete PR file list")
        if any(git_path_key(f["path"]) in paths for f in pr["files"]):
            if not pr["isDraft"]:
                raise Conflict(f"Overlapping open PR #{pr['number']}")
            print(f"Review draft overlap #{pr['number']} before continuing", file=sys.stderr)


def changed_paths():
    # Both sides of renames count. Include untracked files at the pre-commit stage.
    run("git", "merge-base", "--is-ancestor", "origin/main", "HEAD")
    args = ("--no-relative", "--no-renames", "--name-only", "-z", "origin/main")
    files = run("git", "diff", *args, "HEAD", "--", ":/")
    files += run("git", "diff", "--cached", *args, "--", ":/")
    files += run("git", "diff", *args, "--", ":/")
    files += run("git", "ls-files", "--others", "--exclude-standard", "--full-name", "-z", "--", ":/")
    return {p for p in files.split("\0") if p}


def mac_supplement(prs, branch, notes, base, head, *, stage="push", mac_unavailable=False):
    """Only read existing evidence. Never run a PR's build via the claim checker."""
    if mac_unavailable and (stage != "push" or sys.platform != "darwin"):
        raise Conflict("--mac-unavailable is only for handing off a push from a Mac")
    if head == base:
        if stage == "enqueue":
            raise Conflict("No candidate to enqueue")
        return
    matching = [pr for pr in prs if pr["headRefName"] == branch]
    internal = [pr for pr in matching if pr["isCrossRepository"] is False]
    if matching and not internal:
        raise Conflict("External PRs require hosted acceptance, never a local checkout")
    if stage == "enqueue":
        candidates = [pr for pr in internal if pr["baseRefName"] == "main"]
        if (len(candidates) != 1 or candidates[0]["baseRefOid"] != base
                or candidates[0]["headRefOid"] != head):
            raise Conflict("Expected one same-repository PR for this branch, base and head")
    scope = run(sys.executable, "-IB", PPT_CHECK, "--scope-only",
                "--base", base, "--head", head).strip()
    if scope == "unaffected":
        return
    if scope != "required":
        raise Conflict("Could not determine Mac PPT scope")
    if stage == "push" and (mac_unavailable or sys.platform != "darwin"):
        print("Push only. Mac PPT evidence is required before enqueue.")
        return
    if stage == "enqueue":
        receipt = rf"\[mac-ppt\] PASS \| {base} \| {head} \| [0-9a-f]{{64}}"
        if any(n["author_association"] in ("OWNER", "COLLABORATOR", "MEMBER")
               and n["created_at"] == n["updated_at"]
               and re.fullmatch(receipt, n["body"].partition("\n")[0].removesuffix("\r")) for n in notes):
            return
    if sys.platform == 'darwin':
        try:
            run(sys.executable, "-IB", PPT_CHECK, "--verify-only",
                "--base", base, "--head", head)
        except subprocess.CalledProcessError as err:
            raise Conflict("Missing or stale Mac PPT evidence. Verify this reviewed checkout locally.") from err
        return
    raise Conflict("Missing Mac PPT receipt for this exact base and PR head")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tracker", required=True, help="private owner/repository")
    parser.add_argument("--project", required=True, type=int, help="private project number under the same owner")
    parser.add_argument("--issue", required=True, type=int)
    parser.add_argument("--actor", required=True)
    parser.add_argument("--stage", choices=("push", "enqueue"), default="push",
                        help="use enqueue immediately before requesting merge")
    parser.add_argument("--mac-unavailable", action="store_true",
                        help="push from a Mac for a reviewed handoff, never valid for enqueue")
    args = parser.parse_args(argv)
    try:
        if not re.fullmatch(r"[\w-]+/[\w.-]+", args.tracker) or min(args.issue, args.project) <= 0:
            raise Conflict("Invalid tracker or issue")
        meta = json.loads(run("gh", "api", "--hostname", "github.com", "repos/" + args.tracker))
        if meta["private"] is not True or meta["full_name"].casefold() != args.tracker.casefold():
            raise Conflict("Expected the configured private tracker")
        branch = run("git", "symbolic-ref", "--short", "HEAD").strip()
        issues = pages(args.tracker, "issues")
        notes = pages(args.tracker, "issues/comments")
        cards = {i["number"]: i for i in issues}
        for event in pages(args.tracker, "issues/events"):
            if not event["number"]:
                raise Conflict("Incomplete issue history")
            if event["number"] in cards:
                cards[event["number"]].setdefault("transitions", []).append((event["created_at"], event["event"]))
        changed = changed_paths()
        paths = verify(issues, notes, args.issue, args.actor, branch, changed)
        verify_project(project_items(args.tracker, args.issue), args.tracker.split("/")[0], args.project, changed)
        prs = json.loads(run("gh", "pr", "list", "--state", "open", "--limit", "101", "--json",
                             "number,headRefName,headRefOid,baseRefName,baseRefOid,isCrossRepository,isDraft,changedFiles,files"))
        check_prs(prs, branch, paths)
        if changed or args.stage == "enqueue" or args.mac_unavailable:
            base = run("git", "rev-parse", "origin/main").strip()
            head = run("git", "rev-parse", "HEAD").strip()
            own = [n for n in notes if n["issue_url"].endswith("/" + str(args.issue))]
            mac_supplement(prs, branch, own, base, head, stage=args.stage, mac_unavailable=args.mac_unavailable)
    except Conflict as err:
        print("STOP:", err, file=sys.stderr)
        return 1
    except (OSError, subprocess.SubprocessError, ValueError, KeyError, TypeError, AttributeError):
        # Never echo private payloads, commands, or credentials to shared logs.
        print("STOP: cannot verify GitHub or git state", file=sys.stderr)
        return 2
    print("Project, claim and open PR snapshot verified.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
