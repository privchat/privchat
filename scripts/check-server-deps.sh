#!/usr/bin/env bash
# Check active server dependency edges. Cargo.lock may include inactive drivers.
set -euo pipefail
cd "$(dirname "$0")/.."
flags=(tree)
if [[ -f Cargo.lock ]]; then flags+=(--locked); fi
for package in privchat privchat-gate privchat-msg; do
    tree=$(cargo "${flags[@]}" -p "$package" --edges normal,build --prefix none --format '{p}')
    printf '%s\n' "$tree" | awk -v package="$package" '
        $1 == package { found = 1 }
        $1 ~ /^(sled|rusqlite|libsqlite3-sys|sqlx-sqlite|sqlite|sqlite3-sys|sqlx-mysql|rocksdb|librocksdb-sys|protoc|protoc-bin-vendored(-.*)?|protoc-rust)$/ {
            if (!seen[$1]++) print package ": unexpected server dependency " $1 > "/dev/stderr"
            failed = 1
        }
        END {
            if (!found) print "missing Cargo tree for " package > "/dev/stderr"
            if (failed || !found) exit 1
        }'
done
