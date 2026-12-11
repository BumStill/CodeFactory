"""Stamp the four release manifests without resolving dependencies or committing."""
import argparse
import json
from pathlib import Path
import re

TAG = re.compile(r'v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)')
JSON_VERSION = r'(?m)^(  "version": ")([0-9]+\.[0-9]+\.[0-9]+)(")'
CARGO_VERSION = r'(?m)(^\[package\]\nname = "codefactory"\nversion = ")([0-9]+\.[0-9]+\.[0-9]+)(")'
LOCK_VERSION = r'(?m)(^\[\[package\]\]\nname = "codefactory"\nversion = ")([0-9]+\.[0-9]+\.[0-9]+)(")'
MANIFESTS = {
    'package.json': JSON_VERSION,
    'src-tauri/tauri.conf.json': JSON_VERSION,
    'src-tauri/Cargo.toml': CARGO_VERSION,
    'src-tauri/Cargo.lock': LOCK_VERSION,
}


def stamp(root, tag, *, forward_only=False):
    if not TAG.fullmatch(tag):
        raise ValueError(f'invalid release tag: {tag!r}')
    version = tag[1:]
    changes = {}
    versions = set()
    for name, pattern in MANIFESTS.items():
        path = root / name
        original = path.read_bytes()
        text = original.decode('utf-8')
        normalized = text.replace('\r\n', '\n')
        matches = list(re.finditer(pattern, normalized))
        if len(matches) != 1:
            raise ValueError(f'{name}: expected one application version field')
        if name.endswith('.json') and json.loads(normalized)['version'] != matches[0][2]:
            raise ValueError(f'{name}: matched field is not the top-level version')
        versions.add(matches[0][2])
        # The patterns are ASCII, so matching against a normalized byte buffer
        # and preserving the original newline convention is deterministic.
        stamped = re.sub(pattern, lambda m: m[1] + version + m[3], normalized)
        if '\r\n' in text:
            if text.count('\n') != text.count('\r\n'):
                raise ValueError(f'{name}: inconsistent line endings')
            stamped = stamped.replace('\n', '\r\n')
        if stamped.encode('utf-8') != original:
            changes[path] = stamped.encode('utf-8')
    if forward_only:
        if len(versions) != 1:
            raise ValueError('main version manifests are inconsistent')
        if tuple(map(int, version.split('.'))) <= tuple(map(int, next(iter(versions)).split('.'))):
            print(f'Main is already at or ahead of {tag}; no sync needed')
            return
    for path, content in changes.items():
        path.write_bytes(content)
    print(f'Verified all four manifests at {version}; updated {len(changes)} files')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('tag')
    parser.add_argument('--forward-only', action='store_true')
    args = parser.parse_args()
    stamp(Path.cwd(), args.tag, forward_only=args.forward_only)
