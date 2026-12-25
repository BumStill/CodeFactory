"""只读比较 DeepSeek 两个上游与仓库已审核快照，不执行远端内容、不修改基线。"""
import argparse
import datetime as dt
import json
from pathlib import Path
import re
import subprocess
import tempfile

HERE = Path(__file__).resolve().parent
SOURCES = {
    "harness": ("deepseek-ai/deepseek-harness", "master", "dsh-v0.3.0-rc.5", {
        "acp": "packages/acp/acp", "sdk": "packages/sdk/protocol",
        "timeout": "packages/util/timeout", "retry": "packages/llm/llm-retry",
        "subagent": "packages/subagent", "session": "packages/session",
        "approval": "packages/guard", "credentials": "packages/credentials",
        "schedule": "packages/schedule", "team": "packages/team",
        "bundle": "packages/bundle", "license": "LICENSE",
    }),
    "superagent": ("deepseek-ai/dsh-superagent-prototype", "main", None, {
        "core": "src/core", "worker": "src/executor", "host": "src/app",
        "permission": "src/policy.ts", "triggers": "src/sources",
        "dependencies": "package.json", "prompts": "prompts", "license": "LICENSE",
    }),
}


def api(repo, endpoint):
    return json.loads(subprocess.check_output(
        ["gh", "api", "--hostname", "github.com", f"repos/{repo}/{endpoint}"], timeout=40))


def oid(value):
    if not isinstance(value, str) or not re.fullmatch("[0-9a-f]{40}", value):
        raise ValueError("missing or malformed Git object")
    return value


def check_tree(data, head):
    if data.get("truncated") is not False or data.get("sha") != head or not data.get("tree"):
        raise ValueError("incomplete GitHub tree")
    return {item["path"]: oid(item["sha"]) for item in data["tree"]}


def observe(repo, branch, ref, paths):
    head = oid(api(repo, f"commits/{branch}")["sha"])
    tree = check_tree(api(repo, f"git/trees/{head}?recursive=1"), head)
    tags = api(repo, "tags?per_page=100")
    recent_tags = {t["name"]: oid(t["commit"]["sha"]) for t in tags}
    releases = api(repo, "releases?per_page=100")
    if not isinstance(releases, list):
        raise ValueError("release list unavailable")
    published = sorted((r for r in releases if not r["draft"] and r["published_at"]),
                       key=lambda r: r["published_at"], reverse=True)
    stable = next((r["tag_name"] for r in published if not r["prerelease"]), None)
    if not stable and len(releases) == 100:
        # Avoid silently dropping an older stable release.
        stable = api(repo, "releases/latest")["tag_name"]
    return dict(head=head, tags=recent_tags, tag=published[0]["tag_name"] if published else None,
                stable=stable, pinned_ref=oid(api(repo, f"commits/{ref}")["sha"]) if ref else None,
                surfaces={name: tree.get(path) for name, path in paths.items()})


def classify(old, new):
    if not old:
        return ["baseline"]
    keys = [k for k in ("head", "tag", "stable", "pinned_ref", "tags") if old[k] != new[k]]
    a, b = old["surfaces"], new["surfaces"]
    return keys + ["surface:" + k for k in sorted(a.keys() | b.keys()) if a.get(k) != b.get(k)]


def verdict(baseline, current):
    if baseline and baseline.keys() != current.keys():
        raise ValueError("source set changed")
    return {name: delta for name, value in current.items()
            if (delta := classify(baseline.get(name), value))}


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--output", type=Path, help="用独立路径保存本次观察结果")
    args = cli.parse_args()
    baseline = json.loads((HERE / "reviewed.json").read_text())
    current = {k: observe(*spec) for k, spec in SOURCES.items()}
    changes = verdict(baseline, current)
    payload = dict(observed_at=dt.datetime.now(dt.timezone.utc).isoformat(), changes=changes,
                   observed=current)
    if not args.output:
        print(json.dumps(payload, indent=2))
    else:
        path = args.output.resolve()
        if path.is_relative_to(HERE):
            raise ValueError("refusing to overwrite tracked inputs")
        with tempfile.NamedTemporaryFile(dir=path.parent, mode="w", delete=False) as out:
            json.dump(payload, out, indent=2)
        Path(out.name).replace(path)
        print(json.dumps(changes, sort_keys=True))


if __name__ == "__main__":
    main()
