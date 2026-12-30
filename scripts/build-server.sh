#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
case "${1:-}" in
  monolith) expected=(privchat); args=(-p privchat --bin privchat) ;;
  split)
    expected=()
    args=(--features privchat-logic/directory-link)
    for role in gate msg logic file; do
      expected+=("privchat-$role")
      args+=(-p "privchat-$role" --bin "privchat-$role")
    done ;;
  *) echo "usage: $0 monolith|split" >&2; exit 2 ;;
esac
mode=$1
[[ $# == 1 ]] || { echo "expected exactly one build mode" >&2; exit 2; }
# Separate output trees keep binaries from a previous mode out of this release.
out="${CARGO_TARGET_DIR:-target}/$mode"
cargo build --release --target-dir "$out" "${args[@]}"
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
