#!/bin/bash
# Synthetic 026B baseline only. No production profile or application launch.
set -euo pipefail
umask 077
root=$(pwd)
tmp=$(mktemp -d)
trap 'rm -f "$tmp"/{A,B,wrapped,cipher,role.swift,A.hash,B.hash}; rmdir "$tmp"' EXIT
for role in A B; do
  echo "let fixtureBuild = \"$role\"" > "$tmp/role.swift"
  xcrun swiftc -O -parse-as-library "$root/src-tauri/crates/device-cache/src/DeviceCache.swift" "$root/tools/qa026/cache_test.swift" "$tmp/role.swift" -o "$tmp/$role"
  codesign --force --sign - --identifier com.codefactory.workspace-fixture "$tmp/$role"
  codesign --verify --strict "$tmp/$role"
  codesign -dv --verbose=4 "$tmp/$role" 2>&1 | grep '^CDHash=' > "$tmp/$role.hash"
done
if cmp -s "$tmp/A.hash" "$tmp/B.hash"; then exit 1; fi
cd "$tmp"
for role in A B; do
  cat "$role.hash"
  status=0
  "./$role" "$tmp" || status=$?
  if [[ $status == 77 ]]; then
    test ! -e wrapped && test ! -e cipher || exit 1
  elif [[ $status != 0 ]]; then exit "$status"; fi
  if [[ $role == A ]]; then first=$status; else test "$status" = "$first"; fi
done
if [[ $first == 77 ]]; then echo 'Both roles unavailable; no envelope created. Hardware roundtrip NOT tested.'; exit 77; fi
