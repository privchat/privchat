#!/usr/bin/env bash
# Exercise the actual projector and three voter journals in an isolated cluster.
set -euo pipefail
umask 077
cd "$(dirname "$0")/.."
if [[ -z "${PRIVCHAT_BIN:-}" ]]; then
    cargo build --locked -p privchat --bin privchat
    PRIVCHAT_BIN="${CARGO_TARGET_DIR:-target}/debug/privchat"
fi
[[ "$PRIVCHAT_BIN" = /* ]] || PRIVCHAT_BIN="$PWD/$PRIVCHAT_BIN"
test -x "$PRIVCHAT_BIN"
root=$(mktemp -d /tmp/privchat-marker.XXXXXXXX)
unset PGSERVICE PGSERVICEFILE PGHOSTADDR
export PGHOST="$root" PGPORT=5432
cleanup() {
    if [[ -f "$root/db/postmaster.pid" ]]; then
        pg_ctl -D "$root/db" -m fast -w stop || return 1
    fi
    rm -rf "$root"
}
trap cleanup EXIT
initdb -D "$root/db" -U fixture -A trust --locale=C -E UTF8 >/dev/null
pg_ctl -D "$root/db" -o "-h '' -k $root" -l "$root/postgres.log" -w start
createdb -h "$root" -U fixture -p 5432 privchat_raft_marker_test
export DATABASE_URL="postgres://fixture@localhost/privchat_raft_marker_test?host=$root"
export PRIVCHAT_TEST_FRESH_RAFT_URL="$DATABASE_URL"
(cd "$root" && "$PRIVCHAT_BIN" generate-config config.toml && "$PRIVCHAT_BIN" migrate)
# ScratchDatabase derives its maintenance URL by replacing the final path
# component. Keep the socket in the host so it survives that substitution.
export PRIVCHAT_TEST_DATABASE_URL="postgres://fixture@${root//\//%2F}:5432/privchat_raft_marker_test"
for case_name in \
    postgres_ahead_of_all_three_apply_markers \
    lost_commit_receipt_publishes_prefix_before_blocked_suffix \
    retired_device_sequence_fences_old_term_and_rolls_back
do
    cargo test --locked -p privchat-raft-tests --test regional "$case_name" -- --ignored | tee "$root/$case_name"
    grep -q 'test result: ok. 1 passed;' "$root/$case_name"
done
cargo test --locked -p privchat --lib projected_receipt_retains_canonical_timestamp -- --ignored | tee "$root/receipt"
grep -q 'test result: ok. 1 passed;' "$root/receipt"
