#!/usr/bin/env bash
# Check active server dependency edges. Cargo.lock may include inactive drivers.
set -euo pipefail
cd "$(dirname "$0")/.."
flags=(tree)
if [[ -f Cargo.lock ]]; then flags+=(--locked); fi
for package in privchat privchat-gate privchat-msg privchat-core privchat-internal privchat-file privchat-logic; do
    # Inspect the Msg-only protocol adapter too, even though Gate leaves it off.
    args=("${flags[@]}" -p "$package")
    if [[ "$package" == privchat-internal ]]; then args+=(--all-features); fi
    if [[ "$package" != privchat-file ]]; then
        direct=$(cargo "${args[@]}" --depth 1 --edges normal,build --prefix none --format '{p}')
        printf '%s\n' "$direct" | awk -v package="$package" '
            $1 == "opendal" {
                print package ": OpenDAL clients belong in privchat-file" > "/dev/stderr"
                exit 1
            }'
    fi
    tree=$(cargo "${args[@]}" --edges normal,build --prefix none --format '{p}')
    printf '%s\n' "$tree" | awk -v package="$package" '
        $1 == package { found = 1 }
        package ~ /^privchat-(file|logic|core|internal|gate)$/ && $1 != package &&
            ($1 ~ /^(raft|raft-proto|privchat|privchat-msg|privchat-logic|privchat-file|privchat-gate)$/ ||
             (package == "privchat-gate" && $1 ~ /^(privchat-protocol|flatbuffers)$/) ||
             (package != "privchat-logic" && $1 ~ /^(sqlx|sqlx-postgres|tokio-postgres|redis)$/)) {
            if (!seen[$1]++) print package ": forbidden role dependency " $1 > "/dev/stderr"
            failed = 1
        }
        $1 ~ /^(sled|rusqlite|libsqlite3-sys|sqlx-sqlite|sqlite|sqlite3-sys|sqlx-mysql|rocksdb|librocksdb-sys|protoc|protoc-bin-vendored(-.*)?|protoc-rust)$/ {
            if (!seen[$1]++) print package ": unexpected server dependency " $1 > "/dev/stderr"
            failed = 1
        }
        END {
            if (!found) print "missing Cargo tree for " package > "/dev/stderr"
            if (failed || !found) exit 1
        }'
done

# Only the compatibility binary may link the root adapter. Cross-role
# PostgreSQL tests live under tests/raft, outside the kernel dependency graph.
direct=$(cargo "${flags[@]}" -p privchat-msg --depth 1 --edges normal,build --prefix none --format '{p}')
printf '%s\n' "$direct" | awk '
    $1 ~ /^(sqlx|sqlx-postgres|tokio-postgres|postgres|redis|privchat-logic|privchat-file)$/ {
        print "privchat-msg: forbidden direct dependency " $1 > "/dev/stderr"
        failed = 1
    }
    END { if (failed) exit 1 }'

# Audit the library's transitive graph separately from its default binary.
kernel=$(cargo "${flags[@]}" -p privchat-msg --no-default-features --edges normal,build,dev --prefix none --format '{p}')
printf '%s\n' "$kernel" | awk '
    $1 == "privchat-msg" { found = 1 }
    $1 ~ /^(privchat|privchat-logic|privchat-file|privchat-gate|sqlx|sqlx-postgres|tokio-postgres|postgres|redis)$/ {
        print "privchat-msg: forbidden kernel dependency " $1 > "/dev/stderr"
        failed = 1
    }
    END { if (!found || failed) exit 1 }'

# Both deployments leave call SQL and transaction ownership to Logic.
call_storage_pattern='embedded_pool|Embedded[(]PgPool[)]|privchat_call(s|_[[:alnum:]_]+)[^[:alnum:]_]|sqlx::(query|raw_sql)|[.]begin(_with)?[[:space:]]*[(]|(^|[^[:alnum:]_])Transaction([^[:alnum:]_]|$)'
if grep -En "$call_storage_pattern" \
    src/rpc/call.rs src/rpc/call/*.rs src/service/call_service.rs src/service/call_service/*.rs \
    src/service/call_service/push/*.rs; then
    echo 'call storage queries and transactions belong in privchat-logic' >&2
    exit 1
else
    status=$?
    if [[ $status != 1 ]]; then exit "$status"; fi
fi

message_storage_pattern='embedded_pool|Embedded[[:space:]]*[(][[:space:]]*(Arc[[:space:]]*<[[:space:]]*)?(sqlx::)?PgPool'
if grep -En "$message_storage_pattern" src/repository/message_repo.rs src/regional.rs \
    src/regional/*.rs src/server/link.rs src/infra/metrics.rs \
    src/service/committed_timeline_delivery_service.rs src/service/admin_service/group_join.rs; then
    echo 'message storage handles belong in privchat-logic' >&2
    exit 1
else
    status=$?
    [[ $status == 1 ]] || exit "$status"
fi

# Projected message reads use the Logic port. Allocation and dispatch must
# stay with the message transaction, including revoke and reaction appends.
if grep -Ein 'insert[[:space:]]+into[[:space:]]+(public\.)?privchat_(channel_pts|commit_log|client_msg_registry|message_dispatch_outbox|message_dispatch_recipient|message_file_refs)([[:space:](]|$)' \
    src/repository/message_repo.rs; then
    echo 'atomic timeline writes belong in privchat-logic' >&2
    exit 1
else
    status=$?
    if [[ $status != 1 ]]; then exit "$status"; fi
fi

# Startup supplies the transaction context. Sender checks and account inserts
# are owned by Logic even when embedded in the compatibility application.
for rule in startup accounts file_backend; do
    case "$rule" in
        file_backend) pattern='[.]delete[[:space:]]*[(]|publish_verified|fn generate_file_path|opendal::|Operator::new[[:space:]]*[(]|[.]lister_with[[:space:]]*[(]|fsync_dir[[:space:]]*[(]|create_dir_all_synced[[:space:]]*[(]'; files=(src/service/file_service.rs) ;;
        startup) pattern='sqlx::(query|raw_sql)'; files=(src/server.rs src/server/*.rs) ;;
        accounts) pattern='insert[[:space:]]+into[[:space:]]+(public\.)?privchat_users([[:space:](]|$)'; files=(src/repository/user_repo.rs) ;;
    esac
    if grep -Ein "$pattern" "${files[@]}"; then
        if [[ $rule == file_backend ]]; then
            echo "storage initialization, publication and probes belong in privchat-file" >&2
        else
            echo "$rule storage queries belong in privchat-logic" >&2
        fi
        exit 1
    else
        status=$?
        if [[ $status != 1 ]]; then exit "$status"; fi
    fi
done

# Keep dispatch and unread SQL in Logic. Integration fixtures seed their own data.
for file in src/service/committed_timeline_delivery_service.rs src/rpc/message/status/count.rs; do
    awk '
        /^mod tests \{/ { exit }
        /sqlx::(query|raw_sql)/ {
            print FILENAME ":" FNR ": dispatch and unread queries belong in privchat-logic" > "/dev/stderr"
            exit 1
        }
    ' "$file" || exit 1
done

# ChannelService still hosts unrelated legacy SQL. Guard the migrated methods.
awk '
    /^    (pub(\(crate\))? )?async fn / {
        policy = /fn (get_group_policy|update_group_policy|update_group_policy_by)\(/
    }
    policy && /sqlx::(query|raw_sql)[[:alnum:]_]*[!(]/ {
        print FILENAME ":" FNR ": group policy queries belong in privchat-logic" > "/dev/stderr"
        exit 1
    }
' src/service/channel_service.rs || exit 1
