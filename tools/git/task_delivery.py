"""Read-only, deterministic projection of normalized task receipts (v1.0)."""

import json
import sys

VERSION = "1.0"
STAGES = ("未开发", "开发中", "待合并", "已合待发", "已发待验", "已验收")
CANCELLED = ("not_planned", "duplicate")
STATES = ("运行", "等待", "暂停", "受阻")


def text(value):
    return isinstance(value, str) and bool(value.strip())


def require(condition):
    if not condition:
        raise ValueError("invalid task snapshot")


def key(pair):
    require(isinstance(pair, list) and len(pair) == 2 and all(map(text, pair)))
    return tuple(pair)


def timing(events, now):
    seen = {}
    for event, start, end in events:
        require(text(event) and type(start) is int and 0 <= start <= now)
        require(end is None or (type(end) is int and start <= end <= now))
        require(seen.setdefault(event, (start, end)) == (start, end))
    times = sorted(b - a for a, b in seen.values() if b is not None)
    overdue = sorted(k for k, (a, b) in seen.items() if (now if b is None else b) - a > 900)
    return dict(samples=len(times), p95=times[(95 * len(times) - 1) // 100] if times else None,
                late=overdue, pending=len(seen) - len(times),
                window=[min(a for a, _ in seen.values()), now] if seen else None)


def progress(part):
    """An adapter supplies only checked receipts, never titles or labels."""
    revision = part.get("revision")
    if not text(revision):
        return None

    def bound(name):
        pair = part.get(name)
        return (isinstance(pair, list) and len(pair) == 2
                and pair[0] == revision and text(pair[1]))

    if part.get("mode") == "direct":
        # Non-release work needs its own approved scope and validation.
        if not text(part.get("basis")):
            return None
        if bound("accept") and bound("verify"):
            return 5
        return 1 if text(part.get("work")) else None
    if part.get("mode") not in (None, "release"):
        return None
    if bound("merge"):
        if not (bound("ci") and text(part.get("pr"))):
            return None
        if part.get("releaseRequired", True) is False and text(part.get("basis")):
            return 5 if bound("accept") else 3
        if bound("publish"):
            return 5 if bound("accept") else 4
        return 3
    if any(part.get(k) is not None for k in ("merge", "publish", "accept")):
        return None
    if text(part.get("pr")):
        return 2
    return 1 if text(part.get("work")) else None


def execution(receipt, now):
    if receipt and text(receipt.get("ref")) and receipt.get("state") in STATES:
        at = receipt.get("at")
        if type(at) is int and 0 <= at <= now <= at + 900:
            return receipt["state"]
    return "未知"


def status(name):
    return "".join(name.casefold().split()) if text(name) else ""


def reconcile(data):
    require(data["version"] == VERSION)
    now = data["now"]
    require(type(now) is int and now >= 0)
    issues, children, rows, preview = {}, {}, {}, []
    for issue in data["issues"]:
        k = key([issue["repo"], issue["id"]])
        require(k not in issues and issue.get("kind") in (None, "issue"))
        require(type(issue["level"]) is int and 1 <= issue["level"] <= 3)
        require(issue.get("closed") in (None, "completed", *CANCELLED))
        issues[k] = issue

    def attached(k):
        node = issues[k]
        if node["level"] == 1:
            return node.get("parent") is None
        try:
            p = key(node.get("parent"))
        except ValueError:
            return False
        return (p in issues and issues[p]["level"] == node["level"] - 1
                and issues[p].get("closed") not in CANCELLED and attached(p))

    active = boarded = classified = accepted = 0
    for k in sorted(issues, key=lambda i: (-issues[i]["level"], i)):
        node = issues[k]
        level = node["level"]
        gaps = []
        member = node.get("member")
        state = status(node.get("status"))
        scope = node.get("scope")
        cancelled = node.get("closed") in CANCELLED
        excluded = cancelled or (
            level == 3 and scope in ("historical", "non_delivery") and text(node.get("basis")))
        linked = not excluded and attached(k)
        if cancelled and "done" in (state, status(node.get("boardStatus"))):
            gaps.append("unverified_done")
        stage = None
        complete = False
        leaves = verified = 0
        if not excluded:
            known = state in ("backlog", "todo", "inprogress", "inreview", "done")
            if not linked:
                gaps.append("parent")
            if not known:
                gaps.append("unknown_status")
            if member is True and state != status(node.get("boardStatus")):
                gaps.append("status_difference")
            if member is not True:
                gaps.append("membership")
                if (member is False and linked and node.get("closed") is None
                        and (level != 3 or scope == "active") and known and state != "done"):
                    preview.append(["add", *k])
            if not text(node.get("criteria")):
                gaps.append("criteria")
            if level == 3:
                leaves = 1
                if scope != "active":
                    gaps.append("scope")
                if node.get("closed") is None:
                    active += 1
                    boarded += int(member is True)
                    classified += int(linked)
                    if not text(node.get("phase")):
                        gaps.append("phase")
                parts = node.get("parts")
                current = node.get("cycle")
                if isinstance(parts, list) and all(
                        isinstance(p, dict) and p.get("cycle") == current for p in parts):
                    stages = [progress(p) for p in parts]
                    if None not in stages:
                        stage = STAGES[min(stages, default=0)]
                if stage is None:
                    gaps.append("evidence")
                complete = (stage == STAGES[-1] and linked and scope == "active"
                            and text(node.get("criteria")))
                verified = int(complete)
                accepted += verified
            else:
                subs = [rows[i] for i in children.get(k, [])]
                leaves = sum(s["leaves"] for s in subs)
                verified = sum(s["verified"] for s in subs)
                complete = (linked and bool(leaves) and all(s["complete"] for s in subs)
                            and text(node.get("criteria")) and text(node.get("rollupAcceptance"))
                            and node.get("rollupCycle") == node.get("cycle"))
            if linked and level > 1:
                children.setdefault(key(node["parent"]), []).append(k)
            closed = node.get("closed") == "completed"
            if (closed or state == "done" or status(node.get("boardStatus")) == "done") and not complete:
                gaps.append("unverified_done")
            if closed != (state == "done"):
                gaps.append("closure_difference")
        run = node.get("run")
        if excluded or not isinstance(run, dict) or run.get("cycle") != node.get("cycle"):
            run = None
        row = dict(key=list(k), stage=stage, execution=execution(run, now),
                   complete=complete, gaps=gaps, leaves=leaves, verified=verified)
        rows[k] = row
    return dict(version=VERSION, rows=[rows[k] for k in sorted(rows)], preview=sorted(preview),
                active=active, boarded=boarded, classified=classified, accepted=accepted,
                **timing([] if data.get("events") is None else data["events"], now))


if __name__ == "__main__":
    try:
        result = reconcile(json.loads(sys.stdin.buffer.read().decode("utf-8")))
    except (ValueError, KeyError, TypeError, AttributeError):
        sys.exit("Invalid task delivery snapshot")
    sys.stdout.buffer.write((json.dumps(result, ensure_ascii=False, sort_keys=True) + "\n").encode("utf-8"))
