#!/usr/bin/env bash
# Run after building the server workspace and the SDK accounts example.
set -euo pipefail
cd "$(dirname "$0")/.."
exec python3 scripts/gate_msg_e2e.py "$@"
