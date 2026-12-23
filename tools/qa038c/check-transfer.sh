#!/bin/bash
# SPDX-License-Identifier: Apache-2.0
set -euo pipefail
umask 077
case ${1:-} in --compile-only|--host) ;; *) exit 64;; esac
cd "$(dirname "$0")/../.."
tmp=$(mktemp -d)
trap 'rm -f "$tmp"/{A,B,A.hash,B.hash,workspace-v2}; rmdir "$tmp"' EXIT
for role in A B; do
  xcrun swiftc -suppress-warnings -parse-as-library -D "WRITER_$role" src-tauri/crates/device-cache/src/DeviceCache.swift tools/qa038c/Workspace.swift tools/qa038c/device/Transfer.swift -o "$tmp/$role"
done
if [[ $1 == --compile-only ]]; then exit 0; fi
id=com.codefactory.qa038c.transfer
for role in A B; do
  codesign --force --sign - --identifier "$id" "$tmp/$role"
  codesign --verify --strict "$tmp/$role"
  detail=$(codesign -dv --verbose=4 "$tmp/$role" 2>&1)
  grep -Fxq "Identifier=$id" <<< "$detail"
  grep -E '^CDHash=[[:xdigit:]]{40}$' <<< "$detail" > "$tmp/$role.hash"
  cat "$tmp/$role.hash"
done
[[ $(cat "$tmp/A.hash") != "$(cat "$tmp/B.hash")" ]]
(cd "$tmp" && ./A && test -f workspace-v2 && ./B && test ! -e workspace-v2)
