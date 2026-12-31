"""Dense PPT supplemental acceptance for a reviewed local Mac checkout or Actions."""
import argparse
import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import xml.etree.ElementTree as ET
import zipfile
from pathlib import Path

FIXTURE = Path('src-tauri/tests/fixtures/dense-single-slide-201.pptx')
FIXTURE_SHA = '2576a6cb2d044e65791360ea4e73152ddfb328b7d83ff7371189385fd197fbf6'
TESTS = [
    ('tools::pptx_edit::tests::dense_pptx_real_render_truncation_then_structure_reread', True),
    ('tools::pptx_edit::tests::dense_pptx_real_render_complete_description_then_structure_reread', True),
    ('tools::pptx_edit::tests::dense_pptx_real_render_empty_final_round_surfaces_error', True),
    ('agent::model_transport::tests::ppt_output_direct_gpt6_rejects_incomplete_text_and_tool_calls', False),
    ('agent::model_transport::tests::ppt_output_direct_gpt6_completed_preserves_text_tools_and_usage', False),
]
RECEIPT = "supplemental-receipt.json"


def git(*args):
    return subprocess.check_output(["git", *args], text=True, encoding="utf-8").strip()


def require(condition, message):
    if not condition:
        raise ValueError(message)


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def identity(head):
    require(re.fullmatch(r"[0-9a-f]{40}", head) and git("rev-parse", "HEAD") == head,
            "checkout must match requested revision")
    require(not FIXTURE.is_symlink() and sha(FIXTURE) == FIXTURE_SHA, "fixture changed")
    with zipfile.ZipFile(FIXTURE) as z:
        slides = [n for n in z.namelist() if re.fullmatch(r'ppt/slides/slide\d+\.xml', n)]
        require(slides == ['ppt/slides/slide1.xml'], "unexpected slides")
        ns = {'p': 'http://schemas.openxmlformats.org/presentationml/2006/main'}
        slide = ET.fromstring(z.read(slides[0]))
        require(len(slide.findall('.//p:sp', ns)) == 162 and
                len(slide.findall('.//p:cxnSp', ns)) == 39, "unexpected native elements")
        for name in z.namelist():
            if name.endswith('.rels'):
                require(all(r.get('TargetMode') != 'External' for r in ET.fromstring(z.read(name))),
                        "external relationship")
    return dict(head_sha=head, tree=git("rev-parse", "HEAD^{tree}"),
                fixture_sha256=FIXTURE_SHA, native_elements=201, synthetic_provider=True,
                canonical_scenario_receipt=False, runner_sha256=sha(Path(__file__)))


def runtime(out):
    results = {}
    for tool, flag in [('soffice', '--version'), ('pdftoppm', '-v'), ('rustc', '--version'), ('cargo', '--version')]:
        executable = shutil.which(tool)
        require(executable, "infrastructure: missing " + tool)
        proc = subprocess.run([executable, flag], text=True, encoding="utf-8", errors="replace",
                              stdout=subprocess.PIPE,
                              stderr=subprocess.STDOUT, timeout=60)
        results[tool] = dict(version=proc.stdout, exit_code=proc.returncode)
        require(proc.returncode == 0, "runtime probe failed: " + tool)
    (out / "runtime.json").write_text(json.dumps(results, indent=2), encoding="utf-8")


def args_for(name, ignored, local):
    cargo = ['pnpm', 'cargo:shared', '--'] if local else ['cargo']
    return cargo + ['test', '--locked', '--manifest-path', 'src-tauri/Cargo.toml', '--lib',
                    name, '--', '--exact', '--nocapture', '--test-threads=1'] + (['--ignored'] if ignored else [])


