#!/usr/bin/env bash
# Release tests only. No production configuration or credentials are used.
set -euo pipefail
cd "$(dirname "$0")/.."
# Some macOS rustup distributions ship rust-objcopy without a working
# relative LLVM runpath. Scope the fallback to the selected build toolchain.
if [[ "$OSTYPE" == darwin* && "${1:-short}" == *build ]]; then
    llvm_lib="$(rustc --print sysroot)/lib"
    if [[ -f "$llvm_lib/libLLVM.dylib" ]]; then
        export DYLD_FALLBACK_LIBRARY_PATH="$llvm_lib${DYLD_FALLBACK_LIBRARY_PATH:+:$DYLD_FALLBACK_LIBRARY_PATH}"
    fi
fi
case "${1:-short}" in
    phase3-build)
        profile=${PRIVCHAT_CAPACITY_BUILD:-phase3}
        [[ "$profile" =~ ^phase3(-[a-z0-9]+)*$ ]] || { echo "invalid phase3 build name" >&2; exit 2; }
        cargo build --locked --release --target-dir "target/$profile" -p privchat -p privchat-msg -p privchat-gate --bins --example capacity_ping
        (cd ../privchat-sdk && cargo build --locked --release --target-dir "target/$profile" -p privchat-sdk --example accounts)
        ;;
    build)
        cargo build --release --workspace
        cargo build --release --example capacity_ping
        (cd ../privchat-sdk && cargo build --release -p privchat-sdk --example accounts)
        ;;
    raft-build)
        cargo build --locked --release --target-dir target/raft -p privchat -p privchat-msg -p privchat-gate --bins --example capacity_ping
        (cd ../privchat-sdk && cargo build --locked --release --target-dir target/raft -p privchat-sdk --example accounts)
        ;;
    raft-burst|raft-remote-burst)
        rounds=${2:-1}
        [[ "$rounds" =~ ^[1-9][0-9]?$ ]] || { echo "rounds must be 1..99" >&2; exit 2; }
        failures=0
        for ((r=1; r<=rounds; r++)); do
            for groups in 1 4; do
                flags=(--raft-groups "$groups")
                if [[ "$1" == raft-remote-burst ]]; then flags+=(--remote-projection); fi
                if [[ "$groups" == 4 ]]; then flags+=(--spread-burst); fi
                echo "Raft burst round $r/$rounds groups=$groups"
                if bash scripts/gate-msg-e2e.sh multi --raft-release "${flags[@]}" --acceptance burst; then
                    continue
                else
                    code=$?
                    if ((code >= 128)); then exit "$code"; fi
                    failures=$((failures + 1))
                fi
            done
        done
        echo "Raft burst failures $failures/$((2 * rounds))"
        test "$failures" -eq 0
        ;;
    raft-short|raft-pairs)
        failures=0
        if [[ "$1" == raft-pairs ]]; then
            export PRIVCHAT_RAFT_CHANNEL_BATCH=1
            groups=4
            cases=(group receipt crash)
        else
            groups=${2:-2}
            cases=(connections group link)
        fi
        for test in "${cases[@]}"; do
            flags=(--raft-release --raft-groups "$groups")
            case "$test" in
                group) flags+=(--capacity group --groups 4) ;;
                receipt) flags+=(--pg-failover --acceptance interrupt --lost-commit-receipt) ;;
                crash) flags+=(--acceptance crash) ;;
                *) flags+=(--capacity "$test") ;;
            esac
            if bash scripts/gate-msg-e2e.sh multi "${flags[@]}"; then
                continue
            else
                code=$?
                if ((code >= 128)); then exit "$code"; fi
                echo "Raft capacity $test failed (exit $code)" >&2
                failures=$((failures + 1))
            fi
        done
        echo "Raft capacity failures $failures/3"
        test "$failures" -eq 0
        ;;
    raft-soak)
        exec bash scripts/gate-msg-e2e.sh multi --raft-release --remote-projection --raft-groups "${3:-2}" --capacity soak --seconds "${2:-86400}"
        ;;
    split-group)
        exec bash scripts/gate-msg-e2e.sh split --capacity group --groups 4 --group-rounds 10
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
    *) echo "usage: $0 phase3-build|build|split-group|short|soak <monolith|multi> [seconds] | raft-build | raft-burst [rounds] | raft-remote-burst [rounds] | raft-short [groups] | raft-pairs | raft-soak [seconds] [groups]" >&2; exit 2 ;;
esac
