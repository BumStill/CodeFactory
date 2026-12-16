#!/bin/bash
set -euo pipefail
umask 077
tmp=$(mktemp -d)
trap 'rm -f "$tmp"/{A,B,wrapped,cipher,role.swift,A.hash,B.hash}; rmdir "$tmp"' EXIT
for version in A B; do
  echo "let fixtureBuild = \"$version\"" > "$tmp/role.swift"
  xcrun swiftc -O -parse-as-library src-tauri/crates/device-cache/src/DeviceCache.swift tools/qa026/cache_test.swift "$tmp/role.swift" -o "$tmp/$version"
  codesign --force --sign - --identifier com.codefactory.cache-fixture "$tmp/$version"
  codesign --verify --strict "$tmp/$version"
  codesign -dv --verbose=4 "$tmp/$version" 2>&1 | grep '^CDHash=' > "$tmp/$version.hash"
  "$tmp/$version" "$tmp"
done
if cmp -s "$tmp/A.hash" "$tmp/B.hash"; then exit 1; fi
