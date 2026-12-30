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


class Conflict(Exception):
    """Ownership is absent, ambiguous or no longer matches the proposed edit."""


def run(*args):
    return subprocess.check_output(args, stderr=subprocess.PIPE, timeout=45).decode("utf-8")


def pages(repo, endpoint):
    # Project details and discussion never go into the output or any PR.
    select = {
        "issues": '.[] | select(.pull_request == null) | {number,state,closed_at,comments,labels:[.labels[]|{name}]}',
        "issues/comments": (
            '.[] | {id,author_association,created_at,updated_at,issue_url,'
            'body:(.body // "" | if test("^\\\\[(claim|release)\\\\]") then split("\\n")[0] else "" end)}'
        ),
    }
    query = "per_page=100" + ("&state=all" if endpoint == "issues" else "")
    lines = run("gh", "api", "--hostname", "github.com", "--paginate", "--jq",
                select[endpoint], f"repos/{repo}/{endpoint}?{query}")
    return [json.loads(line) for line in lines.splitlines()]


def key(path):
    if (not path or path != path.strip() or "\\" in path or ":" in path
            or any(p in ("", ".", "..") for p in path.split("/"))
            or any(c in path for c in "*?[]\r\n\t")):
        raise Conflict("Use exact repository-relative file names")
    return unicodedata.normalize("NFC", path).casefold()


@dataclass(frozen=True)
class Claim:
    actor: str
    branch: str
    paths: frozenset


def active_claims(cards, comments):
    active = {}
    # Comment order is server-assigned. A rejected claim never turns into a
    # reservation when the current owner later releases the task.
    for note in sorted(comments, key=lambda c: (c["created_at"], c["id"])):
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
        # Preserve earlier conflicts even when the winning card has since closed.
        for n in list(active):
            closed = cards[n].get("closed_at")
            if closed and closed < note["created_at"]:
                del active[n]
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
        if any(key(f["path"]) in paths for f in pr["files"]):
            if not pr["isDraft"]:
                raise Conflict(f"Overlapping open PR #{pr['number']}")
            print(f"Review draft overlap #{pr['number']} before continuing", file=sys.stderr)


def changed_paths():
    # Both sides of renames count. Include untracked files at the pre-commit stage.
    run("git", "merge-base", "--is-ancestor", "origin/main", "HEAD")
    args = ("--no-renames", "--name-only", "-z", "origin/main", "--")
    files = run("git", "diff", "--no-renames", "--name-only", "-z", "origin/main", "HEAD", "--")
    files += run("git", "diff", "--cached", *args)
    files += run("git", "diff", *args)
    files += run("git", "ls-files", "--others", "--exclude-standard", "-z", "--")
    return {p for p in files.split("\0") if p}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tracker", required=True, help="private owner/repository")
    parser.add_argument("--project", required=True, type=int, help="private project number under the same owner")
    parser.add_argument("--issue", required=True, type=int)
    parser.add_argument("--actor", required=True)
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
        changed = changed_paths()
        paths = verify(issues, notes, args.issue, args.actor, branch, changed)
        verify_project(project_items(args.tracker, args.issue), args.tracker.split("/")[0], args.project, changed)
        prs = json.loads(run("gh", "pr", "list", "--state", "open", "--limit", "101", "--json",
                             "number,headRefName,isCrossRepository,isDraft,changedFiles,files"))
        check_prs(prs, branch, paths)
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
