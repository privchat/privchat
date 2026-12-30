#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
source scripts/server-targets.sh
server_targets "${1:-}"
mode=$1
[[ $# == 1 ]] || { echo "expected exactly one build mode" >&2; exit 2; }
# Separate output trees keep binaries from a previous mode out of this release.
out="${CARGO_TARGET_DIR:-target}/$mode"
cargo build --locked --release --target-dir "$out" "${args[@]}"
release="$out/${CARGO_BUILD_TARGET:+$CARGO_BUILD_TARGET/}release"
for bin in "${expected[@]}"; do
  if [[ ! -f "$release/$bin" || ! -x "$release/$bin" ]]; then
    echo "missing executable $release/$bin" >&2
    exit 1
  fi
done
for file in "$release"/privchat*; do
  [[ -f "$file" && -x "$file" ]] || continue
  for bin in "${expected[@]}"; do
    [[ "$file" != "$release/$bin" ]] || continue 2
  done
  echo "unexpected executable $file in $mode build" >&2
  exit 1
done
