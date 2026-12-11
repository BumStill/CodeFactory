"""Require all live main ruleset checks on the exact authorized commit."""

import argparse
import json
import re
import subprocess
import time

# Baseline checks the owner may temporarily take off the live ruleset without
# stopping releases. Only these may be absent; every other audited check still
# has to stay live and pass on the exact commit.
WAIVABLE_WHEN_REMOVED = frozenset({'scenario-gate-pr'})


def live_rules_violate_baseline(baseline, live):
    """True when live rules drop a non-waivable audited check or are ambiguous."""
    if not baseline or any(not source for _, source in live) or len(dict(live)) != len(live):
        return True
    return any(name not in WAIVABLE_WHEN_REMOVED for name, _ in baseline - live)


def missing_checks(required, runs, sha):
    latest = {}
    for run in runs:
        name = run.get('name')
        if (name not in required or run.get('head_sha') != sha
                or (run.get('app') or {}).get('id') != required[name]):
            continue
        if name not in latest or run['id'] > latest[name]['id']:
            latest[name] = run
    return sorted(name for name in required
                  if latest.get(name, {}).get('status') != 'completed'
                  or latest[name].get('conclusion') != 'success')


def api(repo, path):
    pages = json.loads(subprocess.check_output(
        ['gh', 'api', '--paginate', '--slurp', f'repos/{repo}/{path}'], encoding='utf-8', timeout=30))
    return pages


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('repo')
    parser.add_argument('sha')
    args = parser.parse_args()
    if not re.fullmatch(r'[0-9a-f]{40}', args.sha):
        parser.error('expected an exact full Git SHA')
    # Take the union of effective live rules. Do not treat a removed rule or
    # unavailable listing as permission to ship with fewer checks.
    with open('.github/rulesets/main.json', encoding='utf-8') as handle:
        committed = json.load(handle)['ruleset']['rules']
    def requirements(rules):
        return {(item['context'], item.get('integration_id'))
                for rule in rules if rule['type'] == 'required_status_checks'
                for item in rule['parameters']['required_status_checks']}
    baseline = requirements(committed)
    for attempt in range(41):
        try:
            rules = [rule for page in api(args.repo, 'rules/branches/main?per_page=100') for rule in page]
            live = requirements(rules)
            if live_rules_violate_baseline(baseline, live):
                raise SystemExit('Live main required checks differ from the audited baseline or have ambiguous sources')
            waived = sorted(name for name, _ in baseline - live)
            if waived:
                print(f'::warning::Releasing without temporarily removed required checks: {", ".join(waived)}', flush=True)
            if not any(rule['type'] == 'required_status_checks' and rule['parameters']['strict_required_status_checks_policy'] for rule in rules):
                raise SystemExit('Live main rules must retain strict required checks')
            runs = [run for page in api(args.repo, f'commits/{args.sha}/check-runs?filter=latest&per_page=100')
                    for run in page['check_runs']]
            missing = missing_checks(dict(live), runs, args.sha)
            if not missing:
                print(f'All required main checks passed on {args.sha}: {sorted(dict(live))}', flush=True)
                return 0
            print(f'{args.sha}: not green: {", ".join(missing)}', flush=True)
        except (subprocess.SubprocessError, ValueError) as exc:
            print(f'Could not read exact main checks: {exc}', flush=True)
        if attempt < 40:
            time.sleep(60)
    raise SystemExit(f'Refusing to tag {args.sha}: required checks did not all pass within the wait budget')


if __name__ == '__main__':
    raise SystemExit(main())
