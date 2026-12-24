#!/usr/bin/env bash
# Isolated local acceptance. Stop at the first failure. Pass no production credentials.
set -euo pipefail
cd "$(dirname "$0")/.."
for tool in cargo python3 openssl initdb postgres psql redis-server; do
    command -v "$tool" >/dev/null || { echo "missing $tool" >&2; exit 1; }
done
for repo in . ../privchat-sdk ../msgtrans ../privchat-protocol; do
    echo "$repo $(git -C "$repo" rev-parse HEAD)"
    git -C "$repo" status --short
done
postgres --version
redis-server --version
rustc --version
cargo build --workspace
(
    cd ../privchat-sdk
    cargo build -p privchat-sdk --example accounts
    cargo test --locked -p privchat-sdk --lib -- foreground_read convergence anti_entropy
)
for mode in monolith multi; do
    for transport in tcp websocket quic; do
        bash scripts/gate-msg-e2e.sh "$mode" --transport "$transport"
    done
    bash scripts/gate-msg-e2e.sh "$mode" --phases phase1,phase2,phase3,phase4,phase5,phase7,phase26,phase27,phase50
    for scenario in load burst crash interrupt stall; do
        bash scripts/gate-msg-e2e.sh "$mode" --acceptance "$scenario"
    done
done
bash scripts/gate-msg-e2e.sh multi --acceptance gate
echo "Gate / Msg acceptance passed"