def verdict(name, ignored, log, code):
    text = log.read_text(encoding='utf-8', errors='replace')
    named = re.search(r'(?m)^test ' + re.escape(name) + r' \.\.\. ', text)
    native = None
    if ignored:
        lines = re.findall(r'(?m)^ppt-native-acceptance: (.+)$', text)
        if len(lines) == 1:
            native = dict(part.split('=', 1) for part in lines[0].split() if '=' in part)
    expected = dict(slides='1', native_elements='201', cached_partial='0', source_unchanged='true',
                    structure_reread='true', synthetic_provider='true', real_gui='false')
    native_ok = not ignored or (
        native is not None and all(native.get(k) == v for k, v in expected.items())
        and native.get('renderer') in {'libreoffice', 'powerpoint-com', 'quicklook'}
        and native.get('png_bytes', '').isdigit() and int(native['png_bytes']) > 5000)
    summary = re.search(r'test result: ok\. 1 passed; 0 failed; 0 ignored;', text)
    passed = bool(code == 0 and named and summary and native_ok)
    failure = None
    if not passed:
        if any(s in text for s in ['NO_RENDERER:', 'official rendering runtime required',
                                   'native renderer must be bounded', 'PDFTOPPM_SPAWN:', 'SOFFICE_SPAWN:']):
            failure = 'rendering_runtime_failure'
        elif code is None:
            failure = 'infrastructure_timeout'
        elif 'test result: FAILED.' in text:
            failure = 'test_assertion_failure'
        else:
            failure = 'build_runtime_or_missing_test_failure'
    return dict(test=name, exit_code=code, passed=passed, failure_category=failure,
                native_receipt=native, log=log.name, log_sha256=sha(log))


def log_path(out, index, name):
    return out / f"{index}-{name.split('::')[-1]}.log"


def run_checks(out, info, local):
    runtime(out)
    records = []
    for i, (name, ignored) in enumerate(TESTS, 1):
        command = args_for(name, ignored, local)
        log = log_path(out, i, name)
        env = dict(os.environ, CODEFACTORY_PPT_FIXTURE_PATH=str(FIXTURE.resolve()))
        if ignored:
            env['CODEFACTORY_PPT_ACCEPTANCE_DIR'] = str(out / f'native-{i}')
        with log.open('wb') as stream:
            try:
                code = subprocess.run(command, env=env, stdout=stream, stderr=subprocess.STDOUT,
                                      timeout=2400).returncode
            except subprocess.TimeoutExpired:
                code = None
        row = dict(verdict(name, ignored, log, code), command=command)
        records.append(row)
        print(json.dumps(row), flush=True)
    receipt = dict(info, tests=records, passed=all(row['passed'] for row in records),
                   runtime_sha256=sha(out / 'runtime.json'), real_provider=False, real_powerpoint_gui=False)
    (out / RECEIPT).write_text(json.dumps(receipt, indent=2), encoding="utf-8")
    require(receipt["passed"], "supplemental acceptance failed")


def verify_local(out, info):
    receipt = json.loads((out / RECEIPT).read_bytes())
    require(all(receipt.get(k) == v for k, v in info.items()) and receipt["passed"] is True,
            "wrong or failed local receipt")
    require(receipt["runtime_sha256"] == sha(out / "runtime.json"), "runtime evidence changed")
    require(receipt["real_provider"] is False and receipt["real_powerpoint_gui"] is False,
            "unexpected evidence type")
    versions = json.loads((out / "runtime.json").read_bytes())
    for name in ("soffice", "pdftoppm", "rustc", "cargo"):
        tool = versions.get(name, {})
        require(tool.get("exit_code") == 0 and tool.get("version", "").strip(),
                "missing runtime evidence for " + name)
    require(len(receipt["tests"]) == len(TESTS), "missing tests")
    for i, (name, ignored) in enumerate(TESTS, 1):
        log = log_path(out, i, name)
        actual = verdict(name, ignored, log, 0)
        require(actual["passed"] and receipt["tests"][i-1] == dict(
            actual, command=args_for(name, ignored, True)), "invalid evidence for " + name)


