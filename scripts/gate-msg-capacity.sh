#!/usr/bin/env bash
# Release tests only. No production configuration or credentials are used.
set -euo pipefail
cd "$(dirname "$0")/.."
case "${1:-short}" in
    build)
        cargo build --release --workspace
        cargo build --release --example capacity_ping
        (cd ../privchat-sdk && cargo build --release -p privchat-sdk --example accounts)
        ;;
    short)
        for mode in monolith multi; do
            bash scripts/gate-msg-e2e.sh "$mode" --capacity connections
            bash scripts/gate-msg-e2e.sh "$mode" --capacity group --groups 4
        done
        bash scripts/gate-msg-e2e.sh multi --capacity link
        ;;
    soak)
        mode=${2:?expected monolith or multi}
        exec bash scripts/gate-msg-e2e.sh "$mode" --capacity soak --seconds "${3:-86400}"
        ;;
    *) echo "usage: $0 build|short|soak <monolith|multi> [seconds]" >&2; exit 2 ;;
esac
