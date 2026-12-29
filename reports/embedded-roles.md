# Embedded server roles

The executable entry points remain `privchat`, `privchat-gate`, and
`privchat-msg`. The first extraction uses libraries inside the existing
processes. No new listener, deployment flag, migration, WAL record or upload
manifest format is required.

| Owner | Current responsibility |
| --- | --- |
| Core and Internal | Session binding, Gate source codes and typed publication lookup and recovery calls |
| File | Upload sessions, locks, manifests, numbered parts, S3 direct transport, object probes and cleanup |
| Logic | PostgreSQL pool, instance lock, migration runner, fenced sequence repair, projection cursor and partition directory writes |
| Msg | Regional election, native WAL, state machine, batch selection, handoff validation, commit proof and readiness |

File asks the publication authority for an object's identity before cleanup.
A lookup error preserves the session for retry. HTTP routing, authorization,
metadata publication and the storage adapter still run through the root server.

During startup Logic binds all groups in one transaction. Msg checks each stored
log ID against WAL or archive before Logic commits the new writer terms. A
missing group, mixed coordinator terms or failed validation aborts the handoff.
No projection worker starts before that transaction commits.

During replay Logic locks the cursor and asks Msg for a verified continuous
prefix through `ProjectionSource`. Logic applies route changes, retired IDs,
images and the checkpoint in one transaction. Msg records the attempted log
ID immediately before COMMIT. A timeout discards the connection. The next
attempt checks the durable cursor before publishing progress.

SQLx is a test-only direct dependency of Msg. The root server still links SQLx
and implements image persistence through the embedded Logic adapter. Msg
still depends on that root server.
This extraction does not extend which domain writes enter Raft.

Run `bash scripts/check-server-deps.sh` to check active dependency edges.
With a disposable PostgreSQL fixture and the build schema configured, run

```sh
cargo test --workspace --lib --bins
cargo test --test embedded_projection_test --test migration_runner_test \
  --test resumable_upload_e2e_test --test upload_multipart_e2e_test \
  --test s3_direct_wiring_test -- --test-threads=1
cargo test -p privchat-msg --bin privchat-msg -- projection:: --ignored --test-threads=1
```

The scratch database tests require a role with CREATEDB and a test URL ending
in the database name. S3 wiring tests do not certify a live storage provider.
Separate Logic and File processes and remote failover remain future work.

## Local projection regression (2026-12-29)

The workspace binaries built in the dev profile. Two native senders submitted
100 messages each in each configuration. The harness used a local build-path
alias for Debug binaries even though the capacity runner prints “release”.
These are functional checks only. Each ACK was checked against the commit
log, message and dispatch outbox with matching message IDs and PTS.

| Deployment | Confirmed messages | Common applied prefix per group |
| --- | ---: | --- |
| Monolith | 200 | n/a |
| Two Gate, one Msg | 200 | n/a |
| Two Gate, three voters | 200 | 211, 7 |
| Two Gate, five voters | 200 | 211, 7 |

The two PostgreSQL boundary tests covered rollback, stale ownership,
incomplete startup, mixed coordinator terms and a second-group log mismatch.
The Msg suite passed 134 tests with six ignored. Three of those six ran
separately against disposable PostgreSQL databases and passed, including
recovery when PostgreSQL is ahead of all three local apply markers.
The earlier soak jobs use other binaries and cannot certify this change.