def in_scope(paths):
    # The workflow is the only path list. Stop on unfamiliar syntax.
    text = Path(".github/workflows/ppt-dense-acceptance.yml").read_text(encoding="utf-8")
    section = text.split("    paths:\n", 1)[1].split("  workflow_dispatch:", 1)[0]
    patterns = []
    for line in section.splitlines():
        entry = re.fullmatch(r"      - '([a-zA-Z0-9_./*-]+)'", line)
        require(entry, "unsupported PPT workflow scope")
        pattern = re.escape(entry[1]).replace(r"\*\*", ".*").replace(r"\*", "[^/]*")
        patterns.append(re.compile(pattern))
    require(patterns, "missing PPT workflow paths")
    return any(rule.fullmatch(path) for rule in patterns for path in paths)


def local_check(head, base, verify_only, scope_only=False):
    require(git("rev-parse", "HEAD") == head and git("rev-parse", "origin/main") == base
            and git("merge-base", head, base) == base, "refresh the default branch first")
    affected = in_scope(git("diff", "--name-only", "--no-renames", "-z", base, head).split("\0"))
    if scope_only:
        print("required" if affected else "unaffected")
        return
    if not affected:
        print("PPT supplemental acceptance not applicable")
        return
    if sys.platform != "darwin" or platform.machine() != "arm64":
        raise ValueError("local Apple Silicon Mac required for this revision")
    import fcntl
    require(not git("status", "--porcelain"), "clean reviewed checkout required")
    info = dict(identity(head), base=base, runner_os='macOS', runner_arch='ARM64',
                run_id='local-' + head, run_attempt='local')
    cache = Path(git("rev-parse", "--path-format=absolute", "--git-common-dir")) / 'ppt-dense-local'
    # A fast-forward of main can change the reviewed base without changing HEAD.
    key = f"{base}-{head}"
    out = cache / key
    if verify_only:
        verify_local(out, info)
        print(f"local macOS {head} 5/5 receipt-sha256 {sha(out / RECEIPT)}")
        return
    cache.mkdir(mode=0o700, exist_ok=True)
    with (cache / (key + '.lock')).open('a') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if not out.exists():
            work = Path(tempfile.mkdtemp(dir=cache, prefix='attempt-'))
            run_checks(work, info, True)
            verify_local(work, info)
            require(not git("status", "--porcelain") and git("rev-parse", "origin/main") == base
                    and identity(head).items() <= info.items(), "checkout changed")
            work.rename(out)
        verify_local(out, info)
        require(not git("status", "--porcelain") and git("rev-parse", "origin/main") == base
                and identity(head).items() <= info.items(), "checkout changed")
        print(f"local macOS {head} 5/5 receipt-sha256 {sha(out / RECEIPT)}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ci", choices=["prepare", "test"])
    parser.add_argument("--head")
    parser.add_argument("--base")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--verify-only", action="store_true")
    mode.add_argument("--scope-only", action="store_true")
    args = parser.parse_args()
    # Resolve fixture, workflow and Cargo paths from this worktree even when
    # an operator starts the check in a nested directory.
    os.chdir(git("rev-parse", "--show-toplevel"))
    if args.ci:
        out = Path(os.environ["RUNNER_TEMP"]) / "ppt-dense-evidence"
        out.mkdir(parents=True, exist_ok=True)
        info = identity(os.environ["EXPECTED_HEAD"])
        marker = out / 'identity.json'
        if args.ci == "prepare":
            marker.write_text(json.dumps(info, indent=2), encoding="utf-8")
            return
        require(info == json.loads(marker.read_bytes()), "prepared revision changed")
        info.update(runner_os=os.environ['RUNNER_OS'], runner_arch=os.environ['RUNNER_ARCH'],
                    run_id=os.environ['GITHUB_RUN_ID'], run_attempt=os.environ['GITHUB_RUN_ATTEMPT'])
        run_checks(out, info, False)
    else:
        if not all(re.fullmatch(r"[0-9a-f]{40}", s or '') for s in (args.base, args.head)):
            parser.error("supply --base and the reviewed --head SHA")
        local_check(args.head, args.base, args.verify_only, args.scope_only)


if __name__ == '__main__':
    main()
