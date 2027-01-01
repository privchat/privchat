#!/usr/bin/env bash
# Isolated single-region Release. No external cluster or user data.
set -euo pipefail
cd "$(dirname "$0")/.."
source scripts/server-targets.sh
umask 077
unset PROTOC PRIVCHAT_RAFT_GROUP_COMMIT PRIVCHAT_RAFT_CHANNEL_BATCH PRIVCHAT_BURST_TRACE PRIVCHAT_BURST_IO
profile=${2:-phase3-$(date +%Y%m%d%H%M%S)}
if [[ $# -gt 2 || ! $profile =~ ^phase3-[0-9]{14}$ || -n ${PYTHONOPTIMIZE:-} ]]; then
    echo "expected phase3-YYYYMMDDhhmmss and enabled Python assertions" >&2
    exit 2
fi
export PRIVCHAT_CAPACITY_BUILD="$profile"
dir=".artifacts/$profile"
release="target/$profile/release"

snapshot_sources() {
    local repo
    for repo in privchat privchat-sdk msgtrans privchat-protocol; do
        (
            cd "../$repo"
            git ls-files -co --exclude-standard -z -- '*.rs' '*.toml' '*.sql' '*.fbs' |
                xargs -0 shasum -a 256
            if [[ -f Cargo.lock ]]; then shasum -a 256 Cargo.lock; fi
        ) >"$dir/$repo.$1"
    done
}

fixture_hashes() {
    shasum -a 256 scripts/server-targets.sh scripts/raft-phase3.sh scripts/phase3_file.py scripts/phase3_upload.py scripts/phase3_file_tls.py scripts/raft_phase3_audit.py scripts/raft_{native_ingress,frozen_ingress,reconnect,routed_soak}.py \
        scripts/raft_{fault,recovery,capacity,soak}_release.py scripts/gate-msg-{capacity,e2e}.sh \
        scripts/{gate_msg_e2e,directory_fixture,pg_fixture_slots,gate_msg_acceptance,gate_capacity,gate_soak_status,raft_wal,raft_prefix_audit,gate_burst_io}.py \
        ../privchat-sdk/scripts/restart-fault-proxy.py
}

binary_hashes() {
    shasum -a 256 "$release"/{privchat,privchat-msg,privchat-gate,privchat-logic,privchat-file,examples/capacity_ping,examples/raft_native_probe,examples/file_listener_test,examples/attachment_authz_db_test,examples/directory} \
        "../privchat-sdk/$release/examples/"{accounts,chunked}
}

check_inputs() {
    fixture_hashes | cmp "$dir/scripts.sha256" -
    binary_hashes | cmp "$dir/builds.sha256" -
}

# Never clean a release directory: it may be in use by a day-long run.
# A private Cargo target per build also keeps failed compilations disposable.
build_and_keep() (
    local repo=$1
    shift
    local base work binary
    base=$(mktemp -d "${TMPDIR:-/tmp}/privchat-phase3.XXXXXXXX")
    # Cargo must create the target itself to install its CACHEDIR.TAG.
    work="$base/target"
    trap 'if [[ -e "$work" ]]; then cargo clean --offline --target-dir "$work" || exit 1; fi; rmdir "$base" || exit 1' EXIT
    local files=() args=() expected=() mode
    case "$repo" in
        server)
            # Cargo test targets may relink binaries with dev dependencies.
            # Freeze each deployment mode before building any harness.
            # Reuse dependencies, but resolve features independently for each release.
            for mode in monolith split; do
                server_targets "$mode"
                cargo build --locked --release --target-dir "$work" "${args[@]}"
                mkdir -p "$work/frozen"
                for binary in "${expected[@]}"; do
                    test -x "$work/release/$binary"
                    cp "$work/release/$binary" "$work/frozen/$binary"
                    files+=("$binary")
                done
            done
            cargo build --locked --release --target-dir "$work" -p privchat \
                --example capacity_ping --example raft_native_probe
            cargo build --locked --release --target-dir "$work" -p privchat \
                --test resumable_upload_e2e_test --test attachment_authz_db_test
            cargo build --locked --release --target-dir "$work" -p privchat-logic \
                --features directory-link --test directory
            local harnesses=() test_name artifact
            for test_name in resumable_upload_e2e_test attachment_authz_db_test directory; do
                harnesses=()
                for binary in "$work"/release/deps/"$test_name"-*; do
                    if [[ -f "$binary" && -x "$binary" ]]; then harnesses+=("$binary"); fi
                done
                [[ ${#harnesses[@]} == 1 ]] || { echo "expected one $test_name harness" >&2; exit 1; }
                artifact=$test_name
                if [[ $test_name == resumable_upload_e2e_test ]]; then artifact=file_listener_test; fi
                cp "${harnesses[0]}" "$work/release/examples/$artifact"
                files+=("examples/$artifact")
            done
            files+=(examples/capacity_ping examples/raft_native_probe) ;;
        sdk)
            files=(examples/accounts examples/chunked)
            cargo build --locked --release --target-dir "$work" "$@" ;;
        *) return 2 ;;
    esac
    mkdir -p target
    mkdir "target/$profile"
    mkdir -p "$release/examples"
    local source_path
    for binary in "${files[@]}"; do
        source_path="$work/release/$binary"
        if [[ $repo == server && $binary != examples/* ]]; then
            source_path="$work/frozen/$binary"
        fi
        test -x "$source_path"
        cp "$source_path" "$release/$binary"
        cmp "$source_path" "$release/$binary"
    done
)

compile_release() {
    if [[ $OSTYPE == darwin* ]]; then
        local llvm
        llvm="$(rustc --print sysroot)/lib"
        if [[ -f "$llvm/libLLVM.dylib" ]]; then
            export DYLD_FALLBACK_LIBRARY_PATH="$llvm${DYLD_FALLBACK_LIBRARY_PATH:+:$DYLD_FALLBACK_LIBRARY_PATH}"
        fi
    fi
    build_and_keep server
    (cd ../privchat-sdk && build_and_keep sdk \
        -p privchat-sdk --example accounts --example chunked)
}

step() {
    local name=$1
    shift
    check_inputs
    echo "$name" | tee -a "$dir/acceptance.status"
    "$@" >"$dir/$name.log" 2>&1
    check_inputs
}

case "${1:-}" in
    preflight|build)
        if [[ -e target/$profile || -e ../privchat-sdk/target/$profile ]]; then
            echo "choose an unused build directory" >&2
            exit 2
        fi
        mkdir -p .artifacts
        mkdir "$dir"
        echo "$profile" | tee "$dir/profile"
        fixture_hashes >"$dir/scripts.sha256"
        snapshot_sources sources
        compile_release >"$dir/build.log" 2>&1
        snapshot_sources after
        for repo in privchat privchat-sdk msgtrans privchat-protocol; do
            cmp "$dir/$repo.sources" "$dir/$repo.after"
        done
        binary_hashes >"$dir/builds.sha256"
        check_inputs
        touch "$dir/build.ready"
        if [[ $1 == build ]]; then exit 0; fi
        ;;
    run-built)
        [[ $# == 2 && -f "$dir/build.ready" && $(cat "$dir/profile") == "$profile" ]] || exit 2
        ;;
    verify-inputs)
        check_inputs
        exit 0
        ;;
    *)
        echo "usage: $0 preflight|build [phase3-YYYYMMDDhhmmss] | run-built|verify-inputs phase3-YYYYMMDDhhmmss" >&2
        exit 2
        ;;
esac

# Claim before touching any logs. A second runner or failed test cannot
# reuse this profile. Recheck the four source trees after any build pause.
[[ ! -e "$dir/acceptance.status" ]]
mkdir "$dir/preflight.started"
check_inputs
snapshot_sources start
for repo in privchat privchat-sdk msgtrans privchat-protocol; do
    cmp "$dir/$repo.sources" "$dir/$repo.start"
done
step directory python3 scripts/phase3_file.py "$profile" --directory
step file python3 scripts/phase3_file.py "$profile"
step download python3 scripts/phase3_file.py "$profile" --download
step standalone env PRIVCHAT_TEST_GATE_CATALOG=1 bash scripts/gate-msg-e2e.sh split
step frozen python3 scripts/raft_frozen_ingress.py --raft-release
step timeout python3 scripts/raft_frozen_ingress.py --raft-release --timeout
step native python3 scripts/raft_native_ingress.py --raft-release
step faults python3 scripts/raft_fault_release.py "$profile" "$dir/faults"
step recovery python3 scripts/raft_recovery_release.py "$profile" "$dir/recovery"
base=(bash scripts/gate-msg-e2e.sh multi --raft-release --raft-groups 2)
step archive "${base[@]}" --acceptance migrate --archive-restore
step migrate "${base[@]}" --acceptance migrate --routed-ingress
step remote-projection "${base[@]}" --acceptance crash --remote-projection
step remote-pg "${base[@]}" --acceptance crash --remote-projection --pg-failover
step remote-routed env PRIVCHAT_TEST_GATE_CATALOG=1 bash scripts/gate-msg-e2e.sh regional --raft-release --raft-groups 2 --acceptance crash --pg-failover --pool --routed-ingress
step remote-burst bash scripts/gate-msg-capacity.sh raft-remote-burst 3
step capacity python3 scripts/raft_capacity_release.py "$profile" "$dir/capacity"
step pool "${base[@]}" --reconnect-gates 16 --pool-cut --routed-ingress
step smoke python3 scripts/raft_soak_release.py "$profile" "$dir/smoke" --smoke
step routed-smoke python3 scripts/raft_routed_soak.py "$profile" "$dir/routed-smoke" --smoke
echo passed | tee -a "$dir/acceptance.status"
