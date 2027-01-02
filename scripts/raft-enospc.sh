#!/usr/bin/env bash
# macOS only. Never fill the host filesystem or an operator-supplied volume.
set -euo pipefail
cd "$(dirname "$0")/.."
[[ "$(uname -s)" == Darwin ]] || { echo "requires macOS hdiutil" >&2; exit 2; }
umask 077
work=$(mktemp -d /tmp/privchat-wal.XXXXXXXX)
volume="$work/volume"
mkdir "$volume"
cleanup() {
    if [[ -e "$volume/.privchat-test" || -f "$work/attached" ]]; then
        hdiutil detach "$volume" || return 1
    fi
    # Do not recursively delete the mount point, even on failed attach.
    rmdir "$volume" || return 1
    rm -f "$work/attached" "$work/wal.dmg" "$work/result.log"
    rmdir "$work"
}
trap cleanup EXIT
hdiutil create -size 32m -fs HFS+ -volname PrivChatTest "$work/wal.dmg"
hdiutil attach "$work/wal.dmg" -nobrowse -owners on -mountpoint "$volume"
touch "$work/attached"
printf isolated-wal >"$volume/.privchat-test"
PRIVCHAT_TEST_WAL_VOLUME="$volume" cargo test --locked -p privchat-raft-tests --test regional \
    region::disk::tests::full_volume_rejects_append_and_recovers_previous_commit \
    -- --exact --ignored --nocapture 2>&1 | tee "$work/result.log"
grep -q '^test result: ok. 1 passed; 0 failed;' "$work/result.log"
