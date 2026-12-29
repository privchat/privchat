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

During Raft replay the Msg worker locks the Logic cursor, checks the durable
prefix against its local proof, then applies route changes, retired IDs, images
and the checkpoint in the same transaction. A timeout discards the connection.
The next attempt checks the durable cursor before publishing progress. Msg
still owns the transaction lifetime and depends on SQLx and the root crate.
Moving image persistence behind a complete Logic batch interface is pending.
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
