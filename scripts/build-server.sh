#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
case "${1:-}" in
  monolith) args=(-p privchat --bin privchat) ;;
  split)
    args=(--features privchat-logic/directory-link)
    for role in gate msg logic file; do
      args+=(-p "privchat-$role" --bin "privchat-$role")
    done ;;
  *) echo "usage: $0 monolith|split" >&2; exit 2 ;;
esac
mode=$1
[[ $# == 1 ]] || { echo "expected exactly one build mode" >&2; exit 2; }
# Separate output trees keep binaries from a previous mode out of this release.
exec cargo build --release --target-dir "${CARGO_TARGET_DIR:-target}/$mode" "${args[@]}"
